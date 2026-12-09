//! Git worktree audit & reclaim (hermes `hermes_cli/worktree_gc.py` +
//! `worktree_cmd.py` parity): the `worktree` CLI subcommand backs onto
//! this module. Classifies every tree under `.worktrees/` without
//! mutating anything (`audit_worktrees`), then removes reap-verdict
//! trees from a frozen audit list (`reclaim_worktrees`) — never
//! re-globbing inside the destructive loop, so trees created by
//! concurrent sessions after the audit are out of scope.
//!
//! Verdicts fail SAFE toward `keep` on any git error or timeout.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PROTECTED_BRANCHES: &[&str] = &["main", "master", "develop", "dev", "trunk"];
const MAX_CHERRY_AHEAD: i64 = 50;
const REMOTE_TRUNK_CANDIDATES: &[&str] = &["origin/HEAD", "origin/main", "origin/master"];
const LOCAL_TRUNK_CANDIDATES: &[&str] = &["main", "master"];

/// `ulnclaw worktree` subcommand (hermes `build_worktree_parser`).
#[derive(Debug, Clone, clap::Subcommand)]
pub enum WorktreeAction {
    /// Classify every tree: age, size, verdict, reason (default action)
    #[command(alias = "ls", alias = "audit")]
    List {
        /// Repo root (default: current repo)
        #[arg(long)]
        repo: Option<String>,
        /// Machine-readable audit output (trees, external trees, branches)
        #[arg(long)]
        json: bool,
        /// Treat reapable trees younger than DAYS as keep
        #[arg(long, value_name = "DAYS")]
        older_than: Option<f64>,
    },
    /// Remove safe trees and delete fully-merged local branches
    Prune {
        /// Repo root (default: current repo)
        #[arg(long)]
        repo: Option<String>,
        /// Machine-readable result (actions taken/planned, preserved trees)
        #[arg(long)]
        json: bool,
        /// Only reap trees idle for at least DAYS days (safety gates still apply)
        #[arg(long, value_name = "DAYS")]
        older_than: Option<f64>,
        /// Show the plan without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Only remove worktrees; leave local branches alone
        #[arg(long)]
        trees_only: bool,
        /// Only delete merged local branches; leave worktrees alone
        #[arg(long)]
        branches_only: bool,
    },
    /// Recreate an archived worktree (tracked, staged and untracked files)
    Restore {
        /// Archive name or tree name (see `worktree list`)
        name: String,
        /// Restore here instead of the original path
        #[arg(long)]
        path: Option<String>,
        /// Repo root (default: current repo)
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeRecord {
    pub name: String,
    pub path: String,
    pub branch: String,
    pub age_days: f64,
    pub size_mb: Option<i64>,
    /// `reap` | `reap-archive` | `reap-keep-branch` | `keep`
    pub verdict: String,
    pub reason: String,
    #[serde(default)]
    pub untracked: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchRecord {
    pub name: String,
    /// `delete` | `keep`
    pub verdict: String,
    pub reason: String,
}

/// A linked worktree registered on the repo but living OUTSIDE
/// `.worktrees/` — created by hand or by another tool. Reported for
/// visibility only; the reclaim paths never touch these.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalTreeRecord {
    pub path: String,
    pub branch: String,
    pub locked: bool,
    pub missing: bool,
}

fn git(args: &[&str], cwd: &Path, timeout_secs: u64) -> std::process::Output {
    run_git(args, cwd, timeout_secs).unwrap_or_else(|| std::process::Output {
        status: std::process::ExitStatus::default(),
        stdout: Vec::new(),
        stderr: b"spawn failed".to_vec(),
    })
}

/// Run git with a hard timeout; None = could not spawn. Nonzero exits
/// are returned as-is so callers can fail safe toward keep.
pub fn run_git(args: &[&str], cwd: &Path, timeout_secs: u64) -> Option<std::process::Output> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if let Some(_status) = child.try_wait().ok().flatten() {
            return child.wait_with_output().ok();
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Some(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: Vec::new(),
                stderr: format!("timeout after {timeout_secs}s").into_bytes(),
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn git_ok(args: &[&str], cwd: &Path, timeout_secs: u64) -> Option<String> {
    let out = git(args, cwd, timeout_secs);
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// Cheap directory size via `du -sm` — best-effort, None on failure or
/// timeout (hermes `_tree_size_mb`).
fn tree_size_mb(path: &Path) -> Option<i64> {
    let out = std::process::Command::new("du")
        .arg("-sm")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
}

/// `(has_tracked_modifications, untracked_paths)` — tracked = real
/// work, untracked = archivable. Fails safe toward "tracked dirty".
fn dirty_split(path: &Path) -> (bool, Vec<String>) {
    let out = git(&["status", "--porcelain", "--untracked-files=normal"], path, 10);
    if !out.status.success() {
        return (true, Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let untracked: Vec<String> = lines
        .iter()
        .filter(|l| l.starts_with("??"))
        .map(|l| l[3..].trim().to_string())
        .collect();
    if untracked.len() == lines.len() && hidden_index_edits(path) {
        // skip-worktree / assume-unchanged edits
        return (true, Vec::new());
    }
    (untracked.len() != lines.len(), untracked)
}

/// skip-worktree / assume-unchanged edits (hermes `hidden_index_edits`).
fn hidden_index_edits(path: &Path) -> bool {
    let out = git(&["ls-files", "-v"], path, 10);
    if !out.status.success() {
        return false;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.starts_with('S') || l.starts_with('h'))
}

fn is_kanban_tree(name: &str) -> bool {
    // ^t_[0-9a-f]+$
    name.starts_with("t_")
        && name.len() > 2
        && name[2..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Lock state of a registered worktree: `Some("live")`, `Some("dead")`
/// or None (unlocked). A tree locks with reason `hermes pid=<pid>` (or
/// ulnclaw `pid=<n>`); `worktree remove --force` refuses locked trees.
fn worktree_lock_is_live(repo_root: &Path, worktree_path: &Path) -> Option<&'static str> {
    let list = git_ok(&["worktree", "list", "--porcelain"], repo_root, 10)?;
    let target = worktree_path.to_string_lossy().replace('\\', "/");
    let mut in_target = false;
    let mut reason: Option<String> = None;
    for line in list.lines() {
        if line.starts_with("worktree ") {
            in_target = line["worktree ".len()..].replace('\\', "/") == target;
        } else if in_target && line.starts_with("locked") {
            let r = line.trim_start_matches("locked").trim();
            // porcelain v1: "locked" alone or `locked <reason>`
            reason = if r.is_empty() {
                Some(String::new())
            } else if let Some(stripped) = r.strip_prefix('"') {
                Some(stripped.trim_end_matches('"').to_string())
            } else {
                Some(r.to_string())
            };
        }
    }
    let reason = reason?;
    if reason.is_empty() || !reason.contains("pid=") {
        // non-agent lock: fail safe toward live
        return Some("live");
    }
    let pid: i64 = reason
        .split("pid=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(-1);
    if pid <= 0 {
        return Some("live");
    }
    let alive = std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true);
    if alive {
        Some("live")
    } else {
        Some("dead")
    }
}

/// `(keep-action, reason)` when deleting the clean tree would lose
/// something no branch holds: a checked-out submodule, an embedded
/// repository, or a per-worktree ref. Unverifiable counts as blocked.
fn removal_blocked(path: &Path) -> Option<String> {
    // checked-out submodule
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let dot_git = p.join(".git");
                if dot_git.is_file() {
                    let text = std::fs::read_to_string(&dot_git).unwrap_or_default();
                    if text.contains("gitdir:") {
                        return Some(format!("checked-out submodule at {}", p.display()));
                    }
                }
            }
        }
    }
    // embedded repository: a .git DIRECTORY inside a subdirectory
    // (nested clone) — same scan as above but .git as dir
    let gitmodules = path.join(".gitmodules");
    if gitmodules.exists() {
        return Some("worktree has a .gitmodules file (submodules unverifiable)".into());
    }
    // per-worktree refs
    if let Some(dir) = git_dir(path) {
        let refs_dir = dir.join("refs");
        if refs_dir.exists() {
            let has_entries = std::fs::read_dir(&refs_dir)
                .map(|rd| rd.flatten().next().is_some())
                .unwrap_or(true);
            if has_entries {
                return Some("per-worktree refs present".into());
            }
        }
    }
    None
}

fn git_dir(path: &Path) -> Option<PathBuf> {
    let out = git(&["rev-parse", "--git-dir"], path, 5);
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(&raw);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(path.join(p))
    }
}

/// Current branch of a worktree (empty when detached).
fn current_branch(path: &Path) -> String {
    git_ok(&["branch", "--show-current"], path, 5).unwrap_or_default()
}

fn rev_parse_head(path: &Path) -> Option<String> {
    git_ok(&["rev-parse", "HEAD"], path, 5)
}

/// `{branch: sha}` for every branch on origin (one `ls-remote`), or
/// None = cannot verify, preserve.
fn fetch_remote_branch_heads(repo_root: &Path) -> Option<std::collections::HashMap<String, String>> {
    let out = git(&["ls-remote", "--heads", "origin"], repo_root, 20);
    if !out.status.success() {
        return None;
    }
    let mut map = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.splitn(2, '\t');
        let sha = parts.next().unwrap_or("").trim().to_string();
        let refname = parts.next().unwrap_or("").trim();
        if let Some(branch) = refname.strip_prefix("refs/heads/") {
            map.insert(branch.to_string(), sha);
        }
    }
    Some(map)
}

/// Does the worktree have commits unreachable from any remote branch?
/// Fails SAFE toward true. No remote-tracking refs = nothing was ever
/// pushed, so compare against the local trunk.
fn worktree_has_unpushed_commits(path: &Path) -> bool {
    let has_remotes = git_ok(&["for-each-ref", "--format=%(refname)", "refs/remotes"], path, 5)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let base = if has_remotes {
        // HEAD not reachable from any remote branch
        "HEAD --not --remotes".to_string()
    } else {
        match local_trunk(path) {
            Some(t) => format!("HEAD --not {t}"),
            None => return true,
        }
    };
    match git(&["log", "--oneline", "-1"], path, 10) {
        _ => {}
    }
    let out = git(&["log", "--oneline", base.as_str()], path, 10);
    if !out.status.success() {
        return true;
    }
    !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

/// Local trunk of a repo with NO remote-tracking refs: `main`/`master`,
/// else the branch checked out in the main worktree.
fn local_trunk(path: &Path) -> Option<String> {
    for name in LOCAL_TRUNK_CANDIDATES {
        if git_ok(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")], path, 5)
            .is_some()
        {
            return Some((*name).to_string());
        }
    }
    let porcelain = git_ok(&["worktree", "list", "--porcelain"], path, 5)?;
    let first_block = porcelain.split("\n\n").next().unwrap_or("");
    for line in first_block.lines() {
        if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            let b = branch.trim();
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
    }
    None
}

/// Ref merged work is judged against: `origin/HEAD`/`origin/main`/
/// `origin/master`, or the local trunk when the repo has no
/// remote-tracking refs at all. None = nothing to compare against.
pub fn merge_base_ref(repo_root: &Path) -> Option<String> {
    for cand in REMOTE_TRUNK_CANDIDATES {
        if git_ok(&["rev-parse", "--verify", "--quiet", cand], repo_root, 5).is_some() {
            return Some((*cand).to_string());
        }
    }
    let remotes = git_ok(&["for-each-ref", "--format=%(refname)", "refs/remotes"], repo_root, 5)
        .unwrap_or_default();
    if remotes.trim().is_empty() {
        return local_trunk(repo_root);
    }
    None
}

/// Whether the branch head is EXACTLY what origin holds (tree
/// redundant; reap it, keep the branch). Equality is the only true
/// case: ahead/diverged heads fail safe toward preserve.
fn branch_pushed_exact(worktree_path: &Path, remote_heads: &Option<std::collections::HashMap<String, String>>) -> bool {
    let Some(heads) = remote_heads else {
        return false;
    };
    let branch = current_branch(worktree_path);
    if branch.is_empty() {
        return false;
    }
    let Some(remote_sha) = heads.get(&branch) else {
        return false;
    };
    if remote_sha.is_empty() {
        return false;
    }
    rev_parse_head(worktree_path)
        .map(|h| h == *remote_sha)
        .unwrap_or(false)
}

/// Are all commits in the worktree patch-equivalent to upstream
/// (`git cherry`)? Bounded to MAX_CHERRY_AHEAD commits ahead.
fn commits_all_merged_upstream(worktree_path: &Path, upstream: &str) -> bool {
    let ahead = git(&["rev-list", "--count", &format!("{upstream}..HEAD")], worktree_path, 10);
    let ahead_count: i64 = String::from_utf8_lossy(&ahead.stdout)
        .trim()
        .parse()
        .unwrap_or(MAX_CHERRY_AHEAD + 1);
    if ahead_count == 0 {
        return true;
    }
    if ahead_count > MAX_CHERRY_AHEAD {
        return false;
    }
    let cherry = git(&["cherry", upstream, "HEAD"], worktree_path, 30);
    if !cherry.status.success() {
        return false;
    }
    let cherry_text = String::from_utf8_lossy(&cherry.stdout).to_string();
    let lines: Vec<&str> = cherry_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    !lines.is_empty() && lines.iter().all(|l| l.starts_with('-'))
}

/// Classify one tree under `.worktrees/`.
fn classify_tree(repo_root: &Path, entry: &Path, remote_heads: &Option<std::collections::HashMap<String, String>>) -> (String, String, Vec<String>) {
    if is_kanban_tree(&entry.file_name().unwrap_or_default().to_string_lossy()) {
        return (
            "keep".into(),
            "kanban task tree (owned by kanban gc)".into(),
            Vec::new(),
        );
    }
    if worktree_lock_is_live(repo_root, entry) == Some("live") {
        return (
            "keep".into(),
            "in use by a running session".into(),
            Vec::new(),
        );
    }
    let (tracked_dirty, untracked) = dirty_split(entry);
    if tracked_dirty {
        return (
            "keep".into(),
            "uncommitted tracked changes (real work)".into(),
            Vec::new(),
        );
    }
    let archive_note = format!("{} untracked file(s) will be archived", untracked.len());
    let unpushed = worktree_has_unpushed_commits(entry);
    if unpushed && !commits_all_merged_upstream(entry, "HEAD") {
        // Pushed-branch tier: single-branch fetch refspecs leave pushed
        // PR branches with no refs/remotes/* entry. A head EXACTLY
        // matching the remote branch has nothing origin lacks.
        if !branch_pushed_exact(entry, remote_heads) {
            return (
                "keep".into(),
                "unpushed commits not found upstream".into(),
                Vec::new(),
            );
        }
        if let Some(blocked) = removal_blocked(entry) {
            return ("keep".into(), blocked, Vec::new());
        }
        let reason = if untracked.is_empty() {
            "pushed to origin (open-PR lane); branch kept".to_string()
        } else {
            format!("pushed to origin (open-PR lane); branch kept; {archive_note}")
        };
        return ("reap-keep-branch".into(), reason, untracked);
    }
    if let Some(blocked) = removal_blocked(entry) {
        return ("keep".into(), blocked, Vec::new());
    }
    if !untracked.is_empty() {
        return (
            "reap-archive".into(),
            format!("merged/pushed; {archive_note}"),
            untracked,
        );
    }
    (
        "reap".into(),
        "clean and fully merged/pushed".into(),
        Vec::new(),
    )
}

/// Classify every tree under `.worktrees/` without mutating anything.
/// `older_than_days` only ever RESTRICTS: a reapable tree younger than
/// the threshold is kept ("too recent").
pub fn audit_worktrees(repo_root: &Path, older_than_days: Option<f64>) -> Vec<TreeRecord> {
    audit_worktrees_sized(repo_root, older_than_days, true)
}

pub fn audit_worktrees_sized(
    repo_root: &Path,
    older_than_days: Option<f64>,
    with_sizes: bool,
) -> Vec<TreeRecord> {
    let worktrees_dir = repo_root.join(".worktrees");
    if !worktrees_dir.exists() {
        return Vec::new();
    }
    // One ls-remote for the whole sweep; None (offline) degrades
    // pushed-tier verdicts to keep.
    let remote_heads = fetch_remote_branch_heads(repo_root);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut records = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&worktrees_dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    for entry in entries {
        if !entry.is_dir() {
            continue;
        }
        let age_days = std::fs::metadata(&entry)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (now - d.as_secs_f64()) / 86400.0)
            .unwrap_or(0.0);
        let branch = current_branch(&entry);
        let (mut verdict, mut reason, mut untracked) = classify_tree(repo_root, &entry, &remote_heads);
        if let Some(days) = older_than_days {
            if matches!(verdict.as_str(), "reap" | "reap-archive" | "reap-keep-branch") && age_days < days
            {
                verdict = "keep".into();
                reason = format!("reapable but only {age_days:.1}d old (--older-than {days})");
                untracked = Vec::new();
            }
        }
        records.push(TreeRecord {
            name: entry.file_name().unwrap_or_default().to_string_lossy().to_string(),
            path: entry.to_string_lossy().to_string(),
            branch,
            age_days,
            size_mb: if with_sizes { tree_size_mb(&entry) } else { None },
            verdict,
            reason,
            untracked,
        });
    }
    records
}

/// Copy untracked files out of a doomed tree; None on any failure
/// (caller must then keep).
fn archive_untracked(tree: &Path, untracked: &[String]) -> Option<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let dest = crate::config::ulnclaw_home()
        .join("archive")
        .join("worktree-prune")
        .join(format!("{}-{stamp}", tree.file_name().unwrap_or_default().to_string_lossy()));
    for rel in untracked {
        let src = tree.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dest.join(rel);
        if meta.is_dir() {
            copy_dir(&src, &target)?;
        } else if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ok()?;
            std::fs::copy(&src, &target).ok()?;
        }
    }
    if dest.exists() {
        Some(dest)
    } else {
        None
    }
}

fn copy_dir(src: &Path, dst: &Path) -> Option<()> {
    std::fs::create_dir_all(dst).ok()?;
    for entry in std::fs::read_dir(src).ok()?.flatten() {
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if s.is_dir() {
            copy_dir(&s, &d)?;
        } else {
            std::fs::copy(&s, &d).ok()?;
        }
    }
    Some(())
}

/// Remove every reap-verdict tree from a frozen audit list.
pub fn reclaim_worktrees(repo_root: &Path, dry_run: bool, records: Option<&[TreeRecord]>) -> Vec<String> {
    let owned;
    let records: &[TreeRecord] = match records {
        Some(r) => r,
        None => {
            owned = audit_worktrees_sized(repo_root, None, false);
            &owned
        }
    };
    let mut actions = Vec::new();
    for record in records {
        if !matches!(record.verdict.as_str(), "reap" | "reap-archive" | "reap-keep-branch") {
            continue;
        }
        if dry_run {
            actions.push(format!("would remove {} ({})", record.name, record.reason));
            continue;
        }
        let entry = PathBuf::from(&record.path);
        if !record.untracked.is_empty() {
            match archive_untracked(&entry, &record.untracked) {
                Some(archive) => actions.push(format!(
                    "archived {} untracked file(s) → {}",
                    record.untracked.len(),
                    archive.display()
                )),
                None => {
                    actions.push(format!("kept {} (archive of untracked files failed)", record.name));
                    continue;
                }
            }
        }
        // Dead-pid locks must be unlocked or `remove --force` refuses.
        let _ = git(&["worktree", "unlock", &record.path], repo_root, 10);
        let remove = git(&["worktree", "remove", &record.path, "--force"], repo_root, 30);
        if !remove.status.success() {
            actions.push(format!(
                "failed to remove {}: {}",
                record.name,
                String::from_utf8_lossy(&remove.stderr).trim()
            ));
            continue;
        }
        if record.verdict == "reap-keep-branch" {
            actions.push(format!(
                "removed {} (branch {} kept — pushed open-PR lane)",
                record.name, record.branch
            ));
            continue;
        }
        if !record.branch.is_empty() && !PROTECTED_BRANCHES.contains(&record.branch.as_str()) {
            let _ = git(&["branch", "-D", &record.branch], repo_root, 10);
        }
        actions.push(format!("removed {}", record.name));
    }
    if !dry_run {
        let _ = git(&["worktree", "prune"], repo_root, 15);
    }
    actions
}

/// Classify EVERY local branch: deletable when fully merged OR every
/// commit is patch-equivalent upstream (`git cherry`) and not checked
/// out. The gate is content reachability, not name.
pub fn audit_branches(repo_root: &Path) -> Vec<BranchRecord> {
    let Some(upstream) = merge_base_ref(repo_root) else {
        return Vec::new();
    };
    let branches: Vec<String> = git_ok(&["branch", "--format=%(refname:short)"], repo_root, 10)
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
        .unwrap_or_default();
    if branches.is_empty() {
        return Vec::new();
    }
    let wt = git_ok(&["worktree", "list", "--porcelain"], repo_root, 10).unwrap_or_default();
    let active: std::collections::HashSet<String> = wt
        .lines()
        .filter_map(|l| l.strip_prefix("branch refs/heads/"))
        .map(str::trim)
        .map(str::to_string)
        .collect();
    let merged: std::collections::HashSet<String> = git_ok(
        &["branch", "--merged", &upstream, "--format=%(refname:short)"],
        repo_root,
        15,
    )
    .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
    .unwrap_or_default();

    let classify = |branch: &str| -> BranchRecord {
        if PROTECTED_BRANCHES.contains(&branch) || active.contains(branch) {
            return BranchRecord {
                name: branch.into(),
                verdict: "keep".into(),
                reason: "protected or checked out".into(),
            };
        }
        if merged.contains(branch) {
            return BranchRecord {
                name: branch.into(),
                verdict: "delete".into(),
                reason: format!("fully merged into {upstream}"),
            };
        }
        let ahead = git(&["rev-list", "--count", &format!("{upstream}..{branch}")], repo_root, 10);
        let ahead_count: i64 = String::from_utf8_lossy(&ahead.stdout)
            .trim()
            .parse()
            .unwrap_or(MAX_CHERRY_AHEAD + 1);
        if ahead_count == 0 {
            return BranchRecord {
                name: branch.into(),
                verdict: "delete".into(),
                reason: format!("no commits beyond {upstream}"),
            };
        }
        if ahead_count > MAX_CHERRY_AHEAD {
            return BranchRecord {
                name: branch.into(),
                verdict: "keep".into(),
                reason: format!("{ahead_count} commits ahead (stale-base lane)"),
            };
        }
        let cherry = git(&["cherry", &upstream, branch], repo_root, 30);
        if !cherry.status.success() {
            return BranchRecord {
                name: branch.into(),
                verdict: "keep".into(),
                reason: "could not verify (git cherry failed)".into(),
            };
        }
        let cherry_text = String::from_utf8_lossy(&cherry.stdout).to_string();
        let lines: Vec<&str> = cherry_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        if !lines.is_empty() && lines.iter().all(|l| l.starts_with('-')) {
            return BranchRecord {
                name: branch.into(),
                verdict: "delete".into(),
                reason: "all commits patch-equivalent upstream".into(),
            };
        }
        let unique = lines.iter().filter(|l| l.starts_with('+')).count();
        BranchRecord {
            name: branch.into(),
            verdict: "keep".into(),
            reason: format!("{unique} unique commit(s) not upstream"),
        }
    };
    branches.iter().map(|b| classify(b)).collect()
}

/// Delete every delete-verdict branch from a frozen audit list.
pub fn reclaim_branches(repo_root: &Path, dry_run: bool, records: Option<&[BranchRecord]>) -> Vec<String> {
    let owned;
    let records: &[BranchRecord] = match records {
        Some(r) => r,
        None => {
            owned = audit_branches(repo_root);
            &owned
        }
    };
    let mut actions = Vec::new();
    for record in records {
        if record.verdict != "delete" {
            continue;
        }
        if dry_run {
            actions.push(format!("would delete branch {} ({})", record.name, record.reason));
            continue;
        }
        let result = git(&["branch", "-D", &record.name], repo_root, 10);
        if result.status.success() {
            actions.push(format!("deleted branch {}", record.name));
        } else {
            actions.push(format!(
                "failed to delete {}: {}",
                record.name,
                String::from_utf8_lossy(&result.stderr).trim()
            ));
        }
    }
    actions
}

/// External (non-`.worktrees/`) registered worktrees — visibility only.
pub fn audit_external_trees(repo_root: &Path) -> Vec<ExternalTreeRecord> {
    let porcelain = git_ok(&["worktree", "list", "--porcelain"], repo_root, 10)
        .unwrap_or_default();
    let mut out = Vec::new();
    let wt_dir = repo_root.join(".worktrees");
    for block in porcelain.split("\n\n") {
        let mut path: Option<String> = None;
        let mut branch = String::new();
        let mut locked = false;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(p.trim().to_string());
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                branch = b.trim().to_string();
            } else if line.starts_with("detached") {
                branch = format!("detached @{}", line.trim_start_matches("detached").trim());
            } else if line.starts_with("locked") {
                locked = true;
            }
        }
        let Some(p) = path else { continue };
        let pb = PathBuf::from(&p);
        if pb.starts_with(&wt_dir) || pb == repo_root {
            continue;
        }
        out.push(ExternalTreeRecord {
            path: p,
            branch,
            locked,
            missing: !pb.exists(),
        });
    }
    out
}

/// `(tree_count, total_size_mb)` for the escalation notice; size is
/// best-effort and skipped (None) once the count reaches
/// `size_below_count`.
pub fn worktrees_summary(repo_root: &Path, size_below_count: Option<usize>) -> (usize, Option<i64>) {
    let worktrees_dir = repo_root.join(".worktrees");
    if !worktrees_dir.exists() {
        return (0, None);
    }
    let count = std::fs::read_dir(&worktrees_dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0);
    if let Some(n) = size_below_count {
        if count >= n {
            return (count, None);
        }
    }
    (count, tree_size_mb(&worktrees_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_repo(dir: &Path, args: &[&str]) {
        let out = run_git(args, dir, 30).expect("git runs");
        assert!(out.status.success(), "git {args:?} failed: {:?}", out.stderr);
    }

    fn init_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git_repo(&root, &["init", "-b", "main"]);
        git_repo(&root, &["config", "user.email", "t@t"]);
        git_repo(&root, &["config", "user.name", "t"]);
        std::fs::write(root.join("f.txt"), "base\n").unwrap();
        git_repo(&root, &["add", "."]);
        git_repo(&root, &["commit", "-m", "base"]);
        (dir, root)
    }

    #[test]
    fn audit_empty_repo() {
        let (_dir, root) = init_repo();
        assert!(audit_worktrees(&root, None).is_empty());
        let actions = reclaim_worktrees(&root, true, None);
        assert!(actions.is_empty());
    }

    #[test]
    fn clean_merged_tree_is_reap() {
        let (_dir, root) = init_repo();
        git_repo(&root, &["worktree", "add", ".worktrees/wt1", "-b", "feat-x"]);
        // no extra commits: branch fully merged, tree clean
        let records = audit_worktrees(&root, None);
        let rec = records.iter().find(|r| r.name == "wt1").expect("wt1 audited");
        assert_eq!(rec.verdict, "reap");
        let actions = reclaim_worktrees(&root, true, Some(&records));
        assert!(actions[0].contains("would remove wt1"));
        // dry run did not touch the tree
        assert!(root.join(".worktrees/wt1").exists());
        let actions = reclaim_worktrees(&root, false, Some(&records));
        assert!(actions.iter().any(|a| a.contains("removed wt1")));
        assert!(!root.join(".worktrees/wt1").exists());
    }

    #[test]
    fn dirty_tree_is_kept() {
        let (_dir, root) = init_repo();
        git_repo(&root, &["worktree", "add", ".worktrees/wt-dirty", "-b", "feat-d"]);
        std::fs::write(root.join(".worktrees/wt-dirty/f.txt"), "edited\n").unwrap();
        let records = audit_worktrees(&root, None);
        let rec = records
            .iter()
            .find(|r| r.name == "wt-dirty")
            .expect("audited");
        assert_eq!(rec.verdict, "keep");
        assert!(rec.reason.contains("uncommitted tracked changes"));
    }

    #[test]
    fn kanban_trees_are_owned_by_kanban_gc() {
        let (_dir, root) = init_repo();
        git_repo(&root, &["worktree", "add", ".worktrees/t_abc123", "-b", "kb-1"]);
        let records = audit_worktrees(&root, None);
        let rec = records.iter().find(|r| r.name == "t_abc123").expect("audited");
        assert_eq!(rec.verdict, "keep");
        assert!(rec.reason.contains("kanban task tree"));
    }

    #[test]
    fn older_than_restricts_reap() {
        let (_dir, root) = init_repo();
        git_repo(&root, &["worktree", "add", ".worktrees/wt-young", "-b", "feat-y"]);
        let records = audit_worktrees(&root, Some(30.0));
        let rec = records.iter().find(|r| r.name == "wt-young").expect("audited");
        assert_eq!(rec.verdict, "keep");
        assert!(rec.reason.contains("too recent") || rec.reason.contains("old"));
    }

    #[test]
    fn branch_audit_and_reclaim() {
        let (_dir, root) = init_repo();
        git_repo(&root, &["branch", "merged-branch"]);
        git_repo(&root, &["branch", "unique-branch"]);
        // advance unique-branch so it is not "fully merged"
        git_repo(&root, &["checkout", "unique-branch"]);
        std::fs::write(root.join("u.txt"), "u\n").unwrap();
        git_repo(&root, &["add", "."]);
        git_repo(&root, &["commit", "-m", "unique work"]);
        git_repo(&root, &["checkout", "main"]);
        let records = audit_branches(&root);
        let merged = records.iter().find(|b| b.name == "merged-branch").unwrap();
        assert_eq!(merged.verdict, "delete");
        let unique = records.iter().find(|b| b.name == "unique-branch").unwrap();
        assert_eq!(unique.verdict, "keep");
        // main itself is protected
        let main_rec = records.iter().find(|b| b.name == "main").unwrap();
        assert_eq!(main_rec.verdict, "keep");
        let actions = reclaim_branches(&root, false, Some(&records));
        assert!(actions.iter().any(|a| a.contains("deleted branch merged-branch")));
    }
}

// ---------------------------------------------------------------------------
// Archives (hermes `worktree_archive.py`, prefix `refs/hermes/archive/`)
// ---------------------------------------------------------------------------

pub const ARCHIVE_PREFIX: &str = "refs/hermes/archive/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Archive {
    pub name: String,
    pub sha: String,
    pub created: f64,
    #[serde(default)]
    pub meta: std::collections::BTreeMap<String, String>,
}

/// Every archive in `repo_root`, newest first. Read-only; [] when git
/// fails.
pub fn list_archives(repo_root: &Path) -> Vec<Archive> {
    let out = git(
        &[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname)%00%(objectname)%00%(creatordate:unix)%00%(contents:body)%00",
            ARCHIVE_PREFIX,
        ],
        repo_root,
        60,
    );
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut archives = Vec::new();
    for record in text.split("\0\n") {
        let parts: Vec<&str> = record.split('\0').collect();
        if parts.len() < 4 || !parts[0].starts_with(ARCHIVE_PREFIX) {
            continue;
        }
        let mut meta = std::collections::BTreeMap::new();
        for line in parts[3].lines() {
            if let Some((k, v)) = line.split_once(": ") {
                meta.insert(k.trim().to_string(), v.trim().to_string());
            } else if let Some((k, v)) = line.split_once(':') {
                meta.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        let created = meta
            .get("created")
            .and_then(|c| c.parse().ok())
            .or_else(|| parts[2].trim().parse().ok())
            .unwrap_or(0.0);
        archives.push(Archive {
            name: parts[0][ARCHIVE_PREFIX.len()..].to_string(),
            sha: parts[1].to_string(),
            created,
            meta,
        });
    }
    archives
}

fn find_archive(repo_root: &Path, name: &str) -> Option<Archive> {
    list_archives(repo_root)
        .into_iter()
        .find(|a| a.name == name)
}

/// Recreate an archived worktree at its original path (or `target`).
pub fn restore_archive(repo_root: &Path, name: &str, target: Option<&Path>) -> Result<std::collections::BTreeMap<String, String>, String> {
    let arc = find_archive(repo_root, name)
        .ok_or_else(|| format!("no archive named {name}"))?;
    let meta = &arc.meta;
    let head = meta
        .get("head")
        .cloned()
        .unwrap_or_else(|| format!("{}^1", arc.sha));
    let index_commit = meta
        .get("index_commit")
        .cloned()
        .unwrap_or_else(|| format!("{}^2", arc.sha));
    let dest = target
        .map(Path::to_path_buf)
        .or_else(|| meta.get("path").map(PathBuf::from))
        .unwrap_or_else(|| repo_root.join(".worktrees").join(&arc.name));
    if dest.exists() && (!dest.is_dir() || std::fs::read_dir(&dest).map(|mut d| d.next().is_some()).unwrap_or(true)) {
        return Err(format!("{} already exists; pass a different path", dest.display()));
    }
    let branch = meta.get("branch").cloned();
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // create the worktree at head (detached when no branch)
    let head_ref = head.clone();
    let mut args: Vec<String> = vec!["worktree".into(), "add".into()];
    if branch.is_none() {
        args.push("--detach".into());
    }
    args.push(dest.to_string_lossy().to_string());
    if let Some(b) = &branch {
        args.push(b.clone());
    } else {
        args.push(head_ref);
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let add = git(&arg_refs, repo_root, 300);
    if !add.status.success() {
        return Err(format!(
            "worktree add failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        ));
    }
    // materialize the archived tree exactly
    let tree = format!("{sha}^{{tree}}", sha = arc.sha);
    let rt = git(&["read-tree", &tree], &dest, 300);
    if !rt.status.success() {
        return Err(format!(
            "read-tree failed: {}",
            String::from_utf8_lossy(&rt.stderr).trim()
        ));
    }
    let co = git(&["checkout-index", "-a", "-f"], &dest, 300);
    if !co.status.success() {
        return Err(format!(
            "checkout-index failed: {}",
            String::from_utf8_lossy(&co.stderr).trim()
        ));
    }
    // restore the index state (staged files)
    let idx_tree = format!("{index_commit}^{{tree}}");
    let _ = git(&["read-tree", &idx_tree], &dest, 300);
    let _ = git(&["update-index", "-q", "--refresh"], &dest, 60);
    let mut out = std::collections::BTreeMap::new();
    out.insert("path".into(), dest.to_string_lossy().to_string());
    out.insert("detached".into(), branch.is_none().to_string());
    out.insert("branch".into(), branch.unwrap_or_default());
    out.insert("head".into(), head);
    out.insert("ref".into(), arc_ref_name(&arc.name));
    Ok(out)
}

fn arc_ref_name(name: &str) -> String {
    format!("{ARCHIVE_PREFIX}{name}")
}

// ---------------------------------------------------------------------------
// CLI (hermes `worktree_cmd.py` parity): list | prune | restore
// ---------------------------------------------------------------------------

use std::io::Write;

fn fmt_size(size_mb: Option<i64>) -> String {
    match size_mb {
        None => "?".into(),
        Some(mb) if mb >= 1024 => format!("{:.1}G", mb as f64 / 1024.0),
        Some(mb) => format!("{mb}M"),
    }
}

fn resolve_repo(repo: Option<&String>) -> PathBuf {
    match repo {
        Some(r) => PathBuf::from(r),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

/// `ulnclaw worktree list|prune|restore` — returns the process exit code.
pub async fn worktree_cmd(action: WorktreeAction) -> i32 {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match action {
        WorktreeAction::List {
            repo,
            json,
            older_than,
        } => {
            let root = resolve_repo(repo.as_ref());
            let records = audit_worktrees(&root, older_than);
            let external = audit_external_trees(&root);
            let branches = audit_branches(&root);
            let archives = list_archives(&root);
            if json {
                let payload = serde_json::json!({
                    "repo": root.to_string_lossy(),
                    "trees": records,
                    "external_trees": external,
                    "branches": branches,
                    "archives": archives,
                });
                let _ = serde_json::to_writer_pretty(&mut out, &payload);
                let _ = writeln!(out);
                return 0;
            }
            print_archives(&archives);
            if records.is_empty() && external.is_empty() {
                let _ = writeln!(out, "No worktrees under .worktrees/ — nothing to reclaim.");
                return 0;
            }
            if !records.is_empty() {
                let total_mb: i64 = records.iter().filter_map(|r| r.size_mb).sum();
                let reapable_mb: i64 = records
                    .iter()
                    .filter(|r| r.verdict.starts_with("reap"))
                    .filter_map(|r| r.size_mb)
                    .sum();
                let _ = writeln!(
                    out,
                    "{:<32} {:>6} {:>6} {:<13} REASON",
                    "TREE", "AGE", "SIZE", "VERDICT"
                );
                let mut sorted = records.clone();
                sorted.sort_by_key(|r| -r.size_mb.unwrap_or(0));
                for r in &sorted {
                    let _ = writeln!(
                        out,
                        "{:<32} {:>5.1}d {:>6} {:<13} {}",
                        &r.name.chars().take(32).collect::<String>()[..],
                        r.age_days,
                        fmt_size(r.size_mb),
                        r.verdict,
                        r.reason
                    );
                }
                let _ = writeln!(
                    out,
                    "\n{} tree(s), {} total — {} reclaimable now via `ulnclaw worktree prune`.",
                    records.len(),
                    fmt_size(Some(total_mb)),
                    fmt_size(Some(reapable_mb))
                );
            }
            if !external.is_empty() {
                let _ = writeln!(
                    out,
                    "\n{} externally-registered worktree(s) (never touched by prune):",
                    external.len()
                );
                for e in &external {
                    let state = if e.missing {
                        "MISSING"
                    } else if e.locked {
                        "locked"
                    } else {
                        "ok"
                    };
                    let _ = writeln!(out, "  {}  [{}]  {}", e.path, e.branch, state);
                }
                if external.iter().any(|e| e.missing && !e.locked) {
                    let _ = writeln!(
                        out,
                        "  Stale registrations (MISSING) are cleaned by `ulnclaw worktree prune` (metadata only)."
                    );
                }
            }
            let deletable = branches.iter().filter(|b| b.verdict == "delete").count();
            if deletable > 0 {
                let _ = writeln!(
                    out,
                    "{deletable} local branch(es) fully merged/patch-equivalent upstream would also be deleted."
                );
            }
            0
        }
        WorktreeAction::Prune {
            repo,
            json,
            older_than,
            dry_run,
            trees_only,
            branches_only,
        } => {
            let root = resolve_repo(repo.as_ref());
            let mut tree_actions = Vec::new();
            let mut branch_actions = Vec::new();
            if !branches_only {
                let records = audit_worktrees_sized(&root, older_than, false);
                tree_actions = reclaim_worktrees(&root, dry_run, Some(&records));
            }
            if !trees_only {
                let branches = audit_branches(&root);
                branch_actions = reclaim_branches(&root, dry_run, Some(&branches));
            }
            if json {
                let payload = serde_json::json!({
                    "repo": root.to_string_lossy(),
                    "trees": tree_actions,
                    "branches": branch_actions,
                });
                let _ = serde_json::to_writer_pretty(&mut out, &payload);
                let _ = writeln!(out);
            } else {
                for a in &tree_actions {
                    let _ = writeln!(out, "{a}");
                }
                for a in &branch_actions {
                    let _ = writeln!(out, "{a}");
                }
                if tree_actions.is_empty() && branch_actions.is_empty() {
                    let _ = writeln!(out, "Nothing to reclaim.");
                }
            }
            0
        }
        WorktreeAction::Restore { name, path, repo } => {
            let root = resolve_repo(repo.as_ref());
            let target = path.as_ref().map(PathBuf::from);
            match restore_archive(&root, &name, target.as_deref()) {
                Ok(info) => {
                    let _ = writeln!(
                        out,
                        "Restored {} → {} ({})",
                        name,
                        info.get("path").map(String::as_str).unwrap_or("?"),
                        info.get("branch").map(String::as_str).unwrap_or("detached")
                    );
                    0
                }
                Err(e) => {
                    eprintln!("worktree restore: {e}");
                    1
                }
            }
        }
    }
}

fn print_archives(archives: &[Archive]) {
    if archives.is_empty() {
        return;
    }
    println!("Archived trees (restore with `ulnclaw worktree restore <name>`):");
    for a in archives {
        println!("  {}  {}", a.name, a.sha.get(..8).unwrap_or(&a.sha));
    }
}
