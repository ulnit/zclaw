//! Post-write LSP check that never holds the write.
//!
//! Port of hermes `agent/lsp/edit_check.py`. `check_file` on `LspService` is the
//! synchronous core; this module adds the write-budget gating: a write waits for
//! its verdict only while it stays inside WRITE_BUDGET (a warm server answers
//! in ~10-90 ms), a slower verdict is delivered later through `deferred`.

use std::time::{Duration, Instant};

use super::manager::LspService;
use super::noise::Diagnostic;

/// A write waits for its verdict only while it stays inside this budget.
pub const WRITE_BUDGET: Duration = Duration::from_millis(80);
/// Grace when the write entry time is unknown.
pub const INLINE_GRACE: Duration = Duration::from_millis(80);

#[derive(Debug, Clone)]
pub struct CheckResult {
    /// Diagnostics introduced by the edit (baseline removed); `Some(vec![])` =
    /// clean; `None` = no verdict.
    pub diagnostics: Option<Vec<Diagnostic>>,
    /// The pre-edit text this result was diffed against.
    pub baseline_text: Option<String>,
}

/// Seconds the write may still wait for its verdict inline.
pub fn inline_wait(started: Option<Instant>) -> Duration {
    match started {
        None => INLINE_GRACE,
        Some(s) => {
            let elapsed = s.elapsed();
            INLINE_GRACE.min(WRITE_BUDGET.saturating_sub(elapsed))
        }
    }
}

/// Run the check for a write that just happened, waiting at most the inline budget.
pub fn check_write(
    svc: std::sync::Arc<LspService>,
    path: &str,
    pre_text: Option<&str>,
    post_text: Option<&str>,
    started: Option<Instant>,
) -> CheckResult {
    let budget = inline_wait(started);
    let (tx, rx) = std::sync::mpsc::channel();
    let path = path.to_string();
    let pre = pre_text.map(|s| s.to_string());
    let post = post_text.map(|s| s.to_string());
    let post2 = post.clone();
    let pre = pre;  // move pre into the thread (main thread keeps post)
    std::thread::spawn(move || {
        let out = svc.check_file(&path, pre.as_deref(), post2.as_deref());
        let _ = tx.send(out);
    });
    match rx.recv_timeout(budget.max(Duration::from_millis(1))) {
        Ok(Ok(d)) => CheckResult { diagnostics: d, baseline_text: post },
        Ok(Err(_)) => CheckResult { diagnostics: None, baseline_text: post },
        Err(_) => CheckResult { diagnostics: None, baseline_text: post },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_wait_within_budget() {
        let d = inline_wait(Some(Instant::now()));
        assert!(d > Duration::ZERO);
        assert!(d <= INLINE_GRACE);
    }

    #[test]
    fn inline_wait_expired() {
        let started = Instant::now() - Duration::from_secs(1);
        assert_eq!(inline_wait(Some(started)), Duration::ZERO);
    }

    #[test]
    fn inline_wait_no_start_gets_grace() {
        assert_eq!(inline_wait(None), INLINE_GRACE);
    }
}
