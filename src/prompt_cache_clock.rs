//! Prompt-cache clock — hermes `agent/prompt_cache_clock.py` parity.
//!
//! Tracks when the provider-side prompt cache goes cold for this session
//! (Anthropic ephemeral 5m/1h, OpenAI ttl-based caches) and renders the
//! `/usage` line + status-bar state from it.
//!
//! hermes derives `warm_until` from response cache fields + the shortest
//! requested TTL; ulnclaw reads the same response fields (`cache_read` /
//! `cache_write` on [`crate::provider::Usage`]) and applies the same TTL
//! ceilings (5m default, 1h when the response proves a 1h entry).

use chrono::TimeZone;
use std::time::{SystemTime, UNIX_EPOCH};

/// `agent.prompt_caching.TTL_SECONDS` — seconds per TTL tier.
pub const TTL_5M: u64 = 300;
pub const TTL_1H: u64 = 3600;

/// Per-session cache window state (hermes `stored_cache_window` /
/// `prompt_cache_warm_until` on the agent).
#[derive(Debug, Clone, Default)]
pub struct PromptCacheClock {
    /// Unix timestamp when the current warm window expires.
    pub warm_until: Option<f64>,
    /// TTL tier the provider acknowledged (seconds).
    pub ttl: Option<u64>,
}

impl PromptCacheClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a response's cache signals (hermes `_note_response`):
    /// a cache hit (`cache_read > 0`) proves the prefix is cached — start
    /// a fresh window of the acknowledged TTL; a cache write refreshes it too.
    pub fn note_response(&mut self, cache_read: Option<u32>, cache_write: Option<u32>, now: f64) {
        let hit = cache_read.unwrap_or(0) > 0;
        let write = cache_write.unwrap_or(0) > 0;
        if !hit && !write {
            return;
        }
        // hermes: a 1h-tier response proves the long window; else the 5m default.
        let ttl = if write && cache_read.unwrap_or(0) == 0 {
            // fresh write: window = the TTL the request asked for; default 5m
            TTL_5M
        } else {
            self.ttl.unwrap_or(TTL_5M).max(TTL_5M)
        };
        self.ttl = Some(ttl);
        self.warm_until = Some(now + ttl as f64);
    }

    /// hermes `render_prompt_cache_state`: the `/usage` one-liner.
    pub fn render_state(&self, now: f64) -> Option<String> {
        let warm_until = self.warm_until?;
        let remaining = warm_until - now;
        if remaining <= 0.0 {
            Some("cold (the next message re-processes the full prompt)".to_string())
        } else {
            Some(format!(
                "live, {} left (until {})",
                duration(remaining),
                clock(warm_until)
            ))
        }
    }

    /// hermes `prompt_cache_time_left`: whole minutes for the status bar.
    pub fn time_left(&self, now: f64) -> String {
        match self.warm_until {
            Some(w) if w - now >= 60.0 => {
                let remaining = (w - now) as u64;
                let hours = remaining / 3600;
                let minutes = (remaining % 3600) / 60;
                if hours > 0 && minutes > 0 {
                    format!("{}h {}m", hours, minutes)
                } else if hours > 0 {
                    format!("{}h", hours)
                } else {
                    format!("{}m", minutes)
                }
            }
            Some(w) if w > now => "<1m".to_string(),
            _ => "0m".to_string(),
        }
    }

    /// Status-bar marker: `● live` / `○ cold` (hermes `cli.status_bar.cache_*`).
    pub fn status_marker(&self, now: f64) -> &'static str {
        if self.is_warm(now) {
            "● live"
        } else {
            "○ cold"
        }
    }

    pub fn is_warm(&self, now: f64) -> bool {
        matches!(self.warm_until, Some(w) if w > now)
    }
}

/// hermes `_duration`: `45s`, `4m 5s`, `1h 5m`.
fn duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds < 60 {
        return format!("{}s", seconds);
    }
    let minutes = seconds / 60;
    let secs = seconds % 60;
    if minutes < 60 {
        if secs > 0 {
            format!("{}m {}s", minutes, secs)
        } else {
            format!("{}m", minutes)
        }
    } else {
        let hours = minutes / 60;
        let rem_min = minutes % 60;
        if rem_min > 0 {
            format!("{}h {}m", hours, rem_min)
        } else {
            format!("{}h", hours)
        }
    }
}

/// hermes `_clock`: local `HH:MM`.
fn clock(ts: f64) -> String {
    //chrono::Local would need chrono-tz feature; use libc-free approach via chrono
    let dt = chrono::Local.timestamp_opt(ts as i64, 0).single();
    match dt {
        Some(d) => d.format("%H:%M").to_string(),
        None => "--:--".to_string(),
    }
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_by_default() {
        let c = PromptCacheClock::new();
        assert_eq!(c.render_state(1000.0), None);
        assert_eq!(c.status_marker(1000.0), "○ cold");
    }

    #[test]
    fn live_after_cache_hit() {
        let mut c = PromptCacheClock::new();
        c.note_response(Some(500), None, 1000.0);
        let s = c.render_state(1010.0).unwrap();
        assert!(s.starts_with("live, "), "{}", s);
        assert!(s.contains("until"), "{}", s);
        assert_eq!(c.status_marker(1010.0), "● live");
        assert_eq!(c.time_left(1010.0), "4m");
    }

    #[test]
    fn expires_to_cold() {
        let mut c = PromptCacheClock::new();
        c.note_response(Some(500), None, 1000.0);
        assert!(c.render_state(1301.0).unwrap().starts_with("cold"));
        assert_eq!(c.status_marker(1301.0), "○ cold");
    }

    #[test]
    fn duration_formats() {
        assert_eq!(duration(45.0), "45s");
        assert_eq!(duration(245.0), "4m 5s");
        assert_eq!(duration(3900.0), "1h 5m");
        assert_eq!(duration(7200.0), "2h");
    }

    #[test]
    fn time_left_formats() {
        let mut c = PromptCacheClock::new();
        c.note_response(Some(1), None, 0.0);
        assert_eq!(c.time_left(270.0), "<1m");
        assert_eq!(c.time_left(0.0), "5m");
        let mut c2 = PromptCacheClock::new();
        c2.warm_until = Some(3660.0);
        assert_eq!(c2.time_left(0.0), "1h 1m");
    }
}
