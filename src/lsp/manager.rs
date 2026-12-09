//! The LSP service: server processes by root, health, fallback, restart budget.
//!
//! Port of hermes `agent/lsp/manager.py`. One process per (server_id, root)
//! unless the server is `multi_root`; broken servers are marked and restarted
//! at most `max_restart` times. The post-write check (`check_file`) is the
//! synchronous counterpart of hermes `agent/lsp/edit_check.py`: verdict on the
//! post-edit text first, and only when it has diagnostics, the pre-edit
//! baseline (cached from an earlier check) is fetched to drop pre-existing ones.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::client::{ClientState, LspClient};
use super::config::{load_lsp_config, LspConfig};
use super::eventlog;
use super::install;
use super::noise::{self, Diagnostic};
use super::range_shift::{build_line_shift, shift_baseline};
use super::servers::{self, ServerContext, ServerDef};
use super::sync_diagnostics;
use super::workspace;

pub struct LspService {
    pub config: LspConfig,
    clients: Mutex<HashMap<(String, String), Arc<LspClient>>>,
    /// (server_id, root) → restart count.
    restarts: Mutex<HashMap<(String, String), usize>>,
    /// (server_id, root) → broken reason.
    broken: Mutex<HashMap<(String, String), String>>,
    /// abs path → (server_id + digest, diagnostics): last verdict for baseline reuse.
    verdicts: Mutex<HashMap<String, (String, Vec<Diagnostic>)>>,
    /// abs path → content of the newest edit scheduled for it.
    newest: Mutex<HashMap<String, String>>,
    /// (server_id, root) pairs denied by the workspace trust gate.
    untrusted_skipped: Mutex<HashSet<(String, String)>>,
}

const VERDICT_CAP: usize = 256;

fn normalized(p: &str) -> String {
    workspace::normalize_path(p).to_string_lossy().into_owned()
}

fn digest(text: &str) -> String {
    // sha256 via a tiny stable hash: we need collision resistance for baseline
    // reuse only; use xxhash-free approach with SHA-256 from sha2 if available.
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    format!("{:x}", h.finalize())
}

impl LspService {
    pub fn new(config: LspConfig) -> Self {
        Self {
            config,
            clients: Mutex::new(HashMap::new()),
            restarts: Mutex::new(HashMap::new()),
            broken: Mutex::new(HashMap::new()),
            verdicts: Mutex::new(HashMap::new()),
            newest: Mutex::new(HashMap::new()),
            untrusted_skipped: Mutex::new(HashSet::new()),
        }
    }

    pub fn from_env() -> Self {
        Self::new(load_lsp_config())
    }

    /// The server definition serving `abs_path`, honoring disabled list and gates.
    pub fn server_for_file(&self, abs_path: &str) -> Option<ServerDef> {
        let pinned: Vec<String> = self
            .config
            .servers
            .iter()
            .filter(|(_, c)| c.contains_key("command"))
            .map(|(id, _)| id.clone())
            .collect();
        servers::server_for_file(abs_path, &self.config.disabled_servers, &pinned)
    }

    /// Root for the file under this server's resolver, clamped to the worktree.
    pub fn root_for(&self, def: &ServerDef, abs_path: &str) -> Option<PathBuf> {
        let root = (def.resolve_root)(abs_path)?;
        let (ws_root, _gated) = workspace::resolve_workspace_for_file(abs_path, None);
        match ws_root {
            Some(ws) if root.starts_with(&ws) => Some(root),
            Some(ws) => Some(ws),
            None => Some(root),
        }
    }

    /// The client for `abs_path`'s server, spawning or reusing, honoring broken
    /// marks and the restart budget.
    pub fn client_for(&self, abs_path: &str) -> Result<Option<Arc<LspClient>>, String> {
        let Some(def) = self.server_for_file(abs_path) else {
            return Ok(None);
        };
        self.client_for_server(&def, abs_path)
    }

    pub fn client_for_server(
        &self,
        def: &ServerDef,
        abs_path: &str,
    ) -> Result<Option<Arc<LspClient>>, String> {
        if !self.config.enabled {
            return Ok(None);
        }
        let root = match self.root_for(def, abs_path) {
            Some(r) => r,
            None => return Ok(None),
        };
        let root_s = normalized(&root.to_string_lossy());
        // Trust gate (hermes parity): an untrusted workspace may only spawn servers
        // that never execute project code.
        if !workspace::is_trusted_workspace(&root_s, &self.config.trusted_workspaces, &[])
            && !servers::is_untrusted_safe(def.server_id)
        {
            self.untrusted_skipped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((def.server_id.to_string(), root_s.clone()));
            return Ok(None);
        }
        let key = (def.server_id.to_string(), root_s.clone());
        if let Some(reason) = self.broken.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Err(format!(
                "server {} is marked broken for {root_s}: {reason}",
                def.server_id
            ));
        }
        if let Some(client) = self.clients.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            if client.state() == ClientState::Ready {
                return Ok(Some(client.clone()));
            }
        }
        {
            let restarts = self.restarts.lock().unwrap_or_else(|e| e.into_inner());
            if *restarts.get(&key).unwrap_or(&0) >= self.config.max_restart {
                drop(restarts);
                self.mark_broken(&key, "restart budget exhausted");
                return Err(format!("{}: restart budget exhausted", def.server_id));
            }
        }
        let trusted = workspace::is_trusted_workspace(&root_s, &self.config.trusted_workspaces, &[]);
        let mut ctx = ServerContext::from_config(&self.config, &root_s);
        ctx.trusted = trusted;
        let started = Instant::now();
        let spec = match (def.build_spawn)(&root_s, &ctx) {
            Some(s) => s,
            None => {
                let pkg = install::recipe_pkg_for(def.server_id);
                match install::try_install(pkg, &ctx.install_strategy) {
                    Some(_) => match (def.build_spawn)(&root_s, &ctx) {
                        Some(s) => s,
                        None => {
                            self.mark_broken(&key, "binary not found after install");
                            return Err(format!(
                                "{}: binary not found after install",
                                def.server_id
                            ));
                        }
                    },
                    None => {
                        self.mark_broken(&key, "binary not installed");
                        return Err(format!("{}: binary not installed", def.server_id));
                    }
                }
            }
        };
        match LspClient::spawn(
            def.server_id,
            &spec.command,
            &spec.workspace_root,
            &spec.cwd,
            &spec.env,
            spec.initialization_options,
            def.seed_first_push || spec.seed_diagnostics_on_first_push,
        ) {
            Ok(c) => {
                eventlog::log_spawn(def.server_id, abs_path, &spec.command, started.elapsed().as_millis());
                let arc = Arc::new(c);
                self.clients.lock().unwrap_or_else(|e| e.into_inner()).insert(key, arc.clone());
                Ok(Some(arc))
            }
            Err(e) => {
                self.bump_restart(&key);
                self.mark_broken(&key, &e);
                Err(format!("{}: {e}", def.server_id))
            }
        }
    }

    fn bump_restart(&self, key: &(String, String)) {
        let mut r = self.restarts.lock().unwrap_or_else(|e| e.into_inner());
        *r.entry(key.clone()).or_insert(0) += 1;
    }

    fn mark_broken(&self, key: &(String, String), reason: &str) {
        self.broken
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), reason.to_string());
        self.clients.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }

    fn mark_broken_for_file(&self, abs_path: &str, def: Option<&ServerDef>, reason: &str) {
        if let Some(def) = def {
            if let Some(root) = self.root_for(def, abs_path) {
                let key = (def.server_id.to_string(), normalized(&root.to_string_lossy()));
                self.bump_restart(&key);
                if let Some(client) = self.clients.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                    client.mark_broken(reason);
                }
                self.mark_broken(&key, reason);
                eventlog::log_broken(def.server_id, abs_path, reason);
            }
        }
    }

    fn remember(&self, abs_path: &str, server_id: &str, text: &str, diags: &[Diagnostic]) {
        let mut v = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        v.insert(abs_path.to_string(), (format!("{server_id}:{}", digest(text)), diags.to_vec()));
        while v.len() > VERDICT_CAP {
            if let Some(k) = v.keys().next().cloned() {
                v.remove(&k);
            } else {
                break;
            }
        }
    }

    fn recall(&self, abs_path: &str, server_id: &str, text: &str) -> Option<Vec<Diagnostic>> {
        let v = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        v.get(abs_path)
            .filter(|(k, _)| k == &format!("{server_id}:{}", digest(text)))
            .map(|(_, d)| d.clone())
    }

    fn wait_budget(&self, _abs_path: &str) -> Duration {
        Duration::from_secs_f64(self.config.wait_timeout.max(0.1))
    }

    /// Verdict on `post_text` (the bytes an edit wrote); diagnostics the edit
    /// introduced versus `pre_text`. `pre_text == None` = new file.
    pub fn check_file(
        &self,
        abs_path: &str,
        pre_text: Option<&str>,
        post_text: Option<&str>,
    ) -> Result<Option<Vec<Diagnostic>>, String> {
        let abs_path = &normalized(abs_path);
        {
            let mut newest = self.newest.lock().unwrap_or_else(|e| e.into_inner());
            match post_text {
                Some(t) => {
                    newest.insert(abs_path.clone(), t.to_string());
                }
                None => {
                    newest.remove(abs_path);
                }
            }
        }
        let def = self.server_for_file(abs_path);
        let client = match self.client_for(abs_path)? {
            Some(c) => c,
            None => return Ok(None),
        };
        let server_id = client.server_id.clone();
        let budget = self.wait_budget(abs_path);
        let post = match post_text {
            Some(t) => t.to_string(),
            None => std::fs::read_to_string(abs_path).unwrap_or_default(),
        };
        let language_id = language_id_for(abs_path, def.as_ref());
        let use_sync = sync_diagnostics::supports_sync(&client);
        let result = self.run_check(&client, abs_path, pre_text, &post, language_id, budget, use_sync);
        match result {
            Ok(diags) => {
                let filtered = noise::drop_mixin_self_attributes(abs_path, Some(&post), diags.as_deref().unwrap_or(&[]));
                match &diags {
                    Some(d) if d.is_empty() => eventlog::log_clean(&server_id, abs_path),
                    Some(d) => eventlog::log_diagnostics(&server_id, abs_path, d.len()),
                    None => eventlog::log_timeout(&server_id, abs_path, "fresh diagnostics"),
                }
                Ok(diags.map(|_| filtered))
            }
            Err(e) => {
                self.mark_broken_for_file(abs_path, def.as_ref(), &e);
                Ok(None)
            }
        }
    }

    fn run_check(
        &self,
        client: &Arc<LspClient>,
        abs_path: &str,
        pre_text: Option<&str>,
        post: &str,
        language_id: &str,
        budget: Duration,
        use_sync: bool,
    ) -> Result<Option<Vec<Diagnostic>>, String> {
        let mut baseline = pre_text.map(|s| s.to_string());
        if client.seed_first_push
            && client.document_text(abs_path).is_none()
            && !use_sync
            && baseline.is_some()
        {
            // First sync on a seeding server: its first push is a verdict on the
            // didOpen text, so open the pre-edit text to make that push the baseline.
            let seed_version = client.open_file(abs_path, language_id, baseline.as_deref())?;
            let _ = client.wait_for_diagnostics(abs_path, seed_version, budget);
            if let Some(seed) = client.diagnostics_for(abs_path, false).into_iter().next() {
                let _ = seed;
            }
            let seed_diags = client.diagnostics_for(abs_path, false);
            if !seed_diags.is_empty() {
                self.remember(abs_path, &client.server_id, baseline.as_deref().unwrap_or(""), &seed_diags);
            }
        }
        let version = client.open_file(abs_path, language_id, Some(post))?;
        client.save_file(abs_path)?;
        let diags = self.verdict(client, abs_path, version, budget, use_sync)?;
        let _ = &mut baseline;
        if diags.is_none() {
            self.resync_disk(client, abs_path, language_id);
            return Ok(None);
        }
        let mut diags_vec = diags.unwrap_or_default();
        if !diags_vec.is_empty() {
            if let Some(base_text) = &baseline {
                let shifted = self.shifted_baseline(client, abs_path, base_text, post, budget, use_sync)?;
                if let Some(seen) = shifted {
                    diags_vec.retain(|d| !seen.iter().any(|b| b.key() == d.key()));
                }
            }
        }
        if let Some(synced) = client.document_text(abs_path) {
            self.remember(abs_path, &client.server_id, &synced, &diags_vec);
        }
        self.resync_disk(client, abs_path, language_id);
        Ok(Some(diags_vec))
    }

    fn shifted_baseline(
        &self,
        client: &Arc<LspClient>,
        abs_path: &str,
        base_text: &str,
        post: &str,
        budget: Duration,
        use_sync: bool,
    ) -> Result<Option<Vec<Diagnostic>>, String> {
        let cached = self.recall(abs_path, &client.server_id, base_text);
        let base = match cached {
            Some(d) => d,
            None => {
                let language_id = language_id_for(abs_path, None);
                let base_version = client.open_file(abs_path, language_id, Some(base_text))?;
                match self.verdict(client, abs_path, base_version, budget, use_sync)? {
                    Some(d) => d,
                    None => Vec::new(),
                }
            }
        };
        let synced = client.document_text(abs_path);
        match synced {
            Some(s) => {
                let shifts = build_line_shift(base_text, &s);
                Ok(Some(shift_baseline(&base, &shifts)))
            }
            None => Ok(None),
        }
    }

    fn verdict(
        &self,
        client: &Arc<LspClient>,
        abs_path: &str,
        version: u64,
        budget: Duration,
        use_sync: bool,
    ) -> Result<Option<Vec<Diagnostic>>, String> {
        if use_sync {
            if let Ok(Some(d)) = sync_diagnostics::request(client, abs_path, budget) {
                return Ok(Some(d));
            }
        }
        let pushed = client.wait_for_diagnostics(abs_path, version, budget)?;
        if !pushed {
            return Ok(None);
        }
        Ok(Some(client.diagnostics_for(abs_path, true)))
    }

    fn resync_disk(&self, client: &Arc<LspClient>, abs_path: &str, language_id: &str) {
        let newest = self.newest.lock().unwrap_or_else(|e| e.into_inner()).get(abs_path).cloned();
        match newest {
            None => {
                let _ = client.open_file(abs_path, language_id, None);
            }
            Some(text) => {
                if client.document_text(abs_path).as_deref() != Some(text.as_str()) {
                    let _ = client.open_file(abs_path, language_id, Some(&text));
                }
            }
        }
    }

    /// `lsp status` payload: per-known-server runtime state.
    pub fn status(&self) -> serde_json::Value {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let broken = self.broken.lock().unwrap_or_else(|e| e.into_inner());
        let mut servers_out = Vec::new();
        for def in servers::builtin_servers() {
            let mut running = Vec::new();
            for ((sid, root), client) in clients.iter() {
                if sid == def.server_id {
                    running.push(serde_json::json!({
                        "root": root,
                        "state": format!("{:?}", client.state()),
                    }));
                }
            }
            let mut broken_roots = Vec::new();
            for ((sid, root), reason) in broken.iter() {
                if sid == def.server_id {
                    broken_roots.push(serde_json::json!({"root": root, "reason": reason}));
                }
            }
            servers_out.push(serde_json::json!({
                "id": def.server_id,
                "description": def.description,
                "extensions": def.extensions,
                "install": install::detect_status(install::recipe_pkg_for(def.server_id)),
                "running": running,
                "broken": broken_roots,
            }));
        }
        drop(broken);
        drop(clients);
        let registry: Vec<serde_json::Value> = servers_out
            .iter()
            .map(|s| {
                serde_json::json!({
                    "server_id": s["id"],
                    "extensions": s["extensions"],
                    "description": s["description"],
                    "binary_status": s["install"],
                })
            })
            .collect();
        serde_json::json!({
            "service": {
                "enabled": self.config.enabled,
                "untrusted_skipped": self
                    .untrusted_skipped
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .map(|(sid, root)| serde_json::json!([sid, root]))
                    .collect::<Vec<_>>(),
                "install_strategy": self.config.install_strategy,
                "wait_mode": self.config.diagnostics_mode,
                "wait_timeout": self.config.wait_timeout,
                "servers": servers_out,
            },
            "registry": registry,
        })
    }

    pub fn shutdown_all(&self) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for (_, client) in clients.iter() {
            client.shutdown();
        }
        clients.clear();
    }
}

/// didOpen languageId for a path under `def` (custom servers name theirs).
pub fn language_id_for(abs_path: &str, def: Option<&ServerDef>) -> &'static str {
    if let Some(def) = def {
        if !def.language_id.is_empty() {
            return def.language_id;
        }
    }
    let ext = servers::file_ext_or_basename(abs_path);
    static EMPTY: &str = "";
    match servers::language_by_ext(&ext) {
        Some(l) => l,
        None => EMPTY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_servers_hide_matching_files() {
        let mut cfg = LspConfig::default();
        cfg.disabled_servers = vec!["ty".into(), "pyright".into()];
        let svc = LspService::new(cfg);
        assert!(svc.server_for_file("/x/a.py").is_none());
        assert!(svc.server_for_file("/x/a.rs").is_some());
    }

    #[test]
    fn digest_is_stable() {
        assert_eq!(digest("abc"), digest("abc"));
        assert_ne!(digest("abc"), digest("abd"));
    }

    #[test]
    fn language_id_falls_back_to_extension() {
        assert_eq!(language_id_for("/x/a.py", None), "python");
        assert_eq!(language_id_for("/x/a.ts", None), "typescript");
    }

    #[test]
    fn status_shape_lists_all_servers() {
        let svc = LspService::new(LspConfig::default());
        let st = svc.status();
        let servers = st["service"]["servers"].as_array().unwrap();
        assert!(servers.len() >= 15);
        assert!(st["service"]["enabled"].is_boolean());
        let registry = st["registry"].as_array().unwrap();
        assert_eq!(registry.len(), servers.len());
        assert!(registry[0]["server_id"].is_string());
        assert!(registry[0]["extensions"].is_array());
    }

    #[test]
    fn check_returns_none_for_unmatched_file() {
        let svc = LspService::new(LspConfig::default());
        let out = svc.check_file("/x/a.unknownext", None, Some("x")).unwrap();
        assert!(out.is_none());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    /// Real-server live check. Run with: cargo test live_typescript -- --ignored
    #[test]
    #[ignore]
    fn live_typescript_reports_type_error() {
        let dir = std::env::temp_dir().join("ulnclaw_lsp_live");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tsconfig.json"), r#"{"compilerOptions":{"strict":true}}"#).unwrap();
        let bad = dir.join("bad.ts");
        std::fs::write(&bad, "const x: number = \"hello\";\nconsole.log(x);\n").unwrap();
        let svc = LspService::from_env();
        let out = svc.check_file(&bad.to_string_lossy(), None, None).expect("check ok");
        let diags = out.expect("verdict");
        assert!(!diags.is_empty(), "expected type-error diagnostics");
        assert!(diags.iter().any(|d| d.message.contains("string") || d.message.contains("number")), "{diags:?}");
    }
}
