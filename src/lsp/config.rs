//! LSP configuration surface (`lsp.*` in config.toml) and the policy it feeds.

use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct LspConfig {
    pub enabled: bool,
    pub wait_timeout: f64,
    /// `push` | `pull` | `auto` (server capability driven).
    pub diagnostics_mode: String,
    pub max_restart: usize,
    /// `[lsp.servers]` — custom server entries keyed by id.
    pub servers: HashMap<String, HashMap<String, String>>,
    /// `lsp.disabled_servers` — ids never to start, whatever resolves.
    pub disabled_servers: Vec<String>,
    pub install_strategy: String,
    pub package_manager: String,
    /// `lsp.trusted_workspaces` — roots where servers may load project code.
    pub trusted_workspaces: Vec<String>,
    pub binary_overrides: HashMap<String, Vec<String>>,
    pub env_overrides: HashMap<String, HashMap<String, String>>,
    pub init_overrides: HashMap<String, serde_json::Value>,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            wait_timeout: 3.0,
            diagnostics_mode: "auto".into(),
            max_restart: 2,
            servers: HashMap::new(),
            disabled_servers: Vec::new(),
            install_strategy: "auto".into(),
            package_manager: "npm".into(),
            trusted_workspaces: Vec::new(),
            binary_overrides: HashMap::new(),
            env_overrides: HashMap::new(),
            init_overrides: HashMap::new(),
        }
    }
}

fn str_field(tbl: Option<&toml::Value>, key: &str, default: &str) -> String {
    tbl.and_then(|t| t.get(key))
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .to_string()
}

fn bool_field(tbl: Option<&toml::Value>, key: &str, default: bool) -> bool {
    tbl.and_then(|t| t.get(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn f64_field(tbl: Option<&toml::Value>, key: &str, default: f64) -> f64 {
    tbl.and_then(|t| t.get(key))
        .and_then(|v| v.as_float())
        .unwrap_or(default)
}

fn usize_field(tbl: Option<&toml::Value>, key: &str, default: usize) -> usize {
    match tbl.and_then(|t| t.get(key)).and_then(|v| v.as_integer()) {
        Some(n) if n >= 0 => n as usize,
        _ => default,
    }
}

fn string_list(tbl: Option<&toml::Value>, key: &str) -> Vec<String> {
    match tbl.and_then(|t| t.get(key)).and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        None => Vec::new(),
    }
}

fn flat_str_table(v: &toml::Value) -> Option<HashMap<String, String>> {
    let tbl = v.as_table()?;
    let mut out = HashMap::new();
    for (k, val) in tbl {
        if let Some(s) = val.as_str() {
            out.insert(k.clone(), s.to_string());
        }
    }
    Some(out)
}

/// ulnclaw's config home (XDG-style), with ULNCLAW_HOME override.
pub fn lsp_config_home() -> PathBuf {
    if let Some(h) = std::env::var_os("ULNCLAW_HOME") {
        return PathBuf::from(h);
    }
    if let Some(h) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(h).join("ulnclaw");
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("ulnclaw")
}

fn toml_to_json(v: &toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::json!(i),
        toml::Value::Float(f) => serde_json::json!(f),
        toml::Value::Boolean(b) => serde_json::json!(b),
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
        toml::Value::Array(a) => serde_json::Value::Array(a.iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => serde_json::Value::Object(
            t.iter().map(|(k, v)| (k.clone(), toml_to_json(v))).collect(),
        ),
    }
}

/// Read `lsp.*` from the ulnclaw config.toml (ULNCLAW_HOME or ~/.config/ulnclaw).
pub fn load_lsp_config() -> LspConfig {
    let path = lsp_config_home().join("config.toml");
    let mut cfg = LspConfig::default();
    let raw = match std::fs::read_to_string(&path) {
        Ok(r) => r,
        Err(_) => return cfg,
    };
    let parsed: toml::Value = match raw.parse() {
        Ok(p) => p,
        Err(_) => return cfg,
    };
    let Some(tbl) = parsed.get("lsp") else {
        return cfg;
    };
    let t = Some(tbl);
    cfg.enabled = bool_field(t, "enabled", true);
    cfg.wait_timeout = f64_field(t, "wait_timeout", 3.0);
    cfg.diagnostics_mode = str_field(t, "diagnostics_mode", "auto");
    cfg.max_restart = usize_field(t, "max_restart", 2);
    cfg.install_strategy = str_field(t, "install_strategy", "auto");
    cfg.package_manager = str_field(t, "package_manager", "npm");
    cfg.disabled_servers = string_list(t, "disabled_servers");
    cfg.trusted_workspaces = string_list(t, "trusted_workspaces");
    if let Some(servers) = tbl.get("servers").and_then(|v| v.as_table()) {
        for (id, entry) in servers {
            if let Some(flat) = flat_str_table(entry) {
                cfg.servers.insert(id.clone(), flat);
            }
        }
    }
    if let Some(bo) = tbl.get("binary_overrides").and_then(|v| v.as_table()) {
        for (id, cmd) in bo {
            if let Some(arr) = cmd.as_array() {
                let argv: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if !argv.is_empty() {
                    cfg.binary_overrides.insert(id.clone(), argv);
                }
            }
        }
    }
    if let Some(eo) = tbl.get("env_overrides").and_then(|v| v.as_table()) {
        for (id, env) in eo {
            if let Some(flat) = flat_str_table(env) {
                cfg.env_overrides.insert(id.clone(), flat);
            }
        }
    }
    if let Some(io) = tbl.get("init_overrides").and_then(|v| v.as_table()) {
        for (id, opts) in io {
            cfg.init_overrides.insert(id.clone(), toml_to_json(opts));
        }
    }
    cfg
}

pub fn lsp_package_manager() -> String {
    load_lsp_config().package_manager
}

pub fn lsp_install_strategy() -> String {
    load_lsp_config().install_strategy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_hermes() {
        let c = LspConfig::default();
        assert_eq!(c.wait_timeout, 3.0);
        assert_eq!(c.max_restart, 2);
        assert_eq!(c.diagnostics_mode, "auto");
        assert_eq!(c.package_manager, "npm");
        assert!(c.enabled);
    }

    #[test]
    fn config_home_respects_env_override() {
        // Env mutation is process-global: hold the crate's env-test lock so parallel
        // tests reading ULNCLAW_HOME don't observe the transient value.
        let _lock = crate::test_env_lock();
        std::env::set_var("ULNCLAW_HOME", "/tmp/ulnclaw-test-home");
        assert_eq!(lsp_config_home(), PathBuf::from("/tmp/ulnclaw-test-home"));
        std::env::remove_var("ULNCLAW_HOME");
    }
}
