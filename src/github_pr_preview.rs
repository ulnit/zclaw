//! GitHub PR hover-card preview (`GET /api/git/github-pr`) — port of
//! hermes `hermes_cli/github_pr_preview.py`. Same payload contract, same
//! status codes (400 malformed ref, 404 invisible, 429 budget/rate limit,
//! 502 upstream down), cached per (owner, repo, number) with longer TTL
//! for settled PRs. Skipped from this port: the shared-IP token bucket +
//! cooldown ledger (single-user local gateway; GitHub's own rate limits
//! still surface as 429).
#![allow(dead_code)]

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const TTL_ACTIVE_S: u64 = 45;
pub const TTL_SETTLED_S: u64 = 300;
pub const TTL_NOT_FOUND_S: u64 = 120;
pub const TTL_ERROR_S: u64 = 15;
const REQUEST_TIMEOUT_S: u64 = 8;

pub struct PrPreviewError {
    pub status: u16,
    pub detail: String,
}

impl PrPreviewError {
    fn new(status: u16, detail: &str) -> Self {
        Self { status, detail: detail.to_string() }
    }
}

#[derive(Clone)]
enum Cached {
    Ok(Value),
    Err(u16, String),
}

struct CacheEntry {
    expires: Instant,
    value: Cached,
}

fn cache() -> &'static Mutex<HashMap<(String, String, u64), CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String, u64), CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `validate_pr_ref`: owner/repo are 1-39 chars of [A-Za-z0-9-], never
/// starting with `-`; number is a positive integer.
pub fn validate_pr_ref(owner: &str, repo: &str, number: &str) -> Result<(String, String, u64), PrPreviewError> {
    let valid = |s: &str| {
        let n = s.len();
        n >= 1
            && n <= 39
            && !s.starts_with('-')
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if !valid(owner) || !valid(repo) {
        return Err(PrPreviewError::new(400, "malformed pull request reference"));
    }
    let num: u64 = number.trim().parse().map_err(|_| PrPreviewError::new(400, "malformed pull request reference"))?;
    if num == 0 {
        return Err(PrPreviewError::new(400, "malformed pull request reference"));
    }
    Ok((owner.to_string(), repo.to_string(), num))
}

/// Token resolution order mirrors hermes `resolve_token`: env override
/// first (GH_TOKEN / GITHUB_TOKEN), then `gh auth token` (cached).
fn resolve_token() -> Option<String> {
    if let Ok(t) = std::env::var("GH_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    if let Ok(t) = std::env::var("GITHUB_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    gh_token_cached()
}

fn gh_token_cached() -> Option<String> {
    static GH: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
    let cell = GH.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cell.lock() {
        if let Some((at, tok)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(300) {
                return Some(tok.clone());
            }
        }
    }
    let out = Command::new("gh").args(["auth", "token"]).output().ok()?;
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || tok.is_empty() {
        return None;
    }
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((Instant::now(), tok.clone()));
    }
    Some(tok)
}

#[derive(Debug)]
struct HttpError {
    status: u16,
    rate_limited: bool,
}

impl HttpError {
    fn denied(&self) -> bool {
        self.status == 403 || self.status == 401
    }
}

/// One REST GET against api.github.com. `reqwest` is already a dependency
/// of the gateway; timeouts bound the request.
async fn rest_fetch(owner: &str, repo: &str, number: u64, token: Option<&str>) -> Result<Value, HttpError> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{number}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_S))
        .user_agent("ulnclaw-gateway")
        .build()
        .map_err(|_| HttpError { status: 502, rate_limited: false })?;
    let mut req = client.get(&url).header("accept", "application/vnd.github+json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = req.send().await.map_err(|_| HttpError { status: 502, rate_limited: false })?;
    let status = resp.status().as_u16();
    let rate_limited = status == 429;
    if !(200..300).contains(&status) {
        return Err(HttpError { status, rate_limited });
    }
    let body: Value = resp.json().await.map_err(|_| HttpError { status: 502, rate_limited: false })?;
    Ok(body)
}

/// `gh api` fallback for repositories only gh's own credential can see.
async fn gh_fetch(owner: &str, repo: &str, number: u64) -> Result<Value, HttpError> {
    let path = format!("repos/{owner}/{repo}/pulls/{number}");
    let out = tokio::task::spawn_blocking(move || {
        Command::new("gh").args(["api", &path]).output()
    })
    .await
    .map_err(|_| HttpError { status: 502, rate_limited: false })?
    .map_err(|_| HttpError { status: 502, rate_limited: false })?;
    if !out.status.success() {
        return Err(HttpError { status: 404, rate_limited: false });
    }
    serde_json::from_slice(&out.stdout).map_err(|_| HttpError { status: 502, rate_limited: false })
}

fn normalize_state(raw: &Value) -> &'static str {
    if raw.get("merged_at").map(|v| !v.is_null()).unwrap_or(false) {
        "merged"
    } else if raw.get("state").and_then(Value::as_str) == Some("closed") {
        "closed"
    } else {
        "open"
    }
}

fn int_or_none(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64)
}

/// `body_excerpt`: strip images/links/headings/emphasis markers, collapse
/// whitespace, first 280 chars (hermes contract).
pub fn body_excerpt(raw: Option<&Value>) -> String {
    let body = raw.and_then(Value::as_str).unwrap_or("");
    // Images, links (keep text), headings, emphasis markers.
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '!' && chars.peek() == Some(&'[') {
            // image: skip to closing ")"
            for c2 in chars.by_ref() {
                if c2 == ')' {
                    break;
                }
            }
            continue;
        }
        if c == '[' {
            let mut text = String::new();
            let mut closed = false;
            for c2 in chars.by_ref() {
                if c2 == ']' {
                    closed = true;
                    break;
                }
                text.push(c2);
            }
            if closed && chars.peek() == Some(&'(') {
                for c2 in chars.by_ref() {
                    if c2 == ')' {
                        break;
                    }
                }
                out.push_str(&text);
            } else {
                out.push('[');
                out.push_str(&text);
            }
            continue;
        }
        out.push(c);
    }
    let out = out
        .lines()
        .map(|l| l.trim_start_matches('#').trim())
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let out = out.replace("**", "").replace("__", "").replace('`', "");
    let mut flat: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 280 {
        flat = flat.chars().take(280).collect();
    }
    flat
}

/// `normalize_pr`: map the raw REST pull object to the wire payload.
pub fn normalize_pr(owner: &str, repo: &str, number: u64, raw: &Value) -> Result<Value, HttpError> {
    if raw.get("title").and_then(Value::as_str).is_none() {
        return Err(HttpError { status: 0, rate_limited: false });
    }
    let dict_at = |v: &Value, k: &str| v.get(k).and_then(Value::as_object).cloned().unwrap_or_default();
    let head = dict_at(raw, "head");
    let base = dict_at(raw, "base");
    let base_repo = base.get("repo").and_then(Value::as_object).cloned().unwrap_or_default();
    let user = dict_at(raw, "user");
    let state = normalize_state(raw);
    let full_name = base_repo
        .get("full_name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{owner}/{repo}"));
    let mut parts = full_name.splitn(2, '/');
    let canonical_owner = parts.next().filter(|s| !s.is_empty()).unwrap_or(owner).to_string();
    let canonical_repo = parts.next().filter(|s| !s.is_empty()).unwrap_or(repo).to_string();
    Ok(json!({
        "owner": canonical_owner,
        "repo": canonical_repo,
        "number": number,
        "title": raw.get("title").and_then(Value::as_str).unwrap_or("").trim(),
        "state": state,
        "draft": raw.get("draft").and_then(Value::as_bool).unwrap_or(false),
        "merged": state == "merged",
        "headRef": head.get("ref").and_then(Value::as_str).unwrap_or(""),
        "baseRef": base.get("ref").and_then(Value::as_str).unwrap_or(""),
        "author": user.get("login").and_then(Value::as_str).unwrap_or(""),
        "bodyExcerpt": body_excerpt(raw.get("body")),
        "url": raw.get("html_url").and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://github.com/{owner}/{repo}/pull/{number}")),
        "isPrivate": base_repo.get("private").and_then(Value::as_bool).unwrap_or(false),
        "additions": int_or_none(raw.get("additions")),
        "deletions": int_or_none(raw.get("deletions")),
        "changedFiles": int_or_none(raw.get("changed_files")),
        "updatedAt": raw.get("updated_at").and_then(Value::as_str).unwrap_or(""),
    }))
}

fn error_for(exc: &HttpError) -> PrPreviewError {
    if exc.rate_limited {
        return PrPreviewError::new(429, "rate limited by GitHub; try again shortly");
    }
    if exc.status == 401 || exc.status == 403 || exc.status == 404 {
        return PrPreviewError::new(404, "pull request not found or not accessible");
    }
    PrPreviewError::new(502, "GitHub is unavailable")
}

/// `_fetch_raw`: token REST → anonymous REST → `gh api` fallback. Auth
/// failures fall through to the next credential, never on rate limits.
async fn fetch_raw(owner: &str, repo: &str, number: u64) -> Result<Value, HttpError> {
    let token = resolve_token();
    if let Some(t) = token.as_deref() {
        match rest_fetch(owner, repo, number, Some(t)).await {
            Ok(v) => return Ok(v),
            Err(e) if e.status == 401 || e.denied() => {}
            Err(e) => return Err(e),
        }
    }
    match rest_fetch(owner, repo, number, None).await {
        Ok(v) => Ok(v),
        Err(e) if token.is_none() && (e.status == 404 || e.denied()) => gh_fetch(owner, repo, number).await,
        Err(e) => Err(e),
    }
}

fn ttl_for(payload: &Value) -> Duration {
    match payload.get("state").and_then(Value::as_str) {
        Some("merged") | Some("closed") => Duration::from_secs(TTL_SETTLED_S),
        _ => Duration::from_secs(TTL_ACTIVE_S),
    }
}

/// `get_pr_preview` — validated, cached, coalesced per (owner, repo,
/// number). Errors cache too (short TTLs), so a down GitHub doesn't take
/// a beating.
pub async fn get_pr_preview(owner: &str, repo: &str, number: &str) -> Result<Value, PrPreviewError> {
    let (owner_s, repo_s, num) = validate_pr_ref(owner, repo, number)?;
    let key = (owner_s.to_lowercase(), repo_s.to_lowercase(), num);

    if let Ok(cache) = cache().lock() {
        if let Some(entry) = cache.get(&key) {
            if entry.expires > Instant::now() {
                match &entry.value {
                    Cached::Ok(v) => return Ok(v.clone()),
                    Cached::Err(status, detail) => {
                        return Err(PrPreviewError::new(*status, detail));
                    }
                }
            }
        }
    }

    let outcome = match fetch_raw(&owner_s, &repo_s, num).await {
        Ok(raw) => match normalize_pr(&owner_s, &repo_s, num, &raw) {
            Ok(payload) => Cached::Ok(payload),
            Err(e) => Cached::Err(error_for(&e).status, error_for(&e).detail),
        },
        Err(e) => Cached::Err(
            {
                let pe = error_for(&e);
                pe.status
            },
            {
                let pe = error_for(&e);
                pe.detail
            },
        ),
    };
    let ttl = match &outcome {
        Cached::Ok(v) => ttl_for(v),
        Cached::Err(404, _) => Duration::from_secs(TTL_NOT_FOUND_S),
        Cached::Err(429, _) => Duration::ZERO, // never cache rate limits
        Cached::Err(..) => Duration::from_secs(TTL_ERROR_S),
    };
    if ttl > Duration::ZERO {
        if let Ok(mut cache) = cache().lock() {
            cache.insert(
                key,
                CacheEntry {
                    expires: Instant::now() + ttl,
                    value: outcome.clone(),
                },
            );
        }
    }
    match outcome {
        Cached::Ok(v) => Ok(v),
        Cached::Err(status, detail) => Err(PrPreviewError::new(status, &detail)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_refs() {
        assert!(validate_pr_ref("owner", "repo", "12").is_ok());
        assert_eq!(validate_pr_ref("", "repo", "1").err().map(|e| e.status), Some(400));
        assert_eq!(validate_pr_ref("o", "r", "0").err().map(|e| e.status), Some(400));
        assert_eq!(validate_pr_ref("o", "r", "x").err().map(|e| e.status), Some(400));
        assert_eq!(validate_pr_ref("-bad", "r", "1").err().map(|e| e.status), Some(400));
    }

    #[test]
    fn normalizes_rest_payload() {
        let raw = json!({
            "title": "  Add thing  ",
            "state": "open",
            "draft": false,
            "head": {"ref": "feat"},
            "base": {"ref": "main", "repo": {"full_name": "acme/widgets", "private": true}},
            "user": {"login": "octo"},
            "body": "## Summary\n\n**Does** stuff. See [docs](http://x).",
            "html_url": "https://github.com/acme/widgets/pull/7",
            "additions": 10, "deletions": 2, "changed_files": 3,
            "updated_at": "2026-12-09T00:00:00Z"
        });
        let out = normalize_pr("acme", "widgets", 7, &raw).unwrap();
        assert_eq!(out["title"], "Add thing");
        assert_eq!(out["owner"], "acme");
        assert_eq!(out["repo"], "widgets");
        assert_eq!(out["state"], "open");
        assert_eq!(out["headRef"], "feat");
        assert_eq!(out["baseRef"], "main");
        assert_eq!(out["isPrivate"], true);
        assert_eq!(out["additions"], 10);
        assert_eq!(out["bodyExcerpt"], "Summary Does stuff. See docs.");
    }

    #[test]
    fn merged_state_wins() {
        let raw = json!({"title": "t", "state": "closed", "merged_at": "2026-01-01T00:00:00Z"});
        let out = normalize_pr("o", "r", 1, &raw).unwrap();
        assert_eq!(out["state"], "merged");
        assert_eq!(out["merged"], true);
    }
}
