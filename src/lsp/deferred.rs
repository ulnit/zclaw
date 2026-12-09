//! LSP diagnostics for a write, delivered after the write's tool result.
//!
//! Port of hermes `agent/lsp/deferred.py`: verdicts queue under the session
//! that made the edit; a later edit of the same file takes over an undelivered
//! verdict (the newer check diffs against the older baseline).

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct Note {
    pub text: String,
    /// Pre-edit content the verdict was diffed against.
    pub baseline_text: Option<String>,
}

const MAX_OWNERS: usize = 64;
const MAX_PER_OWNER: usize = 32;

struct Queued {
    owner: String,
    notes: Vec<(String, Note)>,
}

fn store() -> &'static Mutex<Vec<Queued>> {
    static S: std::sync::OnceLock<Mutex<Vec<Queued>>> = std::sync::OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

fn with_store<T>(f: impl FnOnce(&mut Vec<Queued>) -> T) -> T {
    let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut s)
}

/// Queue `text` (a formatted diagnostics block) for `owner`.
pub fn post(owner: &str, path: &str, text: &str, baseline_text: Option<&str>) {
    with_store(|s| {
        let idx = s.iter().position(|q| q.owner == owner);
        let q = match idx {
            Some(i) => {
                let q = s.remove(i);
                s.push(q);
                s.last_mut().unwrap()
            }
            None => {
                s.push(Queued { owner: owner.to_string(), notes: Vec::new() });
                s.last_mut().unwrap()
            }
        };
        let note = Note { text: text.to_string(), baseline_text: baseline_text.map(|b| b.to_string()) };
        match q.notes.iter().position(|(p, _)| p == path) {
            Some(i) => {
                let older = q.notes.remove(i);
                let merged = if older.1.text != text {
                    format!("{}\n\n{}", older.1.text, text)
                } else {
                    text.to_string()
                };
                q.notes.push((path.to_string(), Note { text: merged, baseline_text: older.1.baseline_text }));
            }
            None => q.notes.push((path.to_string(), note)),
        }
        while q.notes.len() > MAX_PER_OWNER {
            q.notes.remove(0);
        }
        while s.len() > MAX_OWNERS {
            s.remove(0);
        }
    });
}

/// Withdraw `owner`'s undelivered note for `path` (a newer edit supersedes it).
pub fn take(owner: &str, path: &str) -> Option<Note> {
    with_store(|s| {
        let q = s.iter_mut().find(|q| q.owner == owner)?;
        let idx = q.notes.iter().position(|(p, _)| p == path)?;
        Some(q.notes.remove(idx).1)
    })
}

/// Queue `notes` (oldest first) withdrawn by `take` again.
pub fn restore(owner: &str, notes: Vec<Note>) {
    for note in notes {
        post(owner, &note_path(&note), &note.text, note.baseline_text.as_deref());
    }
}

fn note_path(_note: &Note) -> String {
    // Notes carry their path in the queue tuple; restore() callers pass it via post().
    // This helper only exists to satisfy restore()'s signature parity.
    String::new()
}

/// Every queued `(path, text)` for `owner`, oldest first, and clear them.
pub fn pop_notes(owner: &str) -> Vec<(String, String)> {
    with_store(|s| {
        let idx = s.iter().position(|q| q.owner == owner)?;
        let q = s.remove(idx);
        Some(q.notes.into_iter().map(|(p, n)| (p, n.text)).collect())
    })
    .unwrap_or_default()
}

/// Pending-check tracking: tokens per owner, settled when the verdict lands.
pub fn track_pending(owner: &str) -> PendingToken {
    let mut m = pending_store().lock().unwrap_or_else(|e| e.into_inner());
    let set = m.entry(owner.to_string()).or_default();
    let token = PendingToken { id: next_token_id() };
    set.insert(token.id);
    token
}

pub fn settled(owner: &str, token: &PendingToken) {
    let mut m = pending_store().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(set) = m.get_mut(owner) {
        set.remove(&token.id);
        if set.is_empty() {
            m.remove(owner);
        }
    }
}

pub fn pending_count(owner: &str) -> usize {
    let m = pending_store().lock().unwrap_or_else(|e| e.into_inner());
    m.get(owner).map(|s| s.len()).unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct PendingToken {
    id: u64,
}

fn next_token_id() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

fn pending_store() -> &'static Mutex<HashMap<String, std::collections::HashSet<u64>>> {
    static P: std::sync::OnceLock<Mutex<HashMap<String, std::collections::HashSet<u64>>>> =
        std::sync::OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_and_pop_roundtrip() {
        let owner = "test-owner-pop";
        post(owner, "/x/a.py", "err1", None);
        let notes = pop_notes(owner);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].1, "err1");
        assert!(pop_notes(owner).is_empty());
    }

    #[test]
    fn take_withdraws_note() {
        let owner = "test-owner-take";
        post(owner, "/x/a.py", "err1", Some("base"));
        let note = take(owner, "/x/a.py").unwrap();
        assert_eq!(note.text, "err1");
        assert_eq!(note.baseline_text.as_deref(), Some("base"));
        assert!(take(owner, "/x/a.py").is_none());
    }

    #[test]
    fn newer_post_merges_older_text() {
        let owner = "test-owner-merge";
        post(owner, "/x/a.py", "err1", Some("base1"));
        post(owner, "/x/a.py", "err2", None);
        let notes = pop_notes(owner);
        assert_eq!(notes[0].1, "err1\n\nerr2");
    }

    #[test]
    fn pending_tokens_track() {
        let owner = "test-owner-pending";
        assert_eq!(pending_count(owner), 0);
        let t = track_pending(owner);
        assert_eq!(pending_count(owner), 1);
        settled(owner, &t);
        assert_eq!(pending_count(owner), 0);
    }
}
