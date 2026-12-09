//! LSP event log: one JSONL file per host, appended by every session.
//!
//! Port of hermes `agent/lsp/eventlog.py`. A debugging aid, not a product surface:
//! nothing reads it back in-process (a wrong `abs_path` there once hid a bug for weeks),
//! and it is never uploaded. The file is UTF-8 JSONL under `<config>/lsp/events.jsonl`,
//! capped at `MAX_BYTES` by halving.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use super::config::lsp_config_home;

const MAX_BYTES: u64 = 4 * 1024 * 1024;

fn events_path() -> PathBuf {
    lsp_config_home().join("lsp").join("events.jsonl")
}

fn now_iso() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

struct Global {
    file: Option<std::fs::File>,
    path: PathBuf,
}

fn global() -> &'static Mutex<Global> {
    static G: std::sync::OnceLock<Mutex<Global>> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        Mutex::new(Global { file: None, path: events_path() })
    })
}

fn write_line(line: &serde_json::Value) {
    let g = global();
    let Ok(mut g) = g.lock() else { return };
    if g.file.is_none() {
        if let Some(parent) = g.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        g.file = std::fs::OpenOptions::new().create(true).append(true).open(&g.path).ok();
    }
    let Some(file) = g.file.as_mut() else { return };
    let mut bytes = serde_json::to_vec(line).unwrap_or_default();
    bytes.push(b'\n');
    if file.write_all(&bytes).is_err() {
        g.file = None;
        return;
    }
    let _ = file.flush();
    if let Ok(md) = std::fs::metadata(&g.path) {
        if md.len() > MAX_BYTES {
            g.file = None;
            let _ = halve_file(&g.path);
        }
    }
}

fn halve_file(path: &PathBuf) -> std::io::Result<()> {
    let data = std::fs::read(path)?;
    let mid = data.len() / 2;
    let cut = match data[mid..].iter().position(|b| *b == b'\n') {
        Some(pos) => mid + pos + 1,
        None => data.len(),
    };
    std::fs::write(path, &data[cut..])
}

fn emit(kind: &str, fields: &[(&str, serde_json::Value)]) {
    let mut obj = serde_json::Map::new();
    obj.insert("ts".into(), serde_json::Value::String(now_iso()));
    obj.insert("kind".into(), serde_json::Value::String(kind.into()));
    for (k, v) in fields {
        obj.insert((*k).to_string(), v.clone());
    }
    write_line(&serde_json::Value::Object(obj));
}

pub fn log_spawn(server_id: &str, abs_path: &str, command: &[String], elapsed_ms: u128) {
    emit(
        "spawn",
        &[
            ("server", json_str(server_id)),
            ("path", json_str(abs_path)),
            ("command", serde_json::json!(command)),
            ("elapsed_ms", serde_json::json!(elapsed_ms)),
        ],
    );
}

pub fn log_diagnostics(server_id: &str, abs_path: &str, count: usize) {
    emit(
        "diagnostics",
        &[
            ("server", json_str(server_id)),
            ("path", json_str(abs_path)),
            ("count", serde_json::json!(count)),
        ],
    );
}

pub fn log_clean(server_id: &str, abs_path: &str) {
    emit(
        "clean",
        &[("server", json_str(server_id)), ("path", json_str(abs_path))],
    );
}

pub fn log_timeout(server_id: &str, abs_path: &str, kind: &str) {
    emit(
        "timeout",
        &[
            ("server", json_str(server_id)),
            ("path", json_str(abs_path)),
            ("detail", json_str(kind)),
        ],
    );
}

pub fn log_broken(server_id: &str, abs_path: &str, error: &str) {
    emit(
        "broken",
        &[
            ("server", json_str(server_id)),
            ("path", json_str(abs_path)),
            ("error", json_str(error)),
        ],
    );
}

fn json_str(s: &str) -> serde_json::Value {
    serde_json::Value::String(s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_jsonl_lines() {
        std::env::set_var("ULNCLAW_HOME", "/tmp/ulnclaw-lsp-eventlog-test");
        let _ = std::fs::remove_dir_all("/tmp/ulnclaw-lsp-eventlog-test");
        log_clean("ty", "/tmp/x.py");
        log_diagnostics("ty", "/tmp/x.py", 3);
        let path = events_path();
        let data = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = data.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["kind"], "clean");
        assert_eq!(first["server"], "ty");
        std::env::remove_var("ULNCLAW_HOME");
        let _ = std::fs::remove_dir_all("/tmp/ulnclaw-lsp-eventlog-test");
    }
}
