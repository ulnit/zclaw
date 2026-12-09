//! The stateful LSP client: one spawned server process, one document set.
//!
//! Port of hermes `agent/lsp/client.py`. Runs a reader thread over the
//! server's stdout, matches responses to pending requests, collects pushed
//! diagnostics per document, and exposes open/save/didChange plus the
//! pull-diagnostics request. Pure std threads (no tokio) so the engine works
//! from synchronous tool code paths.

use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::noise::Diagnostic;
use super::protocol::{
    classify_message, encode_message, make_notification, make_request, MessageKind,
};
use super::sync_diagnostics::path_to_uri;

/// One pending server→client request (e.g. `workspace/configuration`).
#[derive(Debug, Clone)]
pub struct ServerRequest {
    pub id: serde_json::Value,
    pub method: String,
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    Starting,
    Ready,
    Broken(String),
    Exited,
}

struct Shared {
    state: Mutex<ClientState>,
    /// server id → next request id (client→server).
    next_id: AtomicI64,
    /// pending client→server requests awaiting a response.
    pending: Mutex<HashMap<i64, Option<serde_json::Value>>>,
    pending_cv: Condvar,
    /// server→client requests not yet answered.
    server_requests: Mutex<VecDeque<ServerRequest>>,
    server_requests_cv: Condvar,
    /// method → notification params (latest wins; diagnostics are merged below).
    notifications: Mutex<HashMap<String, serde_json::Value>>,
    /// uri → diagnostics last pushed.
    diagnostics: Mutex<HashMap<String, Vec<Diagnostic>>>,
    /// uri → version at which diagnostics were last cleared/pushed.
    diag_version: Mutex<HashMap<String, u64>>,
    /// (uri, version) → diagnostics arrived flag, for wait_for_diagnostics.
    fresh: Mutex<HashMap<(String, u64), bool>>,
    fresh_cv: Condvar,
    /// uri → document text the server currently holds.
    documents: Mutex<HashMap<String, String>>,
    capabilities: Mutex<serde_json::Value>,
}

pub struct LspClient {
    shared: Arc<Shared>,
    stdin: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Option<std::process::Child>>,
    pub server_id: String,
    pub seed_first_push: bool,
    pub workspace_root: String,
}

impl std::fmt::Debug for LspClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspClient")
            .field("server_id", &self.server_id)
            .field("workspace_root", &self.workspace_root)
            .finish()
    }
}

fn reader_loop(mut reader: impl std::io::Read + Send + 'static, shared: Arc<Shared>) {
    let mut reader = BufReader::new(reader);
    loop {
        match super::protocol::read_message(&mut reader) {
            Ok(Some(msg)) => {
                if handle_incoming(&shared, &msg) {
                    break;
                }
            }
            Ok(None) => break, // clean EOF
            Err(_) => break,   // protocol error: treat as exit
        }
    }
    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if !matches!(*st, ClientState::Broken(_)) {
        *st = ClientState::Exited;
    }
    shared.pending_cv.notify_all();
    shared.fresh_cv.notify_all();
    shared.server_requests_cv.notify_all();
}

/// Handle one incoming message. Returns true when the loop should stop.
fn handle_incoming(shared: &Shared, msg: &serde_json::Value) -> bool {
    match classify_message(msg) {
        MessageKind::Response(id) => {
            if let Some(id_num) = id.as_i64() {
                let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = pending.get_mut(&id_num) {
                    *slot = Some(msg.clone());
                    shared.pending_cv.notify_all();
                }
            }
            false
        }
        MessageKind::Request(id) => {
            let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
            let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
            let mut q = shared.server_requests.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(ServerRequest { id, method, params });
            shared.server_requests_cv.notify_all();
            false
        }
        MessageKind::Notification(method) => {
            match method.as_str() {
                "textDocument/publishDiagnostics" => {
                    let uri = msg
                        .pointer("/params/uri")
                        .and_then(|u| u.as_str())
                        .unwrap_or("")
                        .to_string();
                    let diags: Vec<Diagnostic> = msg
                        .pointer("/params/diagnostics")
                        .and_then(|d| d.as_array())
                        .map(|a| a.iter().filter_map(Diagnostic::from_json).collect())
                        .unwrap_or_default();
                    let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                    store.insert(uri.clone(), diags);
                    let version = msg
                        .pointer("/params/version")
                        .and_then(|v| v.as_u64());
                    // hermes parity: tag with the echoed version when provided;
                    // otherwise credit the document's current version — a push
                    // observed after our change describes it or newer.
                    let credited = version.or_else(|| {
                        shared
                            .diag_version
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&uri)
                            .copied()
                    });
                    if let Some(v) = credited {
                        let mut dv = shared.diag_version.lock().unwrap_or_else(|e| e.into_inner());
                        dv.insert(uri.clone(), v);
                        let mut fresh = shared.fresh.lock().unwrap_or_else(|e| e.into_inner());
                        fresh.insert((uri.clone(), v), true);
                        fresh.retain(|(u, ver), _| u != &uri || *ver == v);
                        shared.fresh_cv.notify_all();
                    }
                }
                "workspace/didChangeWatchedFiles" => {}
                other => {
                    let mut n = shared.notifications.lock().unwrap_or_else(|e| e.into_inner());
                    n.insert(other.to_string(), msg.get("params").cloned().unwrap_or(serde_json::Value::Null));
                }
            }
            false
        }
        MessageKind::Invalid => false,
    }
}

impl LspClient {
    /// Spawn `command` and perform the `initialize` handshake.
    pub fn spawn(
        server_id: &str,
        command: &[String],
        workspace_root: &str,
        cwd: &str,
        env: &HashMap<String, String>,
        init_options: serde_json::Value,
        seed_first_push: bool,
    ) -> Result<Self, String> {
        if command.is_empty() {
            return Err("empty spawn command".into());
        }
        let mut cmd = std::process::Command::new(&command[0]);
        cmd.args(&command[1..])
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| format!("spawn {} failed: {e}", command[0]))?;
        let stdin = child.stdin.take().ok_or("no stdin pipe")?;
        let stdout = child.stdout.take().ok_or("no stdout pipe")?;
        let shared = Arc::new(Shared {
            state: Mutex::new(ClientState::Starting),
            next_id: AtomicI64::new(1),
            pending: Mutex::new(HashMap::new()),
            pending_cv: Condvar::new(),
            server_requests: Mutex::new(VecDeque::new()),
            server_requests_cv: Condvar::new(),
            notifications: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(HashMap::new()),
            diag_version: Mutex::new(HashMap::new()),
            fresh: Mutex::new(HashMap::new()),
            fresh_cv: Condvar::new(),
            documents: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(serde_json::Value::Null),
        });
        let reader_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name(format!("lsp-reader-{server_id}"))
            .spawn(move || reader_loop(stdout, reader_shared))
            .map_err(|e| format!("reader thread: {e}"))?;
        let client = Self {
            shared,
            stdin: Mutex::new(Some(Box::new(stdin))),
            child: Mutex::new(Some(child)),
            server_id: server_id.to_string(),
            seed_first_push,
            workspace_root: workspace_root.to_string(),
        };
        client.initialize(workspace_root, init_options)?;
        Ok(client)
    }

    fn send(&self, msg: &serde_json::Value) -> Result<(), String> {
        let bytes = encode_message(msg);
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(w) => w.write_all(&bytes).map_err(|e| format!("write to server: {e}")),
            None => Err("server stdin closed".into()),
        }
    }

    pub fn send_notification(&self, method: &str, params: serde_json::Value) -> Result<(), String> {
        self.send(&make_notification(method, params))
    }

    /// Send a request; returns its id. Use `wait_response` to collect the reply.
    pub fn send_request(&self, method: &str, params: serde_json::Value) -> Result<i64, String> {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(id, None);
        }
        if let Err(e) = self.send(&make_request(id, method, params)) {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&id);
            return Err(e);
        }
        Ok(id)
    }

    /// Wait for the response to `id` within `timeout`.
    pub fn wait_response(&self, id: i64, timeout: Duration) -> Result<serde_json::Value, String> {
        let deadline = Instant::now() + timeout;
        let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(Some(resp)) = pending.get(&id) {
                let out = resp.clone();
                pending.remove(&id);
                if let Some(err) = out.get("error") {
                    return Err(format!("LSP error response: {err}"));
                }
                return Ok(out);
            }
            let now = Instant::now();
            if now >= deadline {
                pending.remove(&id);
                return Err("timeout waiting for LSP response".into());
            }
            let (guard, _tw) = self
                .shared
                .pending_cv
                .wait_timeout(pending, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            pending = guard;
            if matches!(*self.shared.state.lock().unwrap_or_else(|e| e.into_inner()), ClientState::Exited | ClientState::Broken(_)) {
                pending.remove(&id);
                return Err("LSP server exited".into());
            }
        }
    }

    /// Perform the `initialize` + `initialized` handshake.
    fn initialize(&self, root: &str, init_options: serde_json::Value) -> Result<(), String> {
        let root_uri = path_to_uri(root);
        let params = serde_json::json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": PathBuf::from(root).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| root.to_string()),
            }],
            "capabilities": {
                "window": {"workDoneProgress": true},
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": {"dynamicRegistration": true},
                    "diagnostics": {"refreshSupport": false},
                },
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false, "didOpen": true, "didChange": true, "didSave": true, "willSave": false, "willSaveWaitUntil": false},
                    "diagnostic": {"dynamicRegistration": true, "relatedDocumentSupport": true},
                    "publishDiagnostics": {"relatedInformation": true, "tagSupport": {"valueSet": [1, 2]}, "versionSupport": true, "codeDescriptionSupport": true, "dataSupport": false},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                },
                "general": {"positionEncodings": ["utf-16"]},
            },
            "initializationOptions": init_options,
        });
        let id = self.send_request("initialize", params)?;
        let resp = self.wait_response(id, Duration::from_secs(30))?;
        let caps = resp.get("result").and_then(|r| r.get("capabilities")).cloned().unwrap_or(serde_json::Value::Null);
        *self.shared.capabilities.lock().unwrap_or_else(|e| e.into_inner()) = caps;
        self.send_notification("initialized", serde_json::json!({}))?;
        *self.shared.state.lock().unwrap_or_else(|e| e.into_inner()) = ClientState::Ready;
        Ok(())
    }

    pub fn state(&self) -> ClientState {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn server_capabilities(&self) -> serde_json::Value {
        self.shared.capabilities.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn document_text(&self, abs_path: &str) -> Option<String> {
        let uri = path_to_uri(abs_path);
        self.shared.documents.lock().unwrap_or_else(|e| e.into_inner()).get(&uri).cloned()
    }

    /// `textDocument/didOpen`. Returns the new version.
    pub fn open_file(&self, abs_path: &str, language_id: &str, text: Option<&str>) -> Result<u64, String> {
        let uri = path_to_uri(abs_path);
        let text = match text {
            Some(t) => t.to_string(),
            None => std::fs::read_to_string(abs_path).map_err(|e| format!("read {abs_path}: {e}"))?,
        };
        // Track version as the number of syncs of this document.
        let version = {
            let mut dv = self.shared.diag_version.lock().unwrap_or_else(|e| e.into_inner());
            let v = dv.entry(uri.clone()).or_insert(0);
            *v += 1;
            *v
        };
        {
            let mut docs = self.shared.documents.lock().unwrap_or_else(|e| e.into_inner());
            docs.insert(uri.clone(), text.clone());
        }
        {
            // A new sync means old diagnostics no longer describe this version.
            let mut fresh = self.shared.fresh.lock().unwrap_or_else(|e| e.into_inner());
            fresh.retain(|(u, _), _| u != &uri);
        }
        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": language_id,
                "version": version,
                "text": text,
            }
        });
        self.send_notification("textDocument/didOpen", params)?;
        Ok(version)
    }

    /// `textDocument/didChange` with the full text (server-side sync Full).
    pub fn change_file(&self, abs_path: &str, text: &str) -> Result<u64, String> {
        let uri = path_to_uri(abs_path);
        let version = {
            let mut dv = self.shared.diag_version.lock().unwrap_or_else(|e| e.into_inner());
            let v = dv.entry(uri.clone()).or_insert(0);
            *v += 1;
            *v
        };
        {
            let mut docs = self.shared.documents.lock().unwrap_or_else(|e| e.into_inner());
            docs.insert(uri.clone(), text.to_string());
        }
        let params = serde_json::json!({
            "textDocument": {"uri": uri, "version": version},
            "contentChanges": [{"text": text}]
        });
        self.send_notification("textDocument/didChange", params)?;
        Ok(version)
    }

    pub fn save_file(&self, abs_path: &str) -> Result<(), String> {
        let uri = path_to_uri(abs_path);
        let params = serde_json::json!({"textDocument": {"uri": uri}});
        self.send_notification("textDocument/didSave", params)
    }

    pub fn close_file(&self, abs_path: &str) -> Result<(), String> {
        let uri = path_to_uri(abs_path);
        {
            let mut docs = self.shared.documents.lock().unwrap_or_else(|e| e.into_inner());
            docs.remove(&uri);
        }
        self.send_notification("textDocument/didClose", serde_json::json!({"textDocument": {"uri": uri}}))
    }

    /// Wait until a diagnostics push for `abs_path` at `version` arrives.
    /// `mode` is `push`/`pull`/`auto`; pull-mode servers need a pull request
    /// instead (handled by the manager).
    pub fn wait_for_diagnostics(&self, abs_path: &str, version: u64, timeout: Duration) -> Result<bool, String> {
        let uri = path_to_uri(abs_path);
        let deadline = Instant::now() + timeout;
        let mut fresh = self.shared.fresh.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if fresh.get(&(uri.clone(), version)).copied().unwrap_or(false) {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let (guard, _tw) = self
                .shared
                .fresh_cv
                .wait_timeout(fresh, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            fresh = guard;
            if matches!(*self.shared.state.lock().unwrap_or_else(|e| e.into_inner()), ClientState::Exited | ClientState::Broken(_)) {
                return Ok(false);
            }
        }
    }

    /// Wait for the first diagnostics push of a seeding server.
    pub fn wait_for_seed(&self, abs_path: &str, timeout: Duration) -> Option<Vec<Diagnostic>> {
        let uri = path_to_uri(abs_path);
        let deadline = Instant::now() + timeout;
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if store.contains_key(&uri) {
                return store.get(&uri).cloned();
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _tw) = self
                .shared
                .fresh_cv
                .wait_timeout(store, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            store = guard;
        }
    }

    /// Current diagnostics for a path (not version-checked).
    pub fn diagnostics_for(&self, abs_path: &str, fresh_only: bool) -> Vec<Diagnostic> {
        let uri = path_to_uri(abs_path);
        let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        if fresh_only {
            let ver = self
                .shared
                .diag_version
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&uri)
                .copied();
            match ver {
                Some(v) => {
                    let fresh = self.shared.fresh.lock().unwrap_or_else(|e| e.into_inner());
                    if fresh.get(&(uri.clone(), v)).copied().unwrap_or(false) {
                        store.get(&uri).cloned().unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                }
                None => Vec::new(),
            }
        } else {
            store.get(&uri).cloned().unwrap_or_default()
        }
    }

    /// Take the oldest unanswered server→client request.
    pub fn take_server_request(&self, timeout: Duration) -> Option<ServerRequest> {
        let mut q = self.shared.server_requests.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(req) = q.pop_front() {
                return Some(req);
            }
            let (guard, _tw) = self
                .shared
                .server_requests_cv
                .wait_timeout(q, timeout)
                .unwrap_or_else(|e| e.into_inner());
            q = guard;
            if q.is_empty() {
                return None;
            }
        }
    }

    /// Answer a server→client request.
    pub fn respond(&self, id: serde_json::Value, result: serde_json::Value) -> Result<(), String> {
        self.send(&super::protocol::make_response(id, result))
    }

    pub fn mark_broken(&self, reason: &str) {
        *self.shared.state.lock().unwrap_or_else(|e| e.into_inner()) = ClientState::Broken(reason.to_string());
        self.shared.pending_cv.notify_all();
        self.shared.fresh_cv.notify_all();
    }

    /// `shutdown` + `exit`, then reap the process.
    pub fn shutdown(&self) {
        let _ = self.send_request("shutdown", serde_json::Value::Null);
        if let Ok(id) = self.send_request("shutdown", serde_json::Value::Null) {
            let _ = self.wait_response(id, Duration::from_secs(2));
        }
        let _ = self.send_notification("exit", serde_json::Value::Null);
        {
            let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None; // drop the pipe: server sees EOF
        }
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut c) = child.take() {
            let _ = c.wait();
        }
        self.shared.pending_cv.notify_all();
        self.shared.fresh_cv.notify_all();
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        if !matches!(self.state(), ClientState::Exited) {
            self.shutdown();
        } else {
            let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut c) = child.take() {
                let _ = c.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny in-process "server" that speaks enough LSP for the client tests:
    /// answers initialize (ok or error), echoes shutdown, and optionally pushes
    /// a diagnostic on didOpen.
    pub(super) const FAKE_SERVER: &str = r#"
import json, sys, os
def read_msg():
    length = None
    while True:
        line = sys.stdin.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        if line.lower().startswith('content-length:'):
            length = int(line.split(':', 1)[1].strip())
    if length is None:
        return None
    return json.loads(sys.stdin.read(length))
def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.write('Content-Length: %d\r\n\r\n' % len(body))
    sys.stdout.flush()
    sys.stdout.buffer.write(body)
    sys.stdout.flush()
INIT_OK = os.environ.get('FAKE_INIT_OK') == '1'
PUSH = os.environ.get('FAKE_PUSH') == '1'
while True:
    msg = read_msg()
    if msg is None:
        break
    if msg.get('id') is not None and 'method' in msg:
        method = msg.get('method')
        if method == 'initialize':
            if INIT_OK:
                send({'jsonrpc': '2.0', 'id': msg['id'], 'result': {'capabilities': {'textDocumentSync': 1, 'diagnosticProvider': {}}}})
            else:
                send({'jsonrpc': '2.0', 'id': msg['id'], 'error': {'code': -32603, 'message': 'nope'}})
        elif method == 'shutdown':
            send({'jsonrpc': '2.0', 'id': msg['id'], 'result': None})
    else:
        if msg.get('method') == 'textDocument/didOpen' and PUSH:
            send({'jsonrpc': '2.0', 'method': 'textDocument/publishDiagnostics', 'params': {'uri': msg['params']['textDocument']['uri'], 'version': msg['params']['textDocument']['version'], 'diagnostics': [{'range': {'start': {'line': 0}, 'end': {'line': 0}}, 'message': 'boom', 'severity': 1}]}})
"#;

    fn fake_script_path() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("ulnclaw_lsp_fake_server_{n}.py"));
        std::fs::write(&p, FAKE_SERVER).expect("write fake server");
        p.to_string_lossy().into_owned()
    }

    fn spawn_client(init_ok: bool, push: bool) -> Result<LspClient, String> {
        let script = fake_script_path();
        let cmd = vec!["python3".to_string(), "-u".into(), script];
        let mut env = HashMap::new();
        env.insert("FAKE_INIT_OK".to_string(), if init_ok { "1" } else { "0" }.into());
        env.insert("FAKE_PUSH".to_string(), if push { "1" } else { "0" }.into());
        LspClient::spawn("fake", &cmd, "/tmp", "/tmp", &env, serde_json::json!({}), false)
    }

    #[test]
    fn initialize_handshake_and_shutdown() {
        let client = spawn_client(true, false);
        let client = client.expect("handshake");
        assert_eq!(client.state(), ClientState::Ready);
        client.shutdown();
        assert!(matches!(client.state(), ClientState::Exited));
    }

    #[test]
    fn initialize_error_marks_broken() {
        let client = spawn_client(false, false);
        assert!(client.is_err());
    }

    #[test]
    fn open_pushes_diagnostics() {
        let client = spawn_client(true, true);
        let client = client.expect("handshake");
        client
            .open_file("/tmp/a.py", "python", Some("x = 1\n"))
            .expect("open");
        // The push arrives asynchronously; poll briefly.
        let mut diags = Vec::new();
        for _ in 0..50 {
            diags = client.diagnostics_for("/tmp/a.py", true);
            if !diags.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(diags.len(), 1, "no diagnostics pushed");
        assert_eq!(diags[0].message, "boom");
        client.shutdown();
    }
}

