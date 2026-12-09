//! Account usage / rate-limit windows — hermes `agent/account_usage.py` parity.
//!
//! The same fetchers and renderer as hermes `/usage` and `hermes usage`:
//! - `openrouter`: credits + key-quota APIs
//! - `anthropic`: OAuth usage API (only OAuth-backed accounts answer)
//! - `openai-codex`: ChatGPT/Codex backend usage (needs the codex auth.json credential)
//!
//! `fetch_account_usage` is fail-open like hermes: a provider with no credential answers `None`,
//! a transport failure is reported as a short cause, never the raw error text.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageWindow {
    pub label: String,
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountUsageSnapshot {
    pub provider: String,
    pub source: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
    #[serde(default)]
    pub details: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// hermes `fetch_account_usage` — the provider dispatch.
pub async fn fetch_account_usage(provider: &str) -> Result<Option<AccountUsageSnapshot>, String> {
    match provider {
        "openrouter" => fetch_openrouter().await,
        "anthropic" => fetch_anthropic().await,
        "openai-codex" => fetch_codex().await,
        _ => Ok(None),
    }
}

fn client() -> reqwest::Client {
    crate::url_safety::ssrf_guarded_client(std::time::Duration::from_secs(15))
}

// ---------------------------------------------------------------------------
// OpenRouter
// ---------------------------------------------------------------------------

async fn fetch_openrouter() -> Result<Option<AccountUsageSnapshot>, String> {
    let token = crate::config::get_env_value("OPENROUTER_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        return Ok(None);
    }
    let base = crate::config::get_env_value("OPENROUTER_BASE_URL")
        .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_string());
    let base = base.trim_end_matches('/').to_string();
    let client = client();
    let get = |path: &'static str| {
        let client = client.clone();
        let url = format!("{base}/{path}");
        let token = token.clone();
        async move {
            let resp = client
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(|_| "RequestError".to_string())?
                .error_for_status()
                .map_err(|e| format!("HTTPStatusError: HTTP {}", e.status().map(|s| s.as_u16()).unwrap_or(0)))?;
            let v: Value = resp.json().await.map_err(|_| "JSONDecodeError".to_string())?;
            Ok::<Value, String>(v.get("data").cloned().unwrap_or(Value::Null))
        }
    };
    let credits = get("credits").await?;
    let key_data = get("key").await.unwrap_or(Value::Null);

    let num = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_f64());
    let balance = num(&credits, "total_credits").unwrap_or(0.0) - num(&credits, "total_usage").unwrap_or(0.0);
    let mut details = vec![format!("Credits balance: ${:.2}", balance.max(0.0))];
    let mut windows = Vec::new();
    let (limit, remaining) = (num(&key_data, "limit"), num(&key_data, "limit_remaining"));
    let limit_reset = key_data
        .get("limit_reset")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if let (Some(l), Some(r)) = (limit, remaining) {
        if l > 0.0 && (0.0..=l).contains(&r) {
            let parts = vec![
                format!("${:.2} of ${:.2} remaining", r, l),
                if limit_reset.is_empty() { String::new() } else { format!("resets {limit_reset}") },
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>();
            windows.push(UsageWindow {
                label: "API key quota".into(),
                used_percent: Some((l - r) / l * 100.0),
                reset_at: None,
                detail: parts.join(" • "),
            });
        }
    }
    if let Some(usage) = num(&key_data, "usage") {
        let mut parts = vec![format!("API key usage: ${usage:.2} total")];
        for (key, label) in [("usage_daily", "today"), ("usage_weekly", "this week"), ("usage_monthly", "this month")] {
            if let Some(v) = num(&key_data, key) {
                if v > 0.0 {
                    parts.push(format!("${v:.2} {label}"));
                }
            }
        }
        details.push(parts.join(" • "));
    }
    Ok(Some(AccountUsageSnapshot {
        provider: "openrouter".into(),
        source: "credits_api".into(),
        title: String::new(),
        plan: String::new(),
        windows,
        details,
        unavailable_reason: None,
    }))
}

// ---------------------------------------------------------------------------
// Anthropic (OAuth usage API)
// ---------------------------------------------------------------------------

async fn fetch_anthropic() -> Result<Option<AccountUsageSnapshot>, String> {
    let token = crate::config::get_env_value("ANTHROPIC_API_KEY")
        .or_else(|| crate::config::get_env_value("ANTHROPIC_AUTH_TOKEN"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        return Ok(None);
    }
    // Only OAuth-shaped tokens answer the usage endpoint (hermes `_is_oauth_token`).
    let is_oauth = token.starts_with("sk-ant-oat") || token.matches('.').count() >= 2;
    if !is_oauth {
        return Ok(Some(AccountUsageSnapshot {
            provider: "anthropic".into(),
            source: "oauth_usage_api".into(),
            title: String::new(),
            plan: String::new(),
            windows: Vec::new(),
            details: Vec::new(),
            unavailable_reason: Some(
                "Anthropic account limits are only available for OAuth-backed Claude accounts.".into(),
            ),
        }));
    }
    let client = client();
    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| "RequestError".to_string())?
        .error_for_status()
        .map_err(|e| format!("HTTPStatusError: HTTP {}", e.status().map(|s| s.as_u16()).unwrap_or(0)))?;
    let payload: Value = resp.json().await.map_err(|_| "JSONDecodeError".to_string())?;
    let mut windows = Vec::new();
    for (key, label) in [
        ("five_hour", "Current session"),
        ("seven_day", "Current week"),
        ("seven_day_opus", "Opus week"),
        ("seven_day_sonnet", "Sonnet week"),
    ] {
        let Some(block) = payload.get(key) else { continue };
        let used = block.get("utilization").and_then(|v| v.as_f64());
        let reset = block.get("resets_at").and_then(|v| v.as_str()).map(String::from);
        windows.push(UsageWindow {
            label: label.into(),
            used_percent: used.map(|u| u * 100.0),
            reset_at: reset,
            detail: String::new(),
        });
    }
    let mut details = Vec::new();
    if let Some(extra) = payload.get("extra_usage") {
        let used_credits = extra.get("used_credits").and_then(|v| v.as_f64());
        let monthly_limit = extra.get("monthly_limit").and_then(|v| v.as_f64());
        let enabled = extra.get("is_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        if enabled {
            if let (Some(u), Some(l)) = (used_credits, monthly_limit) {
                let currency = extra.get("currency").and_then(|v| v.as_str()).unwrap_or("USD");
                details.push(format!("Extra usage: {u:.2} / {l:.2} {currency}"));
            }
        }
    }
    Ok(Some(AccountUsageSnapshot {
        provider: "anthropic".into(),
        source: "oauth_usage_api".into(),
        title: String::new(),
        plan: String::new(),
        windows,
        details,
        unavailable_reason: None,
    }))
}

// ---------------------------------------------------------------------------
// OpenAI Codex (ChatGPT backend usage)
// ---------------------------------------------------------------------------

async fn fetch_codex() -> Result<Option<AccountUsageSnapshot>, String> {
    // The codex credential lives in hermes' auth.json (`~/.hermes/auth.json`) — the same
    // store ulnclaw's codex-runtime reads. No file, no fetch (hermes: not signed in → None).
    let path = std::env::var("HERMES_HOME")
        .map(|h| std::path::PathBuf::from(h).join("auth.json"))
        .unwrap_or_else(|_| std::path::PathBuf::from("/root/.hermes/auth.json"));
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    let token = v
        .get("openai-codex")
        .and_then(|x| x.get("access_token"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let account_id = v
        .get("openai-codex")
        .and_then(|x| x.get("account_id"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if token.is_empty() {
        return Ok(None);
    }
    let client = client();
    let resp = client
        .get("https://chatgpt.com/backend-api/wham/usage")
        .header("Authorization", format!("Bearer {token}"))
        .header("chatgpt-account-id", &account_id)
        .send()
        .await
        .map_err(|_| "RequestError".to_string())?
        .error_for_status()
        .map_err(|e| format!("HTTPStatusError: HTTP {}", e.status().map(|s| s.as_u16()).unwrap_or(0)))?;
    let payload: Value = resp.json().await.map_err(|_| "JSONDecodeError".to_string())?;
    let rate_limit = payload.get("rate_limit").cloned().unwrap_or(Value::Null);
    let mut windows = Vec::new();
    for (key, label) in [("primary_window", "5h"), ("secondary_window", "Weekly")] {
        let Some(block) = rate_limit.get(key) else { continue };
        let used = block.get("used_percent").and_then(|v| v.as_f64());
        let reset_at = block.get("reset_at").and_then(|v| v.as_str()).map(String::from);
        windows.push(UsageWindow { label: label.into(), used_percent: used, reset_at, detail: String::new() });
    }
    let mut details = Vec::new();
    let plan = payload
        .get("plan_type")
        .and_then(|v| v.as_str())
        .map(title_case_slug)
        .unwrap_or_default();
    Ok(Some(AccountUsageSnapshot {
        provider: "openai-codex".into(),
        source: "usage_api".into(),
        title: String::new(),
        plan,
        windows,
        details,
        unavailable_reason: None,
    }))
}

fn title_case_slug(s: &str) -> String {
    s.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Render (hermes `render_account_usage_lines`)
// ---------------------------------------------------------------------------

pub fn render_account_usage_lines(snap: &AccountUsageSnapshot) -> Vec<String> {
    let bold = "";
    let plan = if snap.plan.is_empty() { String::new() } else { format!(" ({})", snap.plan) };
    let title = if snap.title.is_empty() { "Account usage".to_string() } else { snap.title.clone() };
    let mut lines = vec![
        format!("📈 {bold}{title}{bold}"),
        format!("Provider: {}{}", snap.provider, plan),
    ];
    for w in &snap.windows {
        let mut base = match w.used_percent {
            None => format!("{}: unavailable", w.label),
            Some(used) => {
                format!("{}: {}% remaining ({}% used)", w.label, (100.0 - used).max(0.0).round() as i64, used.max(0.0).round() as i64)
            }
        };
        if let Some(r) = &w.reset_at {
            base.push_str(&format!(" • resets {}", human_reset(r)));
        } else if !w.detail.is_empty() {
            base.push_str(&format!(" • {}", w.detail));
        }
        lines.push(base);
    }
    lines.extend(snap.details.iter().cloned());
    if let Some(reason) = &snap.unavailable_reason {
        lines.push(format!("Unavailable: {reason}"));
    }
    lines
}

fn human_reset(iso: &str) -> String {
    // hermes `_format_reset`: relative phrasing of the reset timestamp.
    match chrono::DateTime::parse_from_rfc3339(iso) {
        Ok(t) => {
            let delta = t.timestamp() - chrono::Utc::now().timestamp();
            if delta <= 0 {
                "now".into()
            } else if delta < 3600 {
                format!("in {}m", delta / 60)
            } else if delta < 86400 {
                format!("in {}h", delta / 3600)
            } else {
                format!("in {}d", delta / 86400)
            }
        }
        Err(_) => iso.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_matches_hermes_shape() {
        let snap = AccountUsageSnapshot {
            provider: "openrouter".into(),
            source: "credits_api".into(),
            title: String::new(),
            plan: String::new(),
            windows: vec![UsageWindow {
                label: "API key quota".into(),
                used_percent: Some(25.0),
                reset_at: None,
                detail: "$15.00 of $20.00 remaining".into(),
            }],
            details: vec!["Credits balance: $15.00".into()],
            unavailable_reason: None,
        };
        let lines = render_account_usage_lines(&snap);
        assert_eq!(lines[0], "📈 Account usage");
        assert_eq!(lines[1], "Provider: openrouter");
        assert_eq!(lines[2], "API key quota: 75% remaining (25% used) • $15.00 of $20.00 remaining");
        assert_eq!(lines[3], "Credits balance: $15.00");
    }

    #[test]
    fn title_case() {
        assert_eq!(title_case_slug("plus"), "Plus");
        assert_eq!(title_case_slug("pro_plan"), "Pro Plan");
    }

    #[tokio::test]
    async fn unknown_provider_answers_none() {
        assert!(fetch_account_usage("not-a-provider").await.unwrap().is_none());
    }
}
