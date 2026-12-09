//! Git review routes (hermes `web_routers/git.py` + `web_git.py` review-pane
//! parity): the remote half of desktop's review pane — changed files by scope,
//! per-file diffs, stage/unstage/revert, commit with draft context, and the
//! gh-based ship flow. The desktop runs these as Electron-local git; over a
//! remote gateway that is the wrong filesystem, so they are mirrored here with
//! the same auth gate + path hardening as `/api/fs`.
//!
//! Logic mirrors `hermes_cli.web_git`'s review half: `review_list` (three
//! scopes), literal-pathspec single-file diffs, commit-identity carry
//! (`git var GIT_*_IDENT`), bounded commit context, and `gh` ship info.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const COMMIT_CONTEXT_DIFF_MAX_CHARS: usize = 120_000;
const COMMIT_CONTEXT_UNTRACKED_MAX: usize = 200;
const GH_TIMEOUT: Duration = Duration::from_secs(20);

/// Run git in `cwd`, capturing stdout+stderr and exit code.
fn run_git(args: &[&str], cwd: &Path) -> Result<(i32, String, String), String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("git is not installed or not on PATH: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    Ok((code, stdout, stderr))
}

fn is_dir(cwd: &Path) -> bool {
    cwd.is_dir()
}

/// `git status --porcelain=v2 -z [--branch]` entries: `(tag, xy, path)` rows.
fn walk_entries(raw: &str) -> Vec<(char, String, String)> {
    let mut out = Vec::new();
    for rec in raw.split('\0') {
        if rec.is_empty() {
            continue;
        }
        if let Some(rest) = rec.strip_prefix("? ") {
            out.push(('?', String::new(), rest.to_string()));
            continue;
        }
        if rec.starts_with('!') {
            continue;
        }
        // "1 XY sub mH mM mW hH hM path" or "2 XY ..." (rename: path\0orig)
        let parts: Vec<&str> = rec.splitn(9, ' ').collect();
        let xy = parts.get(1).unwrap_or(&"").to_string();
        let mut path = parts.get(8).unwrap_or(&"").to_string();
        if rec.starts_with("2 ") {
            // rename/copy record: <path>\0<origPath> was already split — the
            // previous record holds the original path; keep the new path only.
            if let Some(stripped) = path.strip_suffix('\0') {
                path = stripped.to_string();
            }
        }
        if xy.chars().count() >= 2 {
            out.push(('1', xy, path));
        }
    }
    out
}

fn entry_staged(tag: char, xy: &str) -> bool {
    // hermes: tag in ("1","2") and xy[0] not in (".", "?")
    if tag != '1' && tag != '2' {
        return false;
    }
    let mut chars = xy.chars();
    match chars.next() {
        Some(c) => c != '.' && c != '?',
        None => false,
    }
}

fn status_letter(tag: char, xy: &str) -> String {
    if tag == '?' {
        return "?".to_string();
    }
    let mut chars = xy.chars();
    let x = chars.next().unwrap_or(' ');
    let y = chars.next().unwrap_or(' ');
    let merged = if x != ' ' { x } else { y };
    if merged == 'M' {
        "M".to_string()
    } else if merged == 'A' || merged == 'C' {
        "A".to_string()
    } else if merged == 'D' {
        "D".to_string()
    } else if merged == 'R' {
        "R".to_string()
    } else if merged == 'U' {
        "U".to_string()
    } else {
        "M".to_string()
    }
}

/// `git diff --numstat <args>`: path -> (added, removed); binary files
/// (`-`) count as 0. Tab-separated (hermes parses `line.split("\t")`).
fn numstat(cwd: &Path, args: &[&str]) -> Result<std::collections::HashMap<String, (i64, i64)>, String> {
    let mut argv: Vec<&str> = vec!["diff", "--numstat"];
    argv.extend_from_slice(args);
    let (code, out, _) = run_git(&argv, cwd)?;
    if code != 0 {
        return Ok(Default::default());
    }
    let mut map = std::collections::HashMap::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 {
            let added = if parts[0] == "-" { 0 } else { parts[0].parse::<i64>().unwrap_or(0) };
            let removed = if parts[1] == "-" { 0 } else { parts[1].parse::<i64>().unwrap_or(0) };
            map.insert(resolve_rename_path(parts[2]), (added, removed));
        }
    }
    Ok(map)
}

/// `resolve_rename_path`: unquote a `core.quotePath`-escaped path and strip a
/// rename arrow (`"a" => "b"` keeps the post-rename name).
fn resolve_rename_path(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(idx) = s.rfind(" => ") {
        s = s[idx + 4..].trim();
    }
    let s = s.trim_matches('"');
    // C-quoted octal escapes (\302\256-style) — decode UTF-8 bytes.
    if s.contains('\\') {
        let mut bytes: Vec<u8> = Vec::new();
        let mut chars = s.bytes();
        while let Some(b) = chars.next() {
            if b == b'\\' {
                let mut oct = String::new();
                for _ in 0..3 {
                    if let Some(nb) = chars.next() {
                        if (b'0'..=b'7').contains(&nb) {
                            oct.push(nb as char);
                            continue;
                        }
                    }
                    break;
                }
                if let Ok(v) = u8::from_str_radix(&oct, 8) {
                    bytes.push(v);
                }
            } else {
                bytes.push(b);
            }
        }
        if let Ok(text) = String::from_utf8(bytes) {
            return text;
        }
    }
    s.to_string()
}

/// Line count of an untracked file (bounded).
fn untracked_insertions(cwd: &Path, rel: &str) -> i64 {
    let path = cwd.join(rel);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let cap = 256 * 1024;
            let slice = if bytes.len() > cap { &bytes[..cap] } else { &bytes[..] };
            slice.iter().filter(|b| **b == b'\n').count() as i64 + 1
        }
        Err(_) => 0,
    }
}

/// `merge-base` against the origin default branch, else None.
fn branch_base(cwd: &Path) -> Option<String> {
    for candidate in ["origin/main", "origin/master"] {
        let (code, out, _) = run_git(&["rev-parse", "--verify", candidate], cwd).ok()?;
        if code == 0 {
            let base = out.trim();
            if !base.is_empty() {
                let (code, out, _) = run_git(&["merge-base", base, "HEAD"], cwd).ok()?;
                if code == 0 && !out.trim().is_empty() {
                    return Some(out.trim().to_string());
                }
            }
        }
    }
    None
}

fn status_z(cwd: &Path) -> Result<(i32, String), String> {
    run_git(&["status", "--porcelain=v2", "-z"], cwd).map(|(c, o, _)| (c, o))
}

fn review_result(cwd: &Path, mut files: Vec<Value>, base: Option<String>) -> Value {
    files.sort_by(|a, b| {
        let pa = a.get("path").and_then(|p| p.as_str()).unwrap_or("");
        let pb = b.get("path").and_then(|p| p.as_str()).unwrap_or("");
        pa.cmp(pb)
    });
    for file in files.iter_mut() {
        let status = file.get("status").and_then(|s| s.as_str()).unwrap_or("");
        let added = file.get("added").and_then(|a| a.as_i64()).unwrap_or(0);
        let removed = file.get("removed").and_then(|r| r.as_i64()).unwrap_or(0);
        if status == "?" && added == 0 && removed == 0 {
            let path = file.get("path").and_then(|p| p.as_str()).unwrap_or("");
            file["added"] = json!(untracked_insertions(cwd, path));
        }
    }
    json!({"files": files, "base": base})
}

/// `review_list`: changed files for a scope (`branch` | `lastTurn` | working).
pub fn review_list(cwd: &Path, scope: &str, base_ref: Option<&str>) -> Value {
    if !is_dir(cwd) {
        return json!({"files": [], "base": null});
    }
    if scope == "branch" || scope == "lastTurn" {
        let base = if scope == "branch" { branch_base(cwd) } else { base_ref.map(|s| s.to_string()) };
        let Some(base) = base else {
            return json!({"files": [], "base": null});
        };
        let rng = if scope == "branch" { format!("{base}...HEAD") } else { base.clone() };
        let Ok(counts) = numstat(cwd, &[&rng]) else {
            return json!({"files": [], "base": null});
        };
        let mut files: Vec<Value> = counts
            .into_iter()
            .map(|(path, (added, removed))| {
                json!({"path": path, "added": added, "removed": removed, "status": "M", "staged": false})
            })
            .collect();
        if scope == "lastTurn" {
            let seen: std::collections::HashSet<String> = files
                .iter()
                .filter_map(|f| f.get("path").and_then(|p| p.as_str()).map(|s| s.to_string()))
                .collect();
            if let Ok((code, raw)) = status_z(cwd) {
                if code == 0 {
                    for (tag, _xy, path) in walk_entries(&raw) {
                        if tag == '?' && !seen.contains(&path) {
                            files.push(json!({"path": path, "added": 0, "removed": 0, "status": "?", "staged": false}));
                        }
                    }
                }
            }
        }
        return review_result(cwd, files, Some(base));
    }
    let Ok((code, raw)) = status_z(cwd) else {
        return json!({"files": [], "base": null});
    };
    if code != 0 {
        return json!({"files": [], "base": null});
    }
    let staged = numstat(cwd, &["--cached"]).unwrap_or_default();
    let unstaged = numstat(cwd, &[]).unwrap_or_default();
    let mut files = Vec::new();
    for (tag, xy, path) in walk_entries(&raw) {
        let (sa, sr) = staged.get(&path).copied().unwrap_or((0, 0));
        let (ua, ur) = unstaged.get(&path).copied().unwrap_or((0, 0));
        files.push(json!({
            "path": path,
            "added": sa + ua,
            "removed": sr + ur,
            "status": status_letter(tag, &xy),
            "staged": entry_staged(tag, &xy),
        }));
    }
    review_result(cwd, files, None)
}

// ---------------------------------------------------------------------------
// Diffs
// ---------------------------------------------------------------------------

fn all_add_diff(cwd: &Path, file_path: &str) -> String {
    if !cwd.join(file_path).is_file() {
        return String::new();
    }
    run_git(&["diff", "--no-index", "--", "/dev/null", file_path], cwd)
        .map(|(_, o, _)| o)
        .unwrap_or_default()
}

/// Literal Git pathspec single-file diff; refuses directory expansion.
fn single_file_diff(cwd: &Path, args: &[&str], file_path: &str) -> Result<String, String> {
    let literal = format!(":(literal){file_path}");
    let mut name_argv: Vec<&str> = vec!["diff"];
    name_argv.extend_from_slice(args);
    name_argv.extend_from_slice(&["--no-renames", "--name-only", "-z", "--", &literal]);
    let (code, names, _) = run_git(&name_argv, cwd)?;
    if code != 0 || names.is_empty() {
        return Ok(String::new());
    }
    let root = run_git(&["rev-parse", "--show-toplevel"], cwd)
        .map(|(c, o, _)| if c == 0 { o.trim().to_string() } else { String::new() })
        .unwrap_or_default();
    let target = cwd.join(file_path);
    let canonical = std::fs::canonicalize(&target).unwrap_or(target);
    for name in names.split('\0').filter(|n| !n.is_empty()) {
        let joined = Path::new(&root).join(name);
        let resolved = std::fs::canonicalize(&joined).unwrap_or(joined);
        if resolved != canonical {
            return Err("Expected a single file, not a directory".to_string());
        }
    }
    let mut argv: Vec<&str> = vec!["diff"];
    argv.extend_from_slice(args);
    argv.extend_from_slice(&["--no-renames", "--", &literal]);
    run_git(&argv, cwd).map(|(_, o, _)| o)
}

/// `review_diff`: one file's diff for a scope/staged combination.
pub fn review_diff(cwd: &Path, file_path: &str, scope: &str, base_ref: Option<&str>, staged: bool) -> Result<String, String> {
    if !is_dir(cwd) {
        return Ok(String::new());
    }
    if scope == "branch" {
        return match branch_base(cwd) {
            Some(base) => {
                let rng = format!("{base}...HEAD");
                single_file_diff(cwd, &[&rng], file_path)
            }
            None => Ok(String::new()),
        };
    }
    if scope == "lastTurn" {
        return match base_ref {
            Some(base) if !base.is_empty() => single_file_diff(cwd, &[base], file_path),
            _ => Ok(String::new()),
        };
    }
    if staged {
        return single_file_diff(cwd, &["--cached"], file_path);
    }
    let worktree = single_file_diff(cwd, &[], file_path)?;
    if !worktree.trim().is_empty() {
        return Ok(worktree);
    }
    Ok(all_add_diff(cwd, file_path))
}

/// `file_diff_vs_head`: working-tree-vs-HEAD for one file; never all-adds a
/// clean tracked file.
pub fn file_diff_vs_head(cwd: &Path, file_path: &str) -> Result<String, String> {
    if !is_dir(cwd) {
        return Ok(String::new());
    }
    let head = single_file_diff(cwd, &["HEAD"], file_path)?;
    if !head.trim().is_empty() {
        return Ok(head);
    }
    let literal = format!(":(literal){file_path}");
    let (code, status, _) = run_git(&["status", "--porcelain", "--", &literal], cwd)?;
    if code == 0 && status.trim_start().starts_with("??") {
        return Ok(all_add_diff(cwd, file_path));
    }
    Ok(String::new())
}

// ---------------------------------------------------------------------------
// Working-tree mutations
// ---------------------------------------------------------------------------

fn git_ok(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let (code, _, stderr) = run_git(args, cwd)?;
    if code != 0 {
        return Err(stderr.trim().to_string());
    }
    Ok(())
}

pub fn review_stage(cwd: &Path, file_path: Option<&str>) -> Result<Value, String> {
    match file_path {
        Some(p) => git_ok(cwd, &["add", "--", p])?,
        None => git_ok(cwd, &["add", "-A"])?,
    }
    Ok(json!({"ok": true}))
}

pub fn review_unstage(cwd: &Path, file_path: Option<&str>) -> Result<Value, String> {
    match file_path {
        Some(p) => git_ok(cwd, &["reset", "-q", "HEAD", "--", p])?,
        None => git_ok(cwd, &["reset", "-q", "HEAD"])?,
    }
    Ok(json!({"ok": true}))
}

/// Discard changes back to the committed state (restore tracked, remove untracked).
pub fn review_revert(cwd: &Path, file_path: Option<&str>) -> Result<Value, String> {
    let target = file_path.unwrap_or(".");
    git_ok(cwd, &["checkout", "HEAD", "--", target])?;
    git_ok(cwd, &["clean", "-fd", "--", target])?;
    Ok(json!({"ok": true}))
}

pub fn review_rev_parse(cwd: &Path, ref_name: Option<&str>) -> Result<Value, String> {
    let target = ref_name.filter(|s| !s.is_empty()).unwrap_or("HEAD");
    let (code, out, _) = run_git(&["rev-parse", target], cwd)?;
    if code != 0 || out.trim().is_empty() {
        return Ok(Value::Null);
    }
    Ok(Value::String(out.trim().to_string()))
}

// ---------------------------------------------------------------------------
// Commit / push
// ---------------------------------------------------------------------------

fn has_staged(raw: &str) -> bool {
    walk_entries(raw).iter().any(|(tag, xy, _)| entry_staged(*tag, xy))
}

/// Carry git's effective identity into the commit: resolve
/// `git var GIT_AUTHOR_IDENT` / `GIT_COMMITTER_IDENT` in cwd and pin the
/// name/email through the environment.
fn commit_env(cwd: &Path) -> Result<std::collections::HashMap<String, String>, String> {
    let mut env = std::collections::HashMap::new();
    for role in ["AUTHOR", "COMMITTER"] {
        let var = format!("GIT_{role}_IDENT");
        let (code, out, stderr) = run_git(&["var", &var], cwd)?;
        if code != 0 {
            return Err(stderr.trim().to_string());
        }
        let ident = out.trim();
        // "Name <email> ts tz"
        let open = ident.find('<').ok_or("git returned an invalid commit identity")?;
        let close = ident.rfind('>').ok_or("git returned an invalid commit identity")?;
        if close <= open {
            return Err("git returned an invalid commit identity".to_string());
        }
        let name = ident[..open].trim_end().to_string();
        let email = ident[open + 1..close].to_string();
        env.insert(format!("GIT_{role}_NAME"), name);
        env.insert(format!("GIT_{role}_EMAIL"), email);
    }
    Ok(env)
}

fn commit_with_env(cwd: &Path, message: &str, env: &std::collections::HashMap<String, String>) -> Result<(), String> {
    let out = std::process::Command::new("git")
        .args(["commit", "-m", message])
        .current_dir(cwd)
        .envs(env)
        .output()
        .map_err(|e| format!("git is not installed or not on PATH: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

/// `review_commit`: commit the working tree; stage everything first when
/// nothing is staged. `push=true` pushes after committing.
pub fn review_commit(cwd: &Path, message: &str, push: bool) -> Result<Value, String> {
    let env = commit_env(cwd)?;
    let (_, raw) = status_z(cwd)?;
    if !has_staged(&raw) {
        git_ok(cwd, &["add", "-A"])?;
    }
    commit_with_env(cwd, message, &env)?;
    if push {
        review_push(cwd)?;
    }
    Ok(json!({"ok": true}))
}

fn push_upstream(cwd: &Path) -> Result<(), String> {
    let (code, out, _) = run_git(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"], cwd)?;
    if code == 0 && !out.trim().is_empty() {
        return git_ok(cwd, &["push"]);
    }
    let (code, branch, _) = run_git(&["rev-parse", "--abbrev-ref", "HEAD"], cwd)?;
    let branch = branch.trim();
    if code == 0 && !branch.is_empty() && branch != "HEAD" {
        return git_ok(cwd, &["push", "-u", "origin", branch]);
    }
    Ok(())
}

pub fn review_push(cwd: &Path) -> Result<Value, String> {
    push_upstream(cwd)?;
    Ok(json!({"ok": true}))
}

/// `review_commit_context`: diff of what WILL commit + recent subjects.
pub fn review_commit_context(cwd: &Path) -> Value {
    if !is_dir(cwd) {
        return json!({"diff": "", "recent": ""});
    }
    let Ok((code, raw)) = status_z(cwd) else {
        return json!({"diff": "", "recent": ""});
    };
    if code != 0 {
        return json!({"diff": "", "recent": ""});
    }
    let args: Vec<&str> = if has_staged(&raw) { vec!["diff", "--cached"] } else { vec!["diff", "HEAD"] };
    let mut diff = run_git(&args, cwd).map(|(_, o, _)| o).unwrap_or_default();
    if diff.len() > COMMIT_CONTEXT_DIFF_MAX_CHARS {
        let omitted = diff.len() - COMMIT_CONTEXT_DIFF_MAX_CHARS;
        diff = format!(
            "{}\n# diff truncated: {omitted} chars omitted\n",
            &diff[..COMMIT_CONTEXT_DIFF_MAX_CHARS]
        );
    }
    let untracked: Vec<String> = walk_entries(&raw)
        .into_iter()
        .filter(|(tag, _, _)| *tag == '?')
        .map(|(_, _, path)| path)
        .collect();
    if !untracked.is_empty() {
        let visible = &untracked[..untracked.len().min(COMMIT_CONTEXT_UNTRACKED_MAX)];
        diff.push_str("\n# New (untracked) files:\n");
        for p in visible {
            diff.push_str(&format!("#   {p}\n"));
        }
        if untracked.len() > visible.len() {
            diff.push_str(&format!("#   ... {} more omitted\n", untracked.len() - visible.len()));
        }
    }
    let recent = run_git(&["log", "-n", "10", "--pretty=format:%s"], cwd)
        .map(|(c, o, _)| if c == 0 { o } else { String::new() })
        .unwrap_or_default();
    json!({"diff": diff, "recent": recent})
}

// ---------------------------------------------------------------------------
// gh ship flow
// ---------------------------------------------------------------------------

/// `review_ship_info`: gh availability/auth + this branch's PR.
pub fn review_ship_info(cwd: &Path) -> Value {
    if !is_dir(cwd) {
        return json!({"ghReady": false, "pr": null});
    }
    let gh_ok = std::process::Command::new("gh")
        .args(["auth", "status"])
        .current_dir(cwd)
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !gh_ok {
        return json!({"ghReady": false, "pr": null});
    }
    let pr_out = std::process::Command::new("gh")
        .args(["pr", "view", "--json", "url,state,number"])
        .current_dir(cwd)
        .env("GH_PROMPT_DISABLED", "1")
        .output();
    let pr = pr_out
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .filter(|v| v.get("url").and_then(|u| u.as_str()).map(|s| !s.is_empty()).unwrap_or(false))
        .map(|v| {
            json!({
                "url": v.get("url").cloned().unwrap_or(Value::Null),
                "state": v.get("state").cloned().unwrap_or(Value::Null),
                "number": v.get("number").cloned().unwrap_or(Value::Null),
            })
        });
    json!({"ghReady": true, "pr": pr})
}

/// `GET /api/git/gh-auth`: `{"available", "authenticated"}` for the gh CLI.
pub fn gh_auth_status() -> Value {
    let out = std::process::Command::new("gh")
        .args(["auth", "status"])
        .stdin(std::process::Stdio::null())
        .env("GH_PROMPT_DISABLED", "1")
        .output();
    match out {
        Err(_) => json!({"available": false, "authenticated": false}),
        Ok(o) => json!({"available": true, "authenticated": o.status.success()}),
    }
}

/// `base_branch_list`: local heads + remote-tracking refs for the
/// base-branch picker; origin/HEAD (or the local default) is flagged so the
/// UI can preselect it (hermes `web_git.base_branch_list`).
pub fn base_branch_list(cwd: &Path) -> Vec<Value> {
    let out = std::process::Command::new("git")
        .args([
            "for-each-ref",
            "--format=%(refname:short)\t%(committerdate:iso)",
            "refs/heads",
            "refs/remotes",
        ])
        .current_dir(cwd)
        .output();
    let Ok(out) = out else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let names: Vec<String> = text
        .lines()
        .filter_map(|l| l.split('\t').next().map(str::to_string))
        .filter(|n| !n.is_empty() && !n.ends_with("/HEAD"))
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    // origin/HEAD when a remote exists; else the local default branch.
    let origin_head = std::process::Command::new("git")
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let default = origin_head.or_else(|| {
        std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(cwd)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    });
    names
        .into_iter()
        .map(|name| {
            let is_remote = name.starts_with("origin/");
            json!({
                "name": name,
                "isRemote": is_remote,
                "isDefault": default.as_deref() == Some(name.as_str()),
            })
        })
        .collect()
}

/// `_pr_payload`: the PR fields the badge strip renders, matching hermes.
fn pr_payload(pr: &Value) -> Value {
    let status = match pr.get("state").and_then(Value::as_str) {
        Some("MERGED") => "merged",
        Some("CLOSED") => "closed",
        _ => "open",
    };
    json!({
        "number": pr.get("number").and_then(Value::as_i64).unwrap_or(0),
        "title": pr.get("title").and_then(Value::as_str).unwrap_or(""),
        "state": status,
        "draft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "headRef": pr.get("headRefName").and_then(Value::as_str).unwrap_or(""),
        "baseRef": pr.get("baseRefName").and_then(Value::as_str).unwrap_or(""),
        "url": pr.get("url").and_then(Value::as_str).unwrap_or(""),
        "author": pr.get("author").and_then(|a| a.get("login")).and_then(Value::as_str).unwrap_or(""),
        "updatedAt": pr.get("updatedAt").and_then(Value::as_str).unwrap_or(""),
    })
}

/// `review_pr_list`: PRs for the given branches (plus any asked for by
/// number), queried per branch through `gh api graphql`. Any failure means
/// "nothing to badge" (`ghReady: false`), never an error payload.
pub fn review_pr_list(cwd: &Path, branches: &[String], numbers: &[i64]) -> Value {
    let not_ready = json!({"ghReady": false, "prs": []});
    if !cwd.is_dir() {
        return not_ready;
    }
    const CAP: usize = 12;
    let wanted: Vec<String> = {
        let mut seen = std::collections::HashSet::new();
        branches
            .iter()
            .filter(|b| !b.is_empty())
            .filter(|b| seen.insert(b.clone()))
            .take(CAP)
            .cloned()
            .collect()
    };
    let by_number: Vec<i64> = {
        let mut seen = std::collections::HashSet::new();
        numbers
            .iter()
            .filter(|n| **n != 0)
            .filter(|n| seen.insert(**n))
            .take(CAP)
            .copied()
            .collect()
    };
    if wanted.is_empty() && by_number.is_empty() {
        return not_ready;
    }
    let repo_out = std::process::Command::new("gh")
        .args(["repo", "view", "--json", "nameWithOwner", "-q", ".nameWithOwner"])
        .current_dir(cwd)
        .output();
    let Ok(repo_out) = repo_out else { return not_ready };
    if !repo_out.status.success() {
        return not_ready;
    }
    let name_with_owner = String::from_utf8_lossy(&repo_out.stdout).trim().to_string();
    let (owner, name) = name_with_owner.split_once('/').unwrap_or(("", ""));
    if owner.is_empty() || name.is_empty() {
        return not_ready;
    }

    let mut prs: Vec<Value> = Vec::new();
    const CHUNK: usize = 6;
    let mut chunks: Vec<(Vec<String>, Vec<i64>)> = Vec::new();
    for i in (0..wanted.len()).step_by(CHUNK) {
        chunks.push((wanted[i..(i + CHUNK).min(wanted.len())].to_vec(), Vec::new()));
    }
    for i in (0..by_number.len()).step_by(CHUNK) {
        chunks.push((Vec::new(), by_number[i..(i + CHUNK).min(by_number.len())].to_vec()));
    }
    for (branch_chunk, number_chunk) in chunks {
        let mut exprs: Vec<String> = Vec::new();
        for b in &branch_chunk {
            exprs.push(format!(
                "b{}: pullRequests(headRefName: \"{}\", first: 1, states: [OPEN, MERGED, CLOSED]) {{nodes{{number title state isDraft headRefName baseRefName url author{{login}} updatedAt}}}}",
                exprs.len(),
                b.replace('"', "")
            ));
        }
        for n in &number_chunk {
            exprs.push(format!(
                "n{0}: pullRequest(number: {0}) {{number title state isDraft headRefName baseRefName url author{{login}} updatedAt}}",
                n
            ));
        }
        let query = format!("query {{ repository(owner: \"{}\", name: \"{}\") {{ {} }} }}", owner, name, exprs.join(" "));
        let out = std::process::Command::new("gh")
            .args(["api", "graphql", "-f", &format!("query={query}")])
            .current_dir(cwd)
            .output();
        let Ok(out) = out else { continue };
        if !out.status.success() {
            continue;
        }
        let Ok(data) = serde_json::from_slice::<Value>(&out.stdout) else { continue };
        let Some(repository) = data
            .get("data")
            .and_then(|d| d.get("repository"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        for field in repository.values() {
            if let Some(nodes) = field.get("nodes").and_then(Value::as_array) {
                if let Some(pr) = nodes.first() {
                    if pr.get("headRefName").and_then(Value::as_str).is_some() {
                        prs.push(pr_payload(pr));
                    }
                }
            } else if field.get("number").is_some() && field.get("headRefName").is_some() {
                prs.push(pr_payload(field));
            }
        }
    }
    json!({ "ghReady": true, "prs": prs })
}

/// `review_create_pr`: create a PR for the current branch (push first),
/// letting gh fill title/body; gh's own stderr explains a failure.
pub fn review_create_pr(cwd: &Path) -> Result<Value, String> {
    let _ = review_push(cwd);
    let out = std::process::Command::new("gh")
        .args(["pr", "create", "--fill"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("gh pr create failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let tail: String = err.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
        let detail = if tail.is_empty() {
            "is gh installed and authenticated?".to_string()
        } else {
            tail
        };
        return Err(format!("gh pr create failed: {detail}"));
    }
    let out_text = String::from_utf8_lossy(&out.stdout).to_string();
    let url = out_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    Ok(json!({ "url": url }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_entries_parses_porcelain_v2() {
        let raw = "1 M. N... 100644 100644 100644 abc def src/a.rs\0? new.txt\0! ignored.log\0";
        let rows = walk_entries(raw);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ('1', "M.".to_string(), "src/a.rs".to_string()));
        assert_eq!(rows[1], ('?', String::new(), "new.txt".to_string()));
    }

    #[test]
    fn staged_and_status_letters() {
        assert!(entry_staged('1', "M."));
        assert!(!entry_staged('1', ".M"));
        assert!(!entry_staged('?', ""));
        assert_eq!(status_letter('1', "M."), "M");
        assert_eq!(status_letter('1', "A "), "A");
        assert_eq!(status_letter('1', " D"), "D");
        assert_eq!(status_letter('?', ""), "?");
        assert_eq!(status_letter('1', "UU"), "U");
    }

    #[test]
    fn numstat_parses_z_fields() {
        let dir = std::env::temp_dir().join(format!("ulnclaw-gr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = run_git(&["init", "-q"], &dir);
        let _ = run_git(&["config", "user.email", "t@example.com"], &dir);
        let _ = run_git(&["config", "user.name", "T"], &dir);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        let _ = run_git(&["add", "a.txt"], &dir);
        let _ = run_git(&["commit", "-q", "-m", "init"], &dir);
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.join("b.txt"), "new\n").unwrap();
        let counts = numstat(&dir, &[]).unwrap();
        assert_eq!(counts.get("a.txt"), Some(&(1, 0)));
        // review_list working scope: one modified tracked + one untracked
        let listing = review_list(&dir, "working", None);
        let files = listing["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f["path"] == "b.txt" && f["status"] == "?"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_staged_then_worktree_fallback() {
        let dir = std::env::temp_dir().join(format!("ulnclaw-gr-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = run_git(&["init", "-q"], &dir);
        let _ = run_git(&["config", "user.email", "t@example.com"], &dir);
        let _ = run_git(&["config", "user.name", "T"], &dir);
        std::fs::write(dir.join("f.txt"), "base\n").unwrap();
        let _ = run_git(&["add", "f.txt"], &dir);
        let _ = run_git(&["commit", "-q", "-m", "init"], &dir);
        std::fs::write(dir.join("f.txt"), "base\nstaged\n").unwrap();
        let _ = run_git(&["add", "f.txt"], &dir);
        let staged = review_diff(&dir, "f.txt", "working", None, true).unwrap();
        assert!(staged.contains("+staged"), "staged diff missing: {staged}");
        std::fs::write(dir.join("f.txt"), "base\nstaged\nwt\n").unwrap();
        let wt = review_diff(&dir, "f.txt", "working", None, false).unwrap();
        assert!(wt.contains("+wt"), "worktree diff missing: {wt}");
        // untracked file falls back to all-add
        std::fs::write(dir.join("u.txt"), "hello\n").unwrap();
        let all_add = review_diff(&dir, "u.txt", "working", None, false).unwrap();
        assert!(all_add.contains("+hello"), "all-add diff missing: {all_add}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_carries_identity_and_context_lists_untracked() {
        let dir = std::env::temp_dir().join(format!("ulnclaw-gr-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = run_git(&["init", "-q"], &dir);
        let _ = run_git(&["config", "user.email", "t@example.com"], &dir);
        let _ = run_git(&["config", "user.name", "Test Author"], &dir);
        std::fs::write(dir.join("base.txt"), "b\n").unwrap();
        let _ = run_git(&["add", "."], &dir);
        let _ = run_git(&["commit", "-q", "-m", "init"], &dir);
        std::fs::write(dir.join("n.txt"), "n\n").unwrap();
        let ctx = review_commit_context(&dir);
        assert!(ctx["diff"].as_str().unwrap().contains("New (untracked) files:"));
        assert!(ctx["recent"].as_str().unwrap().contains("init"));
        review_commit(&dir, "second", false).unwrap();
        let (code, log, _) = run_git(&["log", "-1", "--pretty=format:%an|%s"], &dir).unwrap();
        assert_eq!(code, 0);
        assert_eq!(log.trim(), "Test Author|second");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
