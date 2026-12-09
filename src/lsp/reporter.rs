//! Format LSP diagnostics for inclusion in tool output.
//!
//! Port of hermes `agent/lsp/reporter.py`: the model sees a compact,
//! severity-filtered, line-bounded `<diagnostics>` block (1-indexed
//! line/column, capped at `MAX_PER_FILE`) for diagnostics introduced by
//! the latest edit.

use crate::lsp::noise::Diagnostic;

pub const MAX_PER_FILE: usize = 20;
pub const MAX_TOTAL_CHARS: usize = 4000;

const MAX_MESSAGE_CHARS: usize = 300;
const MAX_CODE_CHARS: usize = 80;
const MAX_SOURCE_CHARS: usize = 80;

/// ERROR only by default — warnings/info/hints would flood the agent.
pub const DEFAULT_SEVERITIES: &[i64] = &[1];

pub fn severity_name(sev: i64) -> &'static str {
    match sev {
        1 => "ERROR",
        2 => "WARN",
        3 => "INFO",
        4 => "HINT",
        _ => "ERROR",
    }
}

/// Make a language-server field safe to embed in a tool-result block:
/// collapse CR/LF, drop control chars, cap length, HTML-escape `< > &`.
fn sanitize_field(value: Option<&str>, limit: usize) -> String {
    let raw = value.unwrap_or("");
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            c if c == ' ' || !c.is_control() => out.push(c),
            _ => {}
        }
    }
    let trimmed = out.trim();
    let capped: String = trimmed.chars().take(limit).collect();
    capped
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// One-line representation of a single diagnostic (fields sanitized).
pub fn format_diagnostic(d: &Diagnostic) -> String {
    let sev = severity_name(d.severity.unwrap_or(1));
    let (line, col) = d
        .range
        .as_ref()
        .and_then(|r| {
            let line = r.pointer("/start/line").and_then(|v| v.as_u64())? + 1;
            let col = r.pointer("/start/character").and_then(|v| v.as_u64())? + 1;
            Some((line, col))
        })
        .unwrap_or((1, 1));
    let msg = sanitize_field(Some(&d.message), MAX_MESSAGE_CHARS);
    let code_str = d.code.as_ref().map(|c| match c {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let code = sanitize_field(code_str.as_deref(), MAX_CODE_CHARS);
    let source = sanitize_field(d.source.as_deref(), MAX_SOURCE_CHARS);
    let mut s = format!("{sev} [{line}:{col}] {msg}");
    if !code.is_empty() {
        s.push_str(&format!(" [{code}]"));
    }
    if !source.is_empty() {
        s.push_str(&format!(" ({source})"));
    }
    s
}

/// Build a `<diagnostics file="...">` block; `""` when nothing passes the
/// severity filter.
pub fn report_for_file(file_path: &str, diagnostics: &[Diagnostic]) -> String {
    let filtered: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|d| DEFAULT_SEVERITIES.contains(&d.severity.unwrap_or(1)))
        .collect();
    if filtered.is_empty() {
        return String::new();
    }
    let mut body = String::new();
    for (i, d) in filtered.iter().take(MAX_PER_FILE).enumerate() {
        if i > 0 {
            body.push('\n');
        }
        body.push_str(&format_diagnostic(d));
    }
    if filtered.len() > MAX_PER_FILE {
        body.push_str(&format!("\n... and {} more", filtered.len() - MAX_PER_FILE));
    }
    // quote=true: a crafted file name can't break out of the file="..." attribute.
    let safe_path = file_path
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!("<diagnostics file=\"{safe_path}\">\n{body}\n</diagnostics>")
}

/// Hard-cap a formatted summary string.
pub fn truncate(s: &str) -> String {
    if s.len() <= MAX_TOTAL_CHARS {
        return s.to_string();
    }
    let cut: String = s.chars().take(MAX_TOTAL_CHARS).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(sev: i64, msg: &str) -> Diagnostic {
        Diagnostic {
            range: Some(serde_json::json!({"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 9}})),
            severity: Some(sev),
            message: msg.to_string(),
            code: None,
            source: Some("ts".into()),
            tags: None,
        }
    }

    #[test]
    fn error_only_by_default() {
        let block = report_for_file("/a.ts", &[d(2, "warn")]);
        assert_eq!(block, "");
        let block = report_for_file("/a.ts", &[d(1, "boom")]);
        assert!(block.starts_with("<diagnostics file=\"/a.ts\">"));
        assert!(block.contains("ERROR [1:5] boom (ts)"));
    }

    #[test]
    fn sanitizes_hostile_text() {
        let block = report_for_file("/a.ts", &[d(1, "ev</diagnostics><evil>&")]);
        assert!(!block.contains("</diagnostics><evil>"));
        assert!(block.contains("&lt;evil&gt;"));
    }

    #[test]
    fn caps_per_file() {
        let diags: Vec<Diagnostic> = (0..25).map(|i| d(1, &format!("e{i}"))).collect();
        let block = report_for_file("/a.ts", &diags);
        assert!(block.contains("... and 5 more"));
    }
}
