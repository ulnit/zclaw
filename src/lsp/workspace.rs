//! Workspace and project-root resolution for LSP.
//!
//! Port of hermes `agent/lsp/workspace.py`: the git-worktree gate (LSP only
//! runs inside a git worktree), workspace trust, and `nearest_root`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Walk cap: bounds a pathological cwd or symlink cycle.
const MAX_WALK: usize = 64;
const WORKSPACE_CACHE_CAP: usize = 512;

pub fn normalize_path(path: &str) -> PathBuf {
    let expanded = if let Some(stripped) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(stripped)
        } else {
            PathBuf::from(path)
        }
    } else {
        PathBuf::from(path)
    };
    // abspath without resolving symlinks (servers care about the path the user typed).
    if expanded.is_absolute() {
        collapse_dots(&expanded)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => collapse_dots(&cwd.join(expanded)),
            Err(_) => expanded,
        }
    }
}

fn collapse_dots(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        use std::path::Component;
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn start_dir(start: &str) -> Option<PathBuf> {
    let p = normalize_path(start);
    if p.is_file() {
        Some(p.parent()?.to_path_buf())
    } else {
        Some(p)
    }
}

fn walk_up(start: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::successors(Some(start.to_path_buf()), |cur| {
        match cur.parent() {
            Some(parent) if parent != cur => Some(parent.to_path_buf()),
            _ => None,
        }
    })
    .take(MAX_WALK)
}

fn workspace_cache() -> &'static Mutex<HashMap<PathBuf, Option<PathBuf>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Nearest ancestor dir containing `.git` (file or dir — worktrees count).
pub fn find_git_worktree(start: &str) -> Option<PathBuf> {
    let start_path = start_dir(start)?;
    let cache = workspace_cache();
    if let Some(hit) = cache.lock().ok()?.get(&start_path) {
        return hit.clone();
    }
    let mut resolved: Option<PathBuf> = None;
    for cur in walk_up(&start_path) {
        if cur.join(".git").exists() {
            resolved = Some(cur);
            break;
        }
    }
    if let Ok(mut c) = cache.lock() {
        if c.len() >= WORKSPACE_CACHE_CAP {
            c.clear();
        }
        c.insert(start_path, resolved.clone());
    }
    resolved
}

/// True iff `path` is inside (or equal to) `root`. Symlinks are not resolved.
pub fn is_inside_workspace(path: &str, root: &str) -> bool {
    let p = normalize_path(path);
    let r = normalize_path(root);
    if p == r {
        return true;
    }
    p.starts_with(&r)
}

/// Walk up from `start` for the dir holding the first matched marker.
/// Excludes are checked before markers at each level; a dir with `__init__.py`
/// is a Python package, never a project root.
pub fn nearest_root(start: &str, markers: &[&str], excludes: &[&str], ceiling: Option<&str>) -> Option<PathBuf> {
    let start_path = start_dir(start)?;
    let ceiling_path = ceiling.map(normalize_path);
    let present = |dir: &Path, names: &[&str]| names.iter().any(|n| dir.join(n).exists());
    for cur in walk_up(&start_path) {
        if present(&cur, excludes) {
            return None;
        }
        if !present(&cur, &["__init__.py"]) && present(&cur, markers) {
            return Some(cur);
        }
        if let Some(c) = &ceiling_path {
            if &cur == c {
                return None;
            }
        }
    }
    None
}

/// `(workspace_root, gated_in)` for a file: the cwd's worktree wins when the
/// file is inside it; otherwise the file's own worktree is the fallback anchor.
pub fn resolve_workspace_for_file(file_path: &str, cwd: Option<&str>) -> (Option<PathBuf>, bool) {
    let cwd_anchor = match cwd {
        Some(c) => Some(c.to_string()),
        None => std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()),
    };
    if let Some(anchor) = cwd_anchor {
        if let Some(cwd_root) = find_git_worktree(&anchor) {
            if is_inside_workspace(file_path, &cwd_root.to_string_lossy()) {
                return (Some(cwd_root), true);
            }
        }
    }
    match find_git_worktree(file_path) {
        Some(root) => (Some(root), true),
        None => (None, false),
    }
}

/// True iff a language server may load code the project at `root` ships: `root`
/// is inside a `lsp.trusted_workspaces` entry, or belongs to one of the
/// operator workspace roots (the dirs the operator launched a session in).
pub fn is_trusted_workspace(root: &str, trusted_roots: &[String], operator_roots: &[PathBuf]) -> bool {
    if trusted_roots.iter().any(|t| is_inside_workspace(root, t)) {
        return true;
    }
    match find_git_worktree(root) {
        Some(wt) => operator_roots.contains(&wt),
        None => false,
    }
}

pub fn clear_cache() {
    let mut c = workspace_cache().lock().unwrap_or_else(|e| e.into_inner());
    {
        c.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ulnclaw-lsp-ws-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn normalize_expands_home_and_collapses_dots() {
        std::env::set_var("HOME", "/tmp/home");
        let p = normalize_path("~/a/../b");
        assert_eq!(p, PathBuf::from("/tmp/home/b"));
    }

    #[test]
    fn finds_nearest_git_dir() {
        let d = tmpdir("git");
        std::fs::create_dir_all(d.join("sub/deep")).unwrap();
        std::fs::write(d.join(".git"), "").unwrap();
        let found = find_git_worktree(d.join("sub/deep").to_str().unwrap());
        assert_eq!(found, Some(d.clone()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nearest_root_respects_excludes() {
        let d = tmpdir("markers");
        std::fs::create_dir_all(d.join("proj/pkg")).unwrap();
        std::fs::write(d.join("proj/deno.json"), "{}").unwrap();
        std::fs::write(d.join("proj/package.json"), "{}").unwrap();
        // deno.json excludes the typescript root at `proj`.
        let r = nearest_root(
            d.join("proj/pkg").to_str().unwrap(),
            &["package.json"],
            &["deno.json"],
            None,
        );
        assert_eq!(r, None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nearest_root_skips_python_packages() {
        let d = tmpdir("py");
        std::fs::create_dir_all(d.join("pkg/sub")).unwrap();
        std::fs::write(d.join("pkg/__init__.py"), "").unwrap();
        std::fs::write(d.join("pkg/pyproject.toml"), "").unwrap();
        std::fs::write(d.join("setup.py"), "").unwrap();
        let r = nearest_root(
            d.join("pkg/sub").to_str().unwrap(),
            &["pyproject.toml", "setup.py"],
            &[],
            None,
        );
        // `pkg` holds __init__.py so it's a package, not a root; the tmpdir wins.
        assert_eq!(r, Some(d.clone()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn inside_workspace_prefix_logic() {
        assert!(is_inside_workspace("/a/b/c", "/a/b"));
        assert!(is_inside_workspace("/a/b", "/a/b"));
        assert!(!is_inside_workspace("/a/bc", "/a/b"));
    }

    #[test]
    fn resolve_uses_cwd_root_when_file_inside() {
        let d = tmpdir("resolve");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join(".git"), "").unwrap();
        let (root, gated) = resolve_workspace_for_file(d.join("src/x.rs").to_str().unwrap(), Some(d.to_str().unwrap()));
        assert_eq!(root, Some(d.clone()));
        assert!(gated);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
