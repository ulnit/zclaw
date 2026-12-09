//! Managed-file surface for the desktop FileBrowser (hermes
//! `web_routers/files.py` parity): list, read, download, mkdir, upload and
//! delete under a managed root, with home credential stores refused.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Same cap as hermes `_MANAGED_FILE_MAX_BYTES`.
pub const MANAGED_FILE_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// Desktop's FileBrowser root: `<home>/managed_files` unless
/// `ULNCLAW_MANAGED_FILES_ROOT` pins an absolute directory (hermes'
/// `HERMES_MANAGED_FILES_ROOT`).
pub fn managed_root() -> PathBuf {
    if let Ok(p) = std::env::var("ULNCLAW_MANAGED_FILES_ROOT") {
        let p = PathBuf::from(p);
        if p.is_absolute() {
            return p;
        }
    }
    crate::config::ulnclaw_home().join("managed_files")
}

fn canonical(p: &Path, require_exists: bool) -> Result<PathBuf, String> {
    if require_exists && !p.exists() {
        return Err("Path not found".into());
    }
    // Lexical canonicalization (symlink-resolving omitted: std has no
    // realpath; components-normalized + root check below).
    let mut out = PathBuf::new();
    for c in p.components() {
        use std::path::Component;
        match c {
            Component::ParentDir => { out.pop(); }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn path_is_under(root: &Path, target: &Path) -> bool {
    target.starts_with(root)
}

/// Sensitive names never listed/read/written (hermes `_is_sensitive_path`).
pub fn is_sensitive_path(path: &Path) -> bool {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    matches!(
        name,
        ".env" | ".env.local" | ".env.production" | "auth.json" | "credentials.json"
            | "tokens.json" | "gateway-tokens.json" | ".netrc" | ".npmrc" | ".pypirc"
            | "id_rsa" | "id_ed25519" | ".ssh" | ".gnupg" | ".aws" | ".kube"
    ) || name.starts_with(".env.")
}

fn deny_write(target: &Path) -> Result<(), String> {
    if is_sensitive_path(target) {
        return Err("Access to sensitive files is not allowed".into());
    }
    Ok(())
}

/// Resolve a user-supplied path against the managed root. Empty/`.`/`/`
/// means the root itself; relative paths must not contain `..`.
pub fn resolve_managed_path(raw: &str, for_write: bool) -> Result<(PathBuf, PathBuf), String> {
    let root = canonical(&managed_root(), false).map_err(|e| e)?;
    if for_write {
        // hermes creates the managed root on demand (create_root=True).
        std::fs::create_dir_all(&root).map_err(|e| format!("Could not create managed root: {e}"))?;
    }
    let target = if raw.is_empty() || raw == "." || raw == "/" {
        root.clone()
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            canonical(&p, !for_write)?
        } else {
            if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                return Err("Path cannot contain '..'".into());
            }
            canonical(&root.join(p), !for_write)?
        }
    };
    if !path_is_under(&root, &target) {
        return Err("Path outside managed files root".into());
    }
    Ok((root, target))
}

fn file_entry(target: &Path) -> Option<Value> {
    let name = target.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let md = std::fs::metadata(target).ok()?;
    let is_dir = md.is_dir();
    let mime = if is_dir {
        Value::Null
    } else {
        json!(mime_guess(&name))
    };
    Some(json!({
        "name": name,
        "path": target.display().to_string(),
        "is_directory": is_dir,
        "size": if is_dir { Value::Null } else { json!(md.len()) },
        "mtime": md.modified().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        "mime_type": mime,
    }))
}

fn mime_guess(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "wasm" => "application/wasm",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "yaml" | "yml" => "text/yaml",
        "toml" => "text/toml",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn response_meta(root: &Path) -> Value {
    json!({
        "root": root.display().to_string(),
        "locked_root": root.display().to_string(),
        "can_change_path": false,
    })
}

fn with_meta(mut v: Value, root: &Path) -> Value {
    if let Some(obj) = v.as_object_mut() {
        if let Some(meta) = response_meta(root).as_object() {
            for (k, val) in meta {
                obj.insert(k.clone(), val.clone());
            }
        }
    }
    v
}

/// `GET /api/files` — one directory listing.
pub fn list(raw: &str) -> Result<Value, (u16, String)> {
    let (root, target) = resolve_managed_path(raw, false).map_err(|e| (400u16, e))?;
    if !target.exists() {
        return Err((404, "Path not found".into()));
    }
    if !target.is_dir() {
        return Err((400, "Path is not a directory".into()));
    }
    let mut entries = Vec::new();
    let rd = std::fs::read_dir(&target).map_err(|e| (500u16, format!("Could not read directory: {e}")))?;
    for entry in rd.flatten() {
        let p = entry.path();
        if is_sensitive_path(&p) {
            continue;
        }
        if let Some(v) = file_entry(&p) {
            entries.push(v);
        }
    }
    entries.sort_by(|a, b| {
        let ad = a["is_directory"].as_bool().unwrap_or(false);
        let bd = b["is_directory"].as_bool().unwrap_or(false);
        (!ad).cmp(&!bd).then_with(|| {
            a["name"].as_str().unwrap_or("").to_lowercase().cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    let parent = if target.parent() != Some(target.as_path()) && target != root {
        target.parent().map(|p| p.display().to_string())
    } else {
        None
    };
    Ok(with_meta(json!({
        "path": target.display().to_string(),
        "parent": parent,
        "entries": entries,
    }), &root))
}

/// `GET /api/files/read` — small file text/bytes body.
pub fn read(raw: &str) -> Result<(Vec<u8>, String), (u16, String)> {
    let (_, target) = resolve_managed_path(raw, false).map_err(|e| (400u16, e))?;
    if !target.exists() {
        return Err((404, "File not found".into()));
    }
    if !target.is_file() {
        return Err((400, "Path is not a file".into()));
    }
    if is_sensitive_path(&target) {
        return Err((403, "Access to sensitive files is not allowed".into()));
    }
    let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    if size > MANAGED_FILE_MAX_BYTES {
        return Err((413, "File is too large".into()));
    }
    let bytes = std::fs::read(&target).map_err(|e| (500u16, format!("Could not read file: {e}")))?;
    let mime = mime_guess(target.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    Ok((bytes, mime))
}

/// `POST /api/files/mkdir` — create a directory (parent must exist).
pub fn mkdir(raw: &str) -> Result<Value, (u16, String)> {
    let (root, target) = resolve_managed_path(raw, true).map_err(|e| (400u16, e))?;
    if is_sensitive_path(&target) {
        return Err((403, "Access to sensitive files is not allowed".into()));
    }
    if target.exists() {
        return Err((409, "Path already exists".into()));
    }
    std::fs::create_dir(&target).map_err(|e| (500u16, format!("Could not create directory: {e}")))?;
    Ok(with_meta(json!({ "ok": true, "path": target.display().to_string() }), &root))
}

/// `POST /api/files/upload` — write bytes to a path (multipart in hermes;
/// raw body here, same destination semantics).
pub fn upload(raw: &str, bytes: &[u8]) -> Result<Value, (u16, String)> {
    let (root, target) = resolve_managed_path(raw, true).map_err(|e| (400u16, e))?;
    deny_write(&target).map_err(|e| (403u16, e))?;
    if let Some(parent) = target.parent() {
        if !parent.is_dir() {
            return Err((409, "Parent directory does not exist".into()));
        }
    }
    std::fs::write(&target, bytes).map_err(|e| (500u16, format!("Could not write file: {e}")))?;
    Ok(with_meta(json!({ "ok": true, "path": target.display().to_string() }), &root))
}

/// `DELETE /api/files` — file or directory; directories need `recursive`.
pub fn delete(raw: &str, recursive: bool) -> Result<Value, (u16, String)> {
    let (root, target) = resolve_managed_path(raw, false).map_err(|e| (400u16, e))?;
    deny_write(&target).map_err(|e| (403u16, e))?;
    if target == root {
        return Err((400, "Cannot delete the managed files root".into()));
    }
    if !target.exists() {
        return Err((404, "Path not found".into()));
    }
    let result = if target.is_dir() {
        if recursive {
            std::fs::remove_dir_all(&target)
        } else {
            std::fs::remove_dir(&target)
        }
    } else {
        std::fs::remove_file(&target)
    };
    result.map_err(|e| {
        if target.is_dir() && !recursive {
            (409u16, format!("Could not delete path: {e}"))
        } else {
            (500u16, format!("Could not delete path: {e}"))
        }
    })?;
    Ok(with_meta(json!({ "ok": true, "path": target.display().to_string() }), &root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn sensitive_names_refused() {
        assert!(is_sensitive_path(Path::new("/x/.env")));
        assert!(is_sensitive_path(Path::new("/x/.env.production")));
        assert!(is_sensitive_path(Path::new("/x/gateway-tokens.json")));
        assert!(!is_sensitive_path(Path::new("/x/notes.txt")));
    }

    #[test]
    fn resolve_rejects_escape_and_dotdot() {
        let _guard = env_lock();
        let root = std::env::temp_dir().join("ulnclaw-mf-test");
        std::env::set_var("ULNCLAW_MANAGED_FILES_ROOT", &root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(resolve_managed_path("../etc/passwd", false).is_err());
        assert!(resolve_managed_path("/etc/passwd", false).is_err());
        let (resolved_root, inside) = resolve_managed_path("sub/file.txt", true).unwrap();
        assert!(inside.starts_with(&resolved_root));
        assert_eq!(resolved_root.canonicalize().unwrap(), root.canonicalize().unwrap());
        std::env::remove_var("ULNCLAW_MANAGED_FILES_ROOT");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mkdir_list_upload_delete_roundtrip() {
        let _guard = env_lock();
        let root = std::env::temp_dir().join("ulnclaw-mf-rt");
        std::env::set_var("ULNCLAW_MANAGED_FILES_ROOT", &root);
        let _ = std::fs::create_dir_all(&root);
        mkdir("docs").unwrap();
        upload("docs/a.txt", b"hello").unwrap();
        let listing = list("").unwrap();
        let names: Vec<&str> = listing["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"docs"));
        let (bytes, _) = read("docs/a.txt").unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(delete("docs", false).unwrap_err().0, 409);
        assert!(delete("docs", true).is_ok());
        std::env::remove_var("ULNCLAW_MANAGED_FILES_ROOT");
        let _ = std::fs::remove_dir_all(&root);
    }
}
