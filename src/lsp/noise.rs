//! Diagnostic noise filters.
//!
//! Port of hermes `agent/lsp/noise.py` — the mixin self-attribute filter. A
//! mixin-style class declaring `self.foo` in `__init__` and consuming it in
//! another method reads as "unknown attribute" to a checker that never sees the
//! mixin's own attribute bindings.

#[derive(Debug, Clone, PartialEq)]
pub struct Diagnostic {
    pub range: Option<serde_json::Value>,
    pub message: String,
    pub severity: Option<i64>,
    pub code: Option<serde_json::Value>,
    pub source: Option<String>,
    pub tags: Option<Vec<i64>>,
}

impl Diagnostic {
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let obj = v.as_object()?;
        Some(Self {
            range: obj.get("range").cloned(),
            message: obj.get("message").and_then(|m| m.as_str()).unwrap_or("").to_string(),
            severity: obj.get("severity").and_then(|s| s.as_i64()),
            code: obj.get("code").cloned(),
            source: obj.get("source").and_then(|s| s.as_str()).map(|s| s.to_string()),
            tags: obj.get("tags").and_then(|t| t.as_array()).map(|a| {
                a.iter().filter_map(|x| x.as_i64()).collect()
            }),
        })
    }

    pub fn key(&self) -> (String, u64) {
        (self.message.clone(), line_of(self.range.as_ref()))
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        if let Some(r) = &self.range {
            obj.insert("range".into(), r.clone());
        }
        obj.insert("message".into(), serde_json::Value::String(self.message.clone()));
        if let Some(s) = self.severity {
            obj.insert("severity".into(), serde_json::json!(s));
        }
        if let Some(c) = &self.code {
            obj.insert("code".into(), c.clone());
        }
        if let Some(s) = &self.source {
            obj.insert("source".into(), serde_json::Value::String(s.clone()));
        }
        if let Some(t) = &self.tags {
            obj.insert("tags".into(), serde_json::json!(t));
        }
        serde_json::Value::Object(obj)
    }
}

pub fn line_of(range: Option<&serde_json::Value>) -> u64 {
    range
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"))
        .and_then(|l| l.as_u64())
        .unwrap_or(0)
}

fn assigned_self_attributes(text: &str) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("self.") {
            if let Some((name, _)) = rest.split_once('=') {
                let name = name.trim();
                if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    set.insert(name.to_string());
                }
            }
        }
    }
    set
}

fn extract_self_attr(message: &str) -> Option<String> {
    let idx = message.find("self.")?;
    let rest = &message[idx + 5..];
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(rest[..end].to_string())
    }
}

/// Drop spurious "attribute unknown" diagnostics on `self.<name>` in a Python
/// file whose own source assigns that attribute somewhere.
pub fn drop_mixin_self_attributes(path: &str, text: Option<&str>, diags: &[Diagnostic]) -> Vec<Diagnostic> {
    let Some(text) = text else { return diags.to_vec() };
    if !(path.ends_with(".py") || path.ends_with(".pyi")) {
        return diags.to_vec();
    }
    let assigned = assigned_self_attributes(text);
    diags.iter()
        .filter(|d| {
            let msg = d.message.to_lowercase();
            let is_attr_unknown = msg.contains("cannot infer type of attribute")
                || msg.contains("reportattributeaccessissue")
                || (msg.contains("unknown attribute") && msg.contains("self"));
            if !is_attr_unknown {
                return true;
            }
            match extract_self_attr(&d.message) {
                Some(name) => !assigned.contains(&name),
                None => true,
            }
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(msg: &str) -> Diagnostic {
        Diagnostic {
            range: Some(serde_json::json!({"start": {"line": 3}})),
            message: msg.to_string(),
            severity: Some(1),
            code: None,
            source: Some("ty".into()),
            tags: None,
        }
    }

    #[test]
    fn keeps_regular_diagnostics() {
        let out = drop_mixin_self_attributes("/x/a.py", Some("x = 1\n"), &[d("Cannot determine type")]);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn drops_assigned_self_attribute() {
        let text = "class A:\n    def __init__(self):\n        self.foo = 1\n";
        let out = drop_mixin_self_attributes(
            "/x/a.py",
            Some(text),
            &[d("Cannot infer type of attribute `self.foo`")],
        );
        assert_eq!(out.len(), 0);
    }

    #[test]
    fn keeps_unassigned_self_attribute() {
        let text = "class A:\n    def __init__(self):\n        self.bar = 1\n";
        let out = drop_mixin_self_attributes(
            "/x/a.py",
            Some(text),
            &[d("Cannot infer type of attribute `self.foo`")],
        );
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn ignores_non_python_files() {
        let out = drop_mixin_self_attributes(
            "/x/a.ts",
            Some("self.foo = 1"),
            &[d("Cannot infer type of attribute `self.foo`")],
        );
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn line_of_reads_start_line() {
        assert_eq!(line_of(Some(&serde_json::json!({"start": {"line": 7}}))), 7);
        assert_eq!(line_of(None), 0);
    }
}
