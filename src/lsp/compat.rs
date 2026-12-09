//! Which projects a native checker can serve without changing what the project means.
//!
//! Port of hermes `agent/lsp/compat.py`: tsrs implements TypeScript 7, which removed
//! options TypeScript 6 deprecated; ty does not read pyright's configuration. A project
//! depending on the replaced checker's behaviour keeps getting that checker.

use std::collections::HashSet;
use std::path::Path;

/// compilerOptions TypeScript 7 rejects; `None` = any value.
fn ts7_removed(key: &str) -> Option<Option<&'static [&'static str]>> {
    match key {
        "baseUrl" | "outFile" | "downlevelIteration" | "ignoreDeprecations" => Some(None),
        "target" => Some(Some(&["es3", "es5"])),
        "moduleResolution" => Some(Some(&["node", "node10", "classic"])),
        "module" => Some(Some(&["amd", "umd", "system", "none"])),
        "esModuleInterop" | "allowSyntheticDefaultImports" | "alwaysStrict" => Some(Some(&["false"])),
        _ => None,
    }
}

const MAX_CONFIGS: usize = 16;

/// JSON from tsconfig's JSONC: drop comments and trailing commas outside strings.
pub fn strip_jsonc(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1] as char);
                i += 1;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if text[i..].starts_with("//") {
            match text[i..].find('\n') {
                Some(nl) => i += nl,
                None => i = bytes.len(),
            }
            continue;
        } else if text[i..].starts_with("/*") {
            match text[i + 2..].find("*/") {
                Some(end) => i = end + i + 2 + 2,
                None => i = bytes.len(),
            }
            continue;
        } else if c == '}' || c == ']' {
            while out.ends_with(char::is_whitespace) {
                out.pop();
            }
            if out.ends_with(',') {
                out.pop();
            }
            out.push(c);
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

fn read_tsconfig(path: &Path) -> Result<serde_json::Value, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    // utf-8-sig: strip a leading BOM.
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let stripped = strip_jsonc(raw);
    serde_json::from_str(&stripped).map_err(|e| e.to_string())
}

fn extends_paths(config_path: &Path, root: &Path, data: &serde_json::Value) -> Result<Vec<std::path::PathBuf>, String> {
    let here = config_path.parent().unwrap_or(root);
    let mut found = Vec::new();
    let mut push_spec = |spec: &str| {
        let path = if spec.starts_with('.') || spec.starts_with('/') {
            crate::lsp::workspace::normalize_path(&here.join(spec).to_string_lossy())
        } else {
            root.join("node_modules").join(spec)
        };
        let path = if path.is_dir() {
            path.join("tsconfig.json")
        } else if !path.to_string_lossy().ends_with(".json") && !path.exists() {
            let mut p = path.into_os_string();
            p.push(".json");
            std::path::PathBuf::from(p)
        } else {
            path
        };
        found.push(path);
    };
    let specs = match data.get("extends") {
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        Some(serde_json::Value::Array(a)) => {
            let mut out = Vec::new();
            for s in a {
                match s.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err("extends is not a path or a list of paths".into()),
                }
            }
            out
        }
        _ => Vec::new(),
    };
    for spec in &specs {
        push_spec(spec);
    }
    if let Some(serde_json::Value::Array(refs)) = data.get("references") {
        for r in refs {
            if let Some(rp) = r.get("path").and_then(|p| p.as_str()) {
                let path = crate::lsp::workspace::normalize_path(&here.join(rp).to_string_lossy());
                let path = if path.is_dir() { path.join("tsconfig.json") } else { path };
                found.push(path);
            }
        }
    }
    Ok(found)
}

fn uses_removed_option(options: &serde_json::Value) -> bool {
    let obj = match options.as_object() {
        Some(o) => o,
        None => return false,
    };
    for key in [
        "baseUrl", "outFile", "downlevelIteration", "ignoreDeprecations", "target",
        "moduleResolution", "module", "esModuleInterop", "allowSyntheticDefaultImports", "alwaysStrict",
    ] {
        let Some(value) = obj.get(key) else { continue };
        match ts7_removed(key) {
            Some(None) => return true,
            Some(Some(bad_values)) => {
                let v = match value {
                    serde_json::Value::String(s) => s.to_lowercase(),
                    serde_json::Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                if bad_values.contains(&v.as_str()) {
                    return true;
                }
            }
            None => {}
        }
    }
    false
}

/// True iff the project's tsconfig/jsconfig (with everything it extends or references)
/// sets an option TypeScript 7 removed, or cannot be read.
pub fn tsconfig_needs_typescript6(root: &str) -> bool {
    let root = Path::new(root);
    let mut pending: Vec<std::path::PathBuf> = ["tsconfig.json", "jsconfig.json"]
        .iter()
        .filter(|n| root.join(n).is_file())
        .map(|n| root.join(n))
        .collect();
    let mut seen: HashSet<std::path::PathBuf> = HashSet::new();
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        if seen.len() >= MAX_CONFIGS {
            return true;
        }
        match read_tsconfig(&path) {
            Ok(data) => {
                if uses_removed_option(data.get("compilerOptions").unwrap_or(&serde_json::Value::Null)) {
                    return true;
                }
                match extends_paths(&path, root, &data) {
                    Ok(mut more) => pending.append(&mut more),
                    Err(_) => return true,
                }
            }
            Err(_) => return true,
        }
    }
    false
}

/// True iff the project configures pyright (`pyrightconfig.json`, `[tool.pyright]` or
/// `[tool.basedpyright]`) and not ty (`ty.toml`, `[tool.ty]`).
pub fn project_configures_pyright(root: &str) -> bool {
    let root = Path::new(root);
    if root.join("ty.toml").is_file() {
        return false;
    }
    let mut tool_keys: HashSet<String> = HashSet::new();
    let pyproject = root.join("pyproject.toml");
    if pyproject.is_file() {
        match std::fs::read(&pyproject) {
            Ok(bytes) => match std::str::from_utf8(&bytes).map_err(|_| "utf8".to_string()).and_then(|t| t.parse::<toml::Value>().map_err(|e| e.to_string())) {
                Ok(v) => {
                    if let Some(tool) = v.get("tool").and_then(|t| t.as_table()) {
                        tool_keys = tool.keys().cloned().collect();
                    }
                }
                Err(_) => return true, // unreadable config counts as "needs the old checker"
            },
            Err(_) => return true,
        }
    }
    if tool_keys.contains("ty") {
        return false;
    }
    root.join("pyrightconfig.json").is_file()
        || tool_keys.contains("pyright")
        || tool_keys.contains("basedpyright")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_comments_and_trailing_commas() {
        let jsonc = r#"{
            // a comment
            "compilerOptions": {
                "strict": true, /* trailing */
            },
        }"#;
        let stripped = strip_jsonc(jsonc);
        let v: serde_json::Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(v["compilerOptions"]["strict"], true);
    }

    #[test]
    fn keeps_urls_inside_strings() {
        let jsonc = r#"{"a": "http://x // y", "b": 1}"#;
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(jsonc)).unwrap();
        assert_eq!(v["a"], "http://x // y");
    }

    #[test]
    fn detects_baseurl() {
        let d = std::env::temp_dir().join(format!("ulnclaw-lsp-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("tsconfig.json"),
            r#"{"compilerOptions": {"baseUrl": "src"}}"#,
        )
        .unwrap();
        assert!(tsconfig_needs_typescript6(d.to_str().unwrap()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn modern_tsconfig_passes() {
        let d = std::env::temp_dir().join(format!("ulnclaw-lsp-compat2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("tsconfig.json"),
            r#"{"compilerOptions": {"strict": true, "module": "esnext"}}"#,
        )
        .unwrap();
        assert!(!tsconfig_needs_typescript6(d.to_str().unwrap()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unreadable_tsconfig_fails_closed() {
        let d = std::env::temp_dir().join(format!("ulnclaw-lsp-compat3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("tsconfig.json"), "{not json").unwrap();
        assert!(tsconfig_needs_typescript6(d.to_str().unwrap()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn pyright_config_detected() {
        let d = std::env::temp_dir().join(format!("ulnclaw-lsp-compat4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("pyrightconfig.json"), "{}").unwrap();
        assert!(project_configures_pyright(d.to_str().unwrap()));
        // ty.toml wins even with pyrightconfig.json present.
        std::fs::write(d.join("ty.toml"), "").unwrap();
        assert!(!project_configures_pyright(d.to_str().unwrap()));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
