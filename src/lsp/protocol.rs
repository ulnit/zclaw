//! Minimal LSP JSON-RPC 2.0 framer over byte streams.
//!
//! Wire format: `Content-Length: <bytes>\r\n\r\n<utf-8 JSON body>`.
//! Port of hermes `agent/lsp/protocol.py`: header cap 8 KiB, body cap 64 MiB,
//! clean-EOF-between-messages vs protocol-error distinction preserved.

use serde_json::{json, Value};
use std::io::{Read, Write};

pub const ERROR_CONTENT_MODIFIED: i64 = -32801;
pub const ERROR_METHOD_NOT_FOUND: i64 = -32601;

const MAX_HEADER_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// Clean EOF between messages (normal shutdown).
    Eof,
    /// Malformed framing or body.
    Protocol(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Eof => write!(f, "EOF"),
            FrameError::Protocol(s) => write!(f, "LSP protocol error: {s}"),
        }
    }
}

pub fn encode_message(obj: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(obj).expect("json serializes");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

fn read_header_line(r: &mut impl Read, limit: usize) -> Result<Option<Vec<u8>>, FrameError> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => {
                return if line.is_empty() {
                    Ok(None)
                } else {
                    Err(FrameError::Protocol("unexpected EOF mid-header".into()))
                };
            }
            Ok(_) => {
                line.push(byte[0]);
                if line.len() > limit {
                    return Err(FrameError::Protocol("header line exceeded limit".into()));
                }
                if line.ends_with(b"\r\n") {
                    line.truncate(line.len() - 2);
                    return Ok(Some(line));
                }
            }
            Err(e) => {
                if line.is_empty() && e.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(FrameError::Protocol(format!("read error: {e}")));
            }
        }
    }
}

/// Read one framed message. `Ok(None)` = clean EOF between messages.
pub fn read_message(r: &mut impl Read) -> Result<Option<Value>, FrameError> {
    let mut content_length: Option<String> = None;
    let mut header_bytes = 0usize;
    loop {
        let line = match read_header_line(r, MAX_HEADER_BYTES)? {
            None => {
                return if header_bytes == 0 {
                    Ok(None)
                } else {
                    Err(FrameError::Protocol(
                        "unexpected EOF while reading LSP headers".into(),
                    ))
                };
            }
            Some(l) => l,
        };
        header_bytes += line.len() + 2;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(FrameError::Protocol(
                "LSP header block exceeded 8 KiB without terminator".into(),
            ));
        }
        if line.is_empty() {
            break; // blank line ends the header block
        }
        let text = match std::str::from_utf8(&line) {
            Ok(t) => t,
            Err(_) => return Err(FrameError::Protocol("non-ASCII LSP header".into())),
        };
        let (key, value) = match text.split_once(':') {
            Some(kv) => kv,
            None => {
                return Err(FrameError::Protocol(format!(
                    "malformed LSP header line: {text:?}"
                )))
            }
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(FrameError::Protocol(format!(
                "malformed LSP header line: {text:?}"
            )));
        }
        if key.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.trim().to_string());
        }
    }
    let cl = content_length.ok_or_else(|| FrameError::Protocol("LSP message missing Content-Length".into()))?;
    let n: usize = cl
        .parse()
        .map_err(|_| FrameError::Protocol(format!("non-integer Content-Length: {cl:?}")))?;
    if n > MAX_BODY_BYTES {
        return Err(FrameError::Protocol(format!("unreasonable Content-Length: {n}")));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)
        .map_err(|e| FrameError::Protocol(format!("truncated LSP body: {e}")))?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| FrameError::Protocol(format!("invalid JSON in LSP body: {e}")))
}

pub fn make_notification(method: &str, params: Value) -> Value {
    if params.is_null() {
        json!({"jsonrpc": "2.0", "method": method})
    } else {
        json!({"jsonrpc": "2.0", "method": method, "params": params})
    }
}

pub fn make_request(req_id: i64, method: &str, params: Value) -> Value {
    if params.is_null() {
        json!({"jsonrpc": "2.0", "id": req_id, "method": method})
    } else {
        json!({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    }
}

pub fn make_response(req_id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": req_id, "result": result})
}

pub fn make_error_response(req_id: Value, code: i64, message: &str, data: Value) -> Value {
    let mut err = json!({"code": code, "message": message});
    if !data.is_null() {
        err["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": req_id, "error": err})
}

/// `(kind, key)`: kind ∈ request/response/notification/invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageKind {
    Request(Value),
    Response(Value),
    Notification(String),
    Invalid,
}

pub fn classify_message(msg: &Value) -> MessageKind {
    let obj = match msg.as_object() {
        Some(o) => o,
        None => return MessageKind::Invalid,
    };
    if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        return MessageKind::Invalid;
    }
    if let Some(id) = obj.get("id") {
        if obj.contains_key("method") {
            return MessageKind::Request(id.clone());
        }
        if obj.contains_key("result") || obj.contains_key("error") {
            return MessageKind::Response(id.clone());
        }
        return MessageKind::Invalid;
    }
    match obj.get("method").and_then(|m| m.as_str()) {
        Some(m) => MessageKind::Notification(m.to_string()),
        None => MessageKind::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(msg: Value) -> Value {
        let bytes = encode_message(&msg);
        let mut cur = std::io::Cursor::new(bytes);
        read_message(&mut cur).unwrap().unwrap()
    }

    #[test]
    fn encodes_with_exact_content_length() {
        let msg = make_request(1, "initialize", json!({"x": 1}));
        let bytes = encode_message(&msg);
        let header_end = bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap();
        let header = String::from_utf8_lossy(&bytes[..header_end]).to_string();
        let body_len = bytes.len() - header_end - 4;
        assert_eq!(header, format!("Content-Length: {body_len}"));
    }

    #[test]
    fn reads_clean_eof_between_messages() {
        let bytes = encode_message(&make_notification("initialized", json!({})));
        let mut cur = std::io::Cursor::new(bytes);
        assert!(read_message(&mut cur).unwrap().is_some());
        assert!(matches!(read_message(&mut cur), Ok(None)));
    }

    #[test]
    fn rejects_missing_content_length() {
        let raw = b"Content-Type: application/vscode-jsonrpc\r\n\r\n{}";
        let mut cur = std::io::Cursor::new(raw.to_vec());
        match read_message(&mut cur) {
            Err(FrameError::Protocol(m)) => assert!(m.contains("Content-Length")),
            other => panic!("expected protocol error, got {other:?}"),
        }
    }

    #[test]
    fn rejects_bad_json_body() {
        let raw = b"Content-Length: 3\r\n\r\nxyz";
        let mut cur = std::io::Cursor::new(raw.to_vec());
        match read_message(&mut cur) {
            Err(FrameError::Protocol(m)) => assert!(m.contains("invalid JSON")),
            other => panic!("expected protocol error, got {other:?}"),
        }
    }

    #[test]
    fn classifies_envelopes() {
        assert_eq!(
            classify_message(&json!({"jsonrpc":"2.0","id":1,"method":"x"})),
            MessageKind::Request(json!(1))
        );
        assert_eq!(
            classify_message(&json!({"jsonrpc":"2.0","id":1,"result":null})),
            MessageKind::Response(json!(1))
        );
        assert_eq!(
            classify_message(&json!({"jsonrpc":"2.0","method":"m"})),
            MessageKind::Notification("m".into())
        );
        assert_eq!(classify_message(&json!({"id":1})), MessageKind::Invalid);
    }

    #[test]
    fn roundtrips_unicode_params() {
        let msg = make_request(7, "textDocument/didOpen", json!({"text": "héllo 中文"}));
        assert_eq!(roundtrip(msg.clone()), msg);
    }

    #[test]
    fn read_handles_multiple_messages_in_one_stream() {
        let mut bytes = encode_message(&make_notification("a", json!(1)));
        bytes.extend(encode_message(&make_notification("b", json!(2))));
        let mut cur = std::io::Cursor::new(bytes);
        let first = read_message(&mut cur).unwrap().unwrap();
        let second = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(first["method"], "a");
        assert_eq!(second["method"], "b");
    }
}
