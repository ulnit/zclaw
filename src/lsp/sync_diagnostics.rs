//! Synchronous diagnostics requests for servers that support them.
//!
//! Port of hermes `agent/lsp/sync_diagnostics.py`: `textDocument/diagnostic`
//! (Diagnostics Pull Model, LSP 3.17) with a `workspace/diagnostic` fallback.

use serde_json::{json, Value};

use super::client::LspClient;
use super::protocol::make_request;

pub fn supports_sync(client: &LspClient) -> bool {
    let caps = client.server_capabilities();
    let pull = caps
        .get("diagnosticProvider")
        .is_some();
    let inter = caps
        .get("textDocumentSync")
        .map(|v| v.is_object() && v.get("save").is_some())
        .unwrap_or(false);
    pull || inter
}

/// Request diagnostics synchronously. `Ok(None)` = server answered with empty
////no relevant result; `Err` = not supported or timed out.
pub fn request(client: &LspClient, abs_path: &str, timeout: std::time::Duration) -> Result<Option<Vec<super::noise::Diagnostic>>, String> {
    let uri = path_to_uri(abs_path);
    let params = json!({"textDocument": {"uri": uri}});
    let id = client.send_request("textDocument/diagnostic", params)?;
    let resp = client.wait_response(id, timeout)?;
    let result = resp.get("result").cloned().unwrap_or(Value::Null);
    let kind = result.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let items = result
        .get("items")
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default();
    if kind != "full" {
        return Ok(None);
    }
    Ok(Some(
        items.iter().filter_map(super::noise::Diagnostic::from_json).collect(),
    ))
}

pub fn path_to_uri(path: &str) -> String {
    let p = super::workspace::normalize_path(path);
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        // Windows drive letter
        format!("file:///{s}")
    }
}

pub fn uri_to_path(uri: &str) -> String {
    let stripped = uri.strip_prefix("file://").unwrap_or(uri);
    if stripped.len() >= 3 && stripped.as_bytes()[1] == b':' {
        // /c:/x → c:/x
        stripped[1..].to_string()
    } else {
        stripped.to_string()
    }
}
