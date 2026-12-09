//! Final RPC parity sweep — the small desktop-referenced routes that
//! remained after the per-area batches: fs rename/stat (File Browser),
//! skills content + lock (editor), cron live-run cancel, cached MCP tools.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// fs rename / stat
// ---------------------------------------------------------------------------

fn validate_rename_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("name must not be empty".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err("name must not contain path separators".to_string());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("name must not be '.' or '..'".to_string());
    }
    Ok(trimmed.to_string())
}

/// `POST /api/fs/rename` — rename a workspace file or directory in place.
pub fn fs_rename(path: &str, new_name: &str) -> Result<Value, String> {
    let name = validate_rename_name(new_name)?;
    let src = PathBuf::from(path);
    if !src.exists() {
        return Err(format!("path does not exist: {path}"));
    }
    let parent = src.parent().ok_or_else(|| "path has no parent".to_string())?;
    let dst = parent.join(&name);
    if dst.exists() {
        return Err(format!("destination already exists: {}", dst.display()));
    }
    std::fs::rename(&src, &dst)
        .map_err(|e| format!("atomic rename failed ({}): {e}", dst.display()))?;
    Ok(json!({"ok": true, "path": dst.display().to_string()}))
}

/// `GET /api/fs/stat?path=` — lstat-shaped metadata for the File Browser.
pub fn fs_stat(path: &str) -> Result<Value, String> {
    let p = Path::new(path);
    let meta = std::fs::symlink_metadata(p).map_err(|e| format!("stat failed: {e}"))?;
    let kind = if meta.file_type().is_symlink() {
        "symlink"
    } else if meta.is_dir() {
        "dir"
    } else if meta.is_file() {
        "file"
    } else {
        "other"
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);
    Ok(json!({
        "path": path,
        "name": p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        "kind": kind,
        "size": if meta.is_dir() { Value::Null } else { json!(meta.len()) },
        "modified_ms": modified,
        "readonly": meta.permissions().readonly(),
    }))
}

// ---------------------------------------------------------------------------
// skills content + lock
// ---------------------------------------------------------------------------

fn skills_root() -> PathBuf {
    crate::config::ulnclaw_home().join("skills")
}

fn find_skill_md(name: &str) -> Option<PathBuf> {
    let dir = skills_root().join(name);
    let direct = dir.join("SKILL.md");
    if direct.is_file() {
        return Some(direct);
    }
    // category subdirectories (skills/<category>/<name>/SKILL.md)
    let root = skills_root();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return None;
    };
    for entry in entries.flatten() {
        let candidate = entry.path().join(name).join("SKILL.md");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// `GET /api/skills/content?name=` — raw SKILL.md text for the editor.
pub fn get_skill_content(name: &str) -> Result<Value, String> {
    let path = find_skill_md(name).ok_or_else(|| format!("Skill '{name}' not found."))?;
    let content = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    Ok(json!({"name": name, "content": content, "path": path.display().to_string()}))
}

/// `PUT /api/skills/content` — full rewrite of an existing SKILL.md.
pub fn put_skill_content(name: &str, content: &str) -> Result<Value, String> {
    let path = find_skill_md(name).ok_or_else(|| format!("Skill '{name}' not found."))?;
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "name": name}))
}

/// `POST /api/skills` — create a skill from the dashboard editor (hermes
/// `create_skill`: name + full SKILL.md content, optional category subdir).
pub fn create_skill(name: &str, content: &str, category: Option<&str>) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Skill name is required.".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err("Skill name may only contain lowercase letters, digits, '-' and '_'.".to_string());
    }
    let home = crate::config::ulnclaw_home();
    let root = match category.map(str::trim).filter(|c| !c.is_empty()) {
        Some(cat) => home.join("skills").join(cat),
        None => home.join("skills"),
    };
    let dir = root.join(name);
    if dir.exists() {
        return Err(format!("Skill '{name}' already exists."));
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let body = if content.trim_start().starts_with("---") {
        content.to_string()
    } else {
        format!("---\nname: {name}\ndescription: TODO\n---\n\n{content}\n")
    };
    std::fs::write(dir.join("SKILL.md"), body).map_err(|e| e.to_string())?;
    Ok(json!({ "success": true, "name": name, "path": dir.display().to_string() }))
}

/// `PUT /api/skills/lock` — lock/unlock against agent edits
/// (skills/.usage.json record, hermes `skill_usage.set_locked` parity).
pub fn set_skill_lock(name: &str, locked: bool) -> Result<Value, String> {
    let path = find_skill_md(name).ok_or_else(|| format!("Skill '{name}' not found."))?;
    let key = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let home = crate::config::ulnclaw_home();
    let mut data = crate::skill_usage::load_usage(&home);
    let record = data
        .entry(key.clone())
        .or_insert_with(|| json!({}));
    if let Some(map) = record.as_object_mut() {
        map.insert("locked".to_string(), json!(locked));
    }
    crate::skill_usage::save_usage(&home, &data);
    Ok(json!({"ok": true, "name": name, "locked": locked}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_name_validation() {
        assert!(validate_rename_name("ok.txt").is_ok());
        assert!(validate_rename_name("a/b").is_err());
        assert!(validate_rename_name("..").is_err());
        assert!(validate_rename_name("  ").is_err());
    }

    #[test]
    fn rename_roundtrip_in_temp() {
        let dir = std::env::temp_dir().join(format!("ulnclaw-ren-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.txt");
        std::fs::write(&src, "x").unwrap();
        let out = fs_rename(src.to_str().unwrap(), "b.txt").unwrap();
        assert_eq!(out["ok"], true);
        assert!(dir.join("b.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_refuses_existing_destination() {
        let dir = std::env::temp_dir().join(format!("ulnclaw-ren2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        std::fs::write(dir.join("b.txt"), "y").unwrap();
        assert!(fs_rename(dir.join("a.txt").to_str().unwrap(), "b.txt").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_reports_kind_and_size() {
        let dir = std::env::temp_dir().join(format!("ulnclaw-stat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("f.txt");
        std::fs::write(&f, "hello").unwrap();
        let v = fs_stat(f.to_str().unwrap()).unwrap();
        assert_eq!(v["kind"], "file");
        assert_eq!(v["size"], 5);
        let d = fs_stat(dir.to_str().unwrap()).unwrap();
        assert_eq!(d["kind"], "dir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_skill_is_404_shaped() {
        assert!(get_skill_content("no-such-skill-zz").is_err());
        assert!(put_skill_content("no-such-skill-zz", "x").is_err());
        assert!(set_skill_lock("no-such-skill-zz", true).is_err());
    }
}
