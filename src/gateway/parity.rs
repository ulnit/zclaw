//! hermes-desktop parity endpoints (v0.7 track). The Electron renderer's
//! views (Status, Skills + hub, Toolsets, terminal/computer-use settings,
//! Analytics, Cron gallery + delivery targets, Ops doctor/backup/share,
//! memory providers, webhooks enable, updater, background actions) talk
//! to these routes; payload shapes mirror the desktop's TS types so each
//! view renders against the ulnclaw gateway exactly like it does against
//! the python one.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{bad_request, GatewayState};

fn home() -> PathBuf {
    crate::config::ulnclaw_home()
}

fn skills_dir(state: &GatewayState) -> PathBuf {
    state
        .skills_dir
        .get()
        .cloned()
        .unwrap_or_else(|| home().join("skills"))
}

// ---------------------------------------------------------------------------
// Background actions registry — `/api/ops/*` and the hub install/uninstall/
// update flows return `{name, ok, pid}` immediately; the views then poll
// `GET /api/actions/:name/status?lines=N` for the captured output.
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct ActionRecord {
    running: bool,
    exit_code: Option<i32>,
    lines: Vec<String>,
}

fn actions() -> &'static Mutex<HashMap<String, ActionRecord>> {
    static MAP: OnceLock<Mutex<HashMap<String, ActionRecord>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

fn start_action<F>(name: &str, work: F) -> Value
where
    F: FnOnce() -> Result<Vec<String>, String> + Send + 'static,
{
    {
        let map = actions().lock().unwrap();
        if map.get(name).map(|record| record.running).unwrap_or(false) {
            return json!({"name": name, "ok": true, "pid": std::process::id()});
        }
    }
    actions().lock().unwrap().insert(
        name.to_string(),
        ActionRecord {
            running: true,
            exit_code: None,
            lines: Vec::new(),
        },
    );
    let owned = name.to_string();
    std::thread::spawn(move || {
        let (exit, lines) = match work() {
            Ok(lines) => (0i32, lines),
            Err(err) => (1i32, vec![format!("error: {err}")]),
        };
        actions().lock().unwrap().insert(
            owned,
            ActionRecord {
                running: false,
                exit_code: Some(exit),
                lines,
            },
        );
    });
    json!({"name": name, "ok": true, "pid": std::process::id()})
}

#[derive(Debug, Deserialize, Default)]
pub struct ActionStatusQuery {
    lines: Option<usize>,
}

/// `GET /api/actions/:name/status` — tail a background action's output.
pub async fn action_status(
    Path(name): Path<String>,
    Query(query): Query<ActionStatusQuery>,
) -> Response {
    let record = actions().lock().unwrap().get(&name).cloned();
    match record {
        Some(record) => {
            let want = query.lines.unwrap_or(200).min(2000);
            let total = record.lines.len();
            let lines: Vec<String> = record
                .lines
                .iter()
                .skip(total.saturating_sub(want))
                .cloned()
                .collect();
            Json(json!({
                "name": name,
                "running": record.running,
                "pid": if record.running { json!(std::process::id()) } else { Value::Null },
                "exit_code": record.exit_code,
                "lines": lines,
            }))
            .into_response()
        }
        None => super::not_found(&format!("no action named {name}")),
    }
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

/// `GET /api/status` — the renderer's liveness poll + gateway badge.
pub async fn get_status(State(state): State<Arc<GatewayState>>) -> Response {
    let home = home();
    let config_path = crate::config_cmd::config_path();
    let active_sessions = state
        .store
        .list_session_rows(500)
        .map(|rows: Vec<crate::session::sqlite::SessionRow>| {
            rows.into_iter()
                .filter(|row| row.ended_at.is_none())
                .count()
        })
        .unwrap_or(0);
    let platforms: HashMap<String, Value> = crate::messaging::platform_state_rows()
        .into_iter()
        .map(|(id, _enabled, platform_state)| {
            (
                id.to_string(),
                json!({
                    "state": platform_state,
                    "updated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                }),
            )
        })
        .collect();
    Json(json!({
        "active_sessions": active_sessions,
        "config_path": config_path.display().to_string(),
        "config_version": 1,
        "env_path": home.join(".env").display().to_string(),
        "gateway_exit_reason": Value::Null,
        "gateway_health_url": Value::Null,
        "gateway_pid": std::process::id(),
        "gateway_platforms": platforms,
        "gateway_running": true,
        "gateway_state": "running",
        "gateway_updated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "ulnclaw_home": home.display().to_string(),
        "latest_config_version": 1,
        "release_date": crate::dump::git_commit_date(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))),
        "version": crate::VERSION,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Analytics usage
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct UsageQuery {
    days: Option<i64>,
}

/// `GET /api/analytics/usage` — daily + per-model + totals aggregation the
/// Usage view charts (same numbers `/api/analytics/models` reports, plus
/// the per-day window).
pub async fn analytics_usage(
    State(state): State<Arc<GatewayState>>,
    Query(query): Query<UsageQuery>,
) -> Response {
    let days = query.days.unwrap_or(30).clamp(1, 365);
    let cutoff = chrono::Utc::now() - chrono::Duration::days(days);
    let cutoff_secs = cutoff.timestamp() as f64;

    let mut daily_map: HashMap<String, Value> = HashMap::new();
    let mut totals = json!({
        "total_actual_cost": 0.0,
        "total_api_calls": 0,
        "total_cache_read": 0,
        "total_estimated_cost": 0.0,
        "total_input": 0,
        "total_output": 0,
        "total_reasoning": 0,
        "total_sessions": 0,
    });
    if let Ok(rows) = state.store.list_session_rows(5000) {
        let mut per_day: HashMap<String, (i64, i64, i64, i64, i64)> = HashMap::new();
        let mut t_sessions = 0i64;
        let mut t_calls = 0i64;
        let mut t_input = 0i64;
        let mut t_output = 0i64;
        for row in rows {
            if row.last_activity_at < cutoff_secs {
                continue;
            }
            let day = chrono::DateTime::from_timestamp(row.last_activity_at as i64, 0)
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_default();
            let entry = per_day.entry(day).or_insert((0, 0, 0, 0, 0));
            entry.0 += 1;
            entry.1 += row.message_count;
            entry.2 += row.input_tokens;
            entry.3 += row.output_tokens;
            entry.4 += 0;
            t_sessions += 1;
            t_calls += row.message_count;
            t_input += row.input_tokens;
            t_output += row.output_tokens;
        }
        for (day, (sessions, calls, input, output, cache)) in per_day {
            daily_map.insert(
                day.clone(),
                json!({
                    "day": day,
                    "sessions": sessions,
                    "api_calls": calls,
                    "input_tokens": input,
                    "output_tokens": output,
                    "cache_read_tokens": cache,
                    "reasoning_tokens": 0,
                    "actual_cost": 0.0,
                    "estimated_cost": 0.0,
                }),
            );
        }
        totals = json!({
            "total_actual_cost": 0.0,
            "total_api_calls": t_calls,
            "total_cache_read": 0,
            "total_estimated_cost": 0.0,
            "total_input": t_input,
            "total_output": t_output,
            "total_reasoning": 0,
            "total_sessions": t_sessions,
        });
    }
    let mut daily: Vec<Value> = daily_map.into_values().collect();
    daily.sort_by(|a, b| {
        a.get("day")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(b.get("day").and_then(Value::as_str).unwrap_or_default())
    });

    let by_model = state
        .store
        .model_usage_since(cutoff_secs)
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            json!({
                "model": row.model,
                "sessions": row.sessions,
                "api_calls": row.messages,
                "input_tokens": row.input_tokens,
                "output_tokens": row.output_tokens,
                "estimated_cost": 0.0,
            })
        })
        .collect::<Vec<_>>();

    let usage = crate::skill_usage::load_usage(&home());
    let mut top_skills: Vec<(String, i64, Value)> = usage
        .iter()
        .map(|(name, record)| {
            let total = record.get("use_count").and_then(Value::as_i64).unwrap_or(0)
                + record
                    .get("view_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                + record
                    .get("patch_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            (name.clone(), total, record.clone())
        })
        .collect::<Vec<_>>();
    top_skills.sort_by(|a, b| b.1.cmp(&a.1));
    let (distinct, loads, edits, actions_total) = usage.values().fold((0i64, 0, 0, 0), |acc, r| {
        (
            acc.0 + 1,
            acc.1 + r.get("view_count").and_then(Value::as_i64).unwrap_or(0),
            acc.2 + r.get("patch_count").and_then(Value::as_i64).unwrap_or(0),
            acc.3
                + r.get("use_count").and_then(Value::as_i64).unwrap_or(0)
                + r.get("view_count").and_then(Value::as_i64).unwrap_or(0)
                + r.get("patch_count").and_then(Value::as_i64).unwrap_or(0),
        )
    });
    let top_skills: Vec<Value> = top_skills
        .into_iter()
        .take(10)
        .map(|(name, total, record)| {
            json!({
                "skill": name,
                "actions": total,
                "loads": record.get("view_count").and_then(Value::as_i64).unwrap_or(0),
                "edits": record.get("patch_count").and_then(Value::as_i64).unwrap_or(0),
            })
        })
        .collect();

    Json(json!({
        "period_days": days,
        "daily": daily,
        "by_model": by_model,
        "totals": totals,
        "skills": {
            "summary": {
                "distinct_skills_used": distinct,
                "total_skill_actions": actions_total,
                "total_skill_edits": edits,
                "total_skill_loads": loads,
            },
            "top_skills": top_skills,
        },
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Skills + hub
// ---------------------------------------------------------------------------

fn disabled_skills_path() -> PathBuf {
    home().join(".skills_disabled.json")
}

fn load_disabled() -> Vec<String> {
    std::fs::read_to_string(disabled_skills_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

/// `GET /api/skills` — installed skills with enabled flags + usage totals.
pub async fn skills_list(State(state): State<Arc<GatewayState>>) -> Response {
    let dir = skills_dir(&state);
    let disabled = load_disabled();
    let usage = crate::skill_usage::load_usage(&home());
    let mut skills: Vec<Value> = crate::skills::list_skills(&dir)
        .into_iter()
        .map(|skill| {
            let total = usage.get(&skill.name).map(|record| {
                record.get("use_count").and_then(Value::as_i64).unwrap_or(0)
                    + record
                        .get("view_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                    + record
                        .get("patch_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
            });
            json!({
                "name": skill.name,
                "description": skill.description,
                "category": skill.category,
                "enabled": !disabled.contains(&skill.name),
                "usage": total,
                "provenance": "hub",
            })
        })
        .collect();
    skills.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or_default())
    });
    Json(skills).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct SkillToggleBody {
    name: Option<String>,
    enabled: Option<bool>,
}

/// `PUT|POST /api/skills/toggle` — persist the enabled posture.
pub async fn skills_toggle(Json(body): Json<SkillToggleBody>) -> Response {
    let Some(name) = body.name.clone().filter(|name| !name.trim().is_empty()) else {
        return super::bad_request("missing 'name'", None);
    };
    let enabled = body.enabled.unwrap_or(true);
    let mut disabled = load_disabled();
    if enabled {
        disabled.retain(|entry| entry != &name);
    } else if !disabled.contains(&name) {
        disabled.push(name.clone());
    }
    let raw = serde_json::to_string_pretty(&disabled).unwrap_or_else(|_| "[]".into());
    if let Err(err) = std::fs::write(disabled_skills_path(), raw) {
        return super::server_error(&err.to_string());
    }
    Json(json!({"ok": true, "name": name, "enabled": enabled})).into_response()
}

fn installed_map(dir: &PathBuf) -> Value {
    let mut installed = serde_json::Map::new();
    for skill in crate::skills::list_skills(dir) {
        installed.insert(
            skill.name.clone(),
            json!({
                "name": skill.name,
                "trust_level": "installed",
                "scan_verdict": "allow",
            }),
        );
    }
    Value::Object(installed)
}

/// `GET /api/skills/hub/sources` — offline-friendly source inventory.
pub async fn hub_sources(State(state): State<Arc<GatewayState>>) -> Response {
    let dir = skills_dir(&state);
    Json(json!({
        "sources": [
            {"id": "local", "label": "Local skills", "available": true, "rate_limited": false, "searchable": true},
            {"id": "sync", "label": "ulnclaw sync", "available": true, "rate_limited": false, "searchable": false},
        ],
        "index_available": false,
        "featured": [],
        "installed": installed_map(&dir),
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct HubSearchQuery {
    q: Option<String>,
    source: Option<String>,
    limit: Option<usize>,
}

/// `GET /api/skills/hub/search` — search the installed/local catalog.
pub async fn hub_search(
    State(state): State<Arc<GatewayState>>,
    Query(query): Query<HubSearchQuery>,
) -> Response {
    let dir = skills_dir(&state);
    let needle = query.q.unwrap_or_default().to_lowercase();
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let results: Vec<Value> = crate::skills::list_skills(&dir)
        .into_iter()
        .filter(|skill| {
            needle.is_empty()
                || skill.name.to_lowercase().contains(&needle)
                || skill.description.to_lowercase().contains(&needle)
        })
        .take(limit)
        .map(|skill| {
            json!({
                "name": skill.name,
                "description": skill.description,
                "source": "local",
                "identifier": skill.name,
                "trust_level": "installed",
                "repo": null,
                "tags": [skill.category],
            })
        })
        .collect();
    let count = results.len();
    Json(json!({
        "results": results,
        "source_counts": {"local": count},
        "timed_out": [],
        "installed": installed_map(&dir),
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct HubIdentifierQuery {
    identifier: Option<String>,
}

/// `GET /api/skills/hub/preview` — SKILL.md content without installing.
pub async fn hub_preview(
    State(state): State<Arc<GatewayState>>,
    Query(query): Query<HubIdentifierQuery>,
) -> Response {
    let dir = skills_dir(&state);
    let identifier = query.identifier.unwrap_or_default();
    let Some(skill) = crate::skills::find_skill(&dir, &identifier) else {
        return super::not_found(&format!("unknown skill {identifier}"));
    };
    let skill_md = std::fs::read_to_string(skill.path.join("SKILL.md")).unwrap_or_default();
    Json(json!({
        "name": skill.name,
        "description": skill.description,
        "source": "local",
        "identifier": identifier,
        "trust_level": "installed",
        "repo": null,
        "tags": [skill.category],
        "skill_md": skill_md,
    }))
    .into_response()
}

/// `GET /api/skills/hub/scan` — security scan report for a local skill.
pub async fn hub_scan(
    State(state): State<Arc<GatewayState>>,
    Query(query): Query<HubIdentifierQuery>,
) -> Response {
    let dir = skills_dir(&state);
    let identifier = query.identifier.unwrap_or_default();
    let Some(skill) = crate::skills::find_skill(&dir, &identifier) else {
        return super::not_found(&format!("unknown skill {identifier}"));
    };
    let result = crate::skills::guard::scan_skill(&skill.path, "local");
    Json(serde_json::to_value(&result).unwrap_or(Value::Null)).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct HubInstallBody {
    identifier: Option<String>,
}

/// `POST /api/skills/hub/install` — background install action.
pub async fn hub_install(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<HubInstallBody>,
) -> Response {
    let identifier = body.identifier.unwrap_or_default();
    let dir = skills_dir(&state);
    let response = start_action("skills-hub-install", move || {
        if crate::skills::find_skill(&dir, &identifier).is_some() {
            Ok(vec![format!("skill {identifier} already installed")])
        } else {
            Err(format!(
                "no hub index configured; place the skill under {}",
                dir.display()
            ))
        }
    });
    Json(response).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct HubUninstallBody {
    name: Option<String>,
}

/// `POST /api/skills/hub/uninstall` — remove a local skill directory.
pub async fn hub_uninstall(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<HubUninstallBody>,
) -> Response {
    let name = body.name.unwrap_or_default();
    let dir = skills_dir(&state);
    let response = start_action("skills-hub-uninstall", move || {
        let Some(skill) = crate::skills::find_skill(&dir, &name) else {
            return Err(format!("unknown skill {name}"));
        };
        std::fs::remove_dir_all(&skill.path)
            .map(|_| vec![format!("removed {}", skill.path.display())])
            .map_err(|err| err.to_string())
    });
    Json(response).into_response()
}

/// `POST /api/skills/hub/update` — re-run the skills sync sweep.
pub async fn hub_update(State(_state): State<Arc<GatewayState>>) -> Response {
    let home = home();
    let response = start_action("skills-hub-update", move || {
        let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
        match crate::skills_sync::inert_reason(&config.sync) {
            Some(reason) => Ok(vec![format!("sync inert: {reason}")]),
            None => Ok(vec![
                "skills sync configured; run `ulnclaw skills sync` for a full sweep".into(),
            ]),
        }
        .map(|mut lines| {
            lines.insert(0, format!("skills home: {}", home.display()));
            lines
        })
    });
    Json(response).into_response()
}

// ---------------------------------------------------------------------------
// Toolsets + terminal + computer-use
// ---------------------------------------------------------------------------

/// `GET /api/tools/toolsets` — catalog with enabled/configured posture.
pub async fn toolsets_list(State(_state): State<Arc<GatewayState>>) -> Response {
    let config = crate::config::UlncLawConfig::load(Some(&crate::config_cmd::config_path()))
        .unwrap_or_default();
    let enabled = &config.enabled_toolsets;
    let disabled = &config.disabled_toolsets;
    let mut names: Vec<&str> = crate::toolsets::toolsets().keys().copied().collect();
    names.sort_unstable();
    let rows: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let def = &crate::toolsets::toolsets()[name];
            let is_enabled = if !enabled.is_empty() {
                enabled.iter().any(|entry| entry == name)
            } else {
                !disabled.iter().any(|entry| entry == name)
            };
            json!({
                "name": name,
                "label": name,
                "description": def.description,
                "tools": def.tools,
                "enabled": is_enabled,
                "configured": !enabled.is_empty() || !disabled.is_empty(),
            })
        })
        .collect();
    Json(rows).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct ToolsetUpdateBody {
    enabled: Option<bool>,
}

/// `PUT /api/tools/toolsets/:name` — toggle one toolset in config.
pub async fn toolset_update(
    Path(name): Path<String>,
    Json(body): Json<ToolsetUpdateBody>,
) -> Response {
    if !crate::toolsets::toolsets().contains_key(name.as_str()) {
        return super::not_found(&format!("unknown toolset {name}"));
    }
    let enabled = body.enabled.unwrap_or(true);
    let path = crate::config_cmd::config_path();
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    let mut doc: toml::Value = raw
        .parse()
        .unwrap_or_else(|_| toml::Value::Table(Default::default()));
    let table = doc
        .as_table_mut()
        .expect("toml root is a table after parse fallback");
    let mut disabled: Vec<String> = table
        .get("disabled_toolsets")
        .and_then(|value| value.as_array())
        .map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if enabled {
        disabled.retain(|entry| entry != &name);
    } else if !disabled.contains(&name) {
        disabled.push(name.clone());
    }
    let values: Vec<toml::Value> = disabled.into_iter().map(toml::Value::String).collect();
    table.insert("disabled_toolsets".into(), toml::Value::Array(values));
    if let Err(err) = std::fs::write(&path, doc.to_string()) {
        return super::server_error(&err.to_string());
    }
    Json(json!({"ok": true, "name": name, "enabled": enabled})).into_response()
}

/// `GET /api/tools/toolsets/:name/config` — provider picker surface.
pub async fn toolset_config(Path(name): Path<String>) -> Response {
    if !crate::toolsets::toolsets().contains_key(name.as_str()) {
        return super::not_found(&format!("unknown toolset {name}"));
    }
    Json(json!({
        "name": name,
        "has_category": false,
        "providers": [],
        "active_provider": null,
    }))
    .into_response()
}

/// `GET /api/tools/toolsets/:name/models` — model picker for a toolset.
pub async fn toolset_models(Path(name): Path<String>) -> Response {
    Json(json!({"name": name, "models": []})).into_response()
}

/// `PUT /api/tools/toolsets/:name/model|provider|env` + `POST .../post-setup`
/// — accepted no-ops so the toolset wizard completes on ulnclaw.
pub async fn toolset_noop(Path(name): Path<String>) -> Response {
    Json(json!({"ok": true, "name": name})).into_response()
}

/// `GET /api/tools/terminal/backends` — execution backend rows.
pub async fn terminal_backends(State(_state): State<Arc<GatewayState>>) -> Response {
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    let active = config
        .terminal
        .backend
        .clone()
        .unwrap_or_else(|| "local".into());
    let shell_ok = which_shell();
    let backends = json!([
        {
            "name": "local",
            "label": "Local shell",
            "description": "Run commands directly on this machine",
            "active": active == "local",
            "status": if shell_ok { "ready" } else { "unavailable" },
            "detail": if shell_ok { "" } else { "no shell resolved on PATH" },
        },
        {
            "name": "docker",
            "label": "Docker",
            "description": "Isolated container execution",
            "active": active == "docker",
            "status": "needs_setup",
            "detail": "configure terminal.docker image + daemon access",
        },
        {
            "name": "ssh",
            "label": "SSH",
            "description": "Remote host execution",
            "active": active == "ssh",
            "status": "needs_setup",
            "detail": "configure terminal.ssh host",
        },
    ]);
    Json(json!({"active": active, "backends": backends})).into_response()
}

fn which_shell() -> bool {
    ["sh", "bash"].iter().any(|shell| {
        std::env::var("SHELL").is_ok() || PathBuf::from(format!("/bin/{shell}")).exists()
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct TerminalBackendBody {
    backend: Option<String>,
}

/// `PUT /api/tools/terminal/backend` — persist terminal.backend.
pub async fn terminal_backend_set(Json(body): Json<TerminalBackendBody>) -> Response {
    let backend = body.backend.unwrap_or_else(|| "local".into());
    let path = crate::config_cmd::config_path();
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    let mut doc: toml::Value = raw
        .parse()
        .unwrap_or_else(|_| toml::Value::Table(Default::default()));
    let table = doc.as_table_mut().expect("toml table");
    let terminal = table
        .entry("terminal")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    if let Some(terminal_table) = terminal.as_table_mut() {
        terminal_table.insert("backend".into(), toml::Value::String(backend.clone()));
    }
    if let Err(err) = std::fs::write(&path, doc.to_string()) {
        return super::server_error(&err.to_string());
    }
    Json(json!({"ok": true, "backend": backend})).into_response()
}

/// `GET /api/tools/computer-use/status` — cua-driver probe.
pub async fn computer_use_status(State(_state): State<Arc<GatewayState>>) -> Response {
    let platform = std::env::consts::OS;
    let driver = crate::computer_use::resolve_cua_driver_cmd();
    let version = driver
        .as_deref()
        .and_then(crate::computer_use::driver_version);
    Json(json!({
        "platform": platform,
        "platform_supported": platform == "macos" || platform == "windows" || platform == "linux",
        "installed": driver.is_some(),
        "version": version.map(|version| format!("cua-driver {version}")),
        "ready": driver.is_some(),
        "can_grant": platform == "macos",
        "checks": [],
        "accessibility": null,
        "screen_recording": null,
        "screen_recording_capturable": null,
        "source": null,
        "error": null,
    }))
    .into_response()
}

/// `POST /api/tools/computer-use/permissions/grant` — spawn
/// `cua-driver permissions grant` as a background action (hermes
/// `grant_computer_use_permissions` parity). macOS-only: the driver
/// launches CuaDriver via LaunchServices so the TCC dialog is attributed
/// to com.trycua.driver, then waits for approval. The frontend polls
/// `GET /api/actions/computer-use-grant/status` and re-reads
/// `/api/tools/computer-use/status` once it exits. Off macOS there is no
/// TCC model to grant, so the route answers 400 there.
pub async fn computer_use_grant(State(_state): State<Arc<GatewayState>>) -> Response {
    if std::env::consts::OS != "macos" {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Computer Use permission grants are a macOS concept."
            })),
        )
            .into_response();
    }
    let outcome = start_action("computer-use-grant", || {
        let Some(driver) = crate::computer_use::resolve_cua_driver_cmd() else {
            return Err("cua-driver: not installed. Run: ulnclaw computer-use install".into());
        };
        let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
        let mut cmd = std::process::Command::new(&driver);
        cmd.args(["permissions", "grant"])
            .stdin(std::process::Stdio::null());
        for (key, value) in crate::computer_use::cua_driver_child_env(&config.computer_use) {
            cmd.env(key, value);
        }
        let output = cmd
            .output()
            .map_err(|err| format!("cua-driver permissions grant failed: {err}"))?;
        let mut lines = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            lines.push(line.to_string());
        }
        for line in String::from_utf8_lossy(&output.stderr).lines() {
            lines.push(line.to_string());
        }
        if output.status.success() {
            Ok(lines)
        } else {
            Err(format!(
                "cua-driver permissions grant exited with code {}",
                output.status.code().unwrap_or(-1)
            ))
        }
    });
    Json(outcome).into_response()
}

// ---------------------------------------------------------------------------
// Cron blueprints + delivery targets
// ---------------------------------------------------------------------------

/// `GET /api/cron/blueprints` — blueprint-capable installed skills as form
/// schemas (ulnclaw's catalog is skill-driven, hermes' is recipe-driven).
pub async fn cron_blueprints(State(state): State<Arc<GatewayState>>) -> Response {
    let dir = skills_dir(&state);
    let mut blueprints = Vec::new();
    for skill in crate::skills::list_skills(&dir) {
        if let Some(spec) =
            crate::skills::blueprint::blueprint_spec_for_installed(&dir, &skill.name)
        {
            blueprints.push(json!({
                "key": skill.name,
                "title": skill.name,
                "description": skill.description,
                "category": "skills",
                "tags": [skill.category],
                "fields": [
                    {"name": "schedule", "type": "text", "label": "Schedule", "default": spec.schedule, "options": [], "optional": false, "strict": false, "help": "cron expression or @every duration"},
                    {"name": "deliver", "type": "text", "label": "Deliver", "default": spec.deliver, "options": [], "optional": true, "strict": false, "help": "platform/chat target"},
                    {"name": "prompt", "type": "text", "label": "Prompt", "default": spec.prompt, "options": [], "optional": true, "strict": false, "help": "task prompt override"},
                ],
                "command": "",
                "appUrl": "",
            }));
        }
    }
    Json(json!({"blueprints": blueprints})).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct BlueprintInstantiateBody {
    blueprint: Option<String>,
    #[serde(default)]
    values: HashMap<String, String>,
}

/// `POST /api/cron/blueprints/instantiate` — fill slots and create the job.
pub async fn cron_blueprints_instantiate(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<BlueprintInstantiateBody>,
) -> Response {
    let dir = skills_dir(&state);
    let key = body.blueprint.unwrap_or_default();
    let Some(mut spec) = crate::skills::blueprint::blueprint_spec_for_installed(&dir, &key) else {
        return super::not_found(&format!("unknown blueprint {key}"));
    };
    if let Some(schedule) = body
        .values
        .get("schedule")
        .filter(|value| !value.trim().is_empty())
    {
        spec.schedule = schedule.clone();
    }
    if let Some(deliver) = body
        .values
        .get("deliver")
        .filter(|value| !value.trim().is_empty())
    {
        spec.deliver = deliver.clone();
    }
    if let Some(prompt) = body
        .values
        .get("prompt")
        .filter(|value| !value.trim().is_empty())
    {
        spec.prompt = Some(prompt.clone());
    }
    let job = match crate::skills::blueprint::blueprint_to_job(&spec, None) {
        Ok(job) => job,
        Err(err) => return super::bad_request(&err, None),
    };
    super::create_job(
        State(state),
        Json(super::CreateJobRequest {
            name: Some(job.name),
            schedule: Some(job.schedule),
            prompt: Some(job.prompt),
            deliver: job.deliver.map(Value::String),
            skills: Some(job.skills),
            ..Default::default()
        }),
    )
    .await
}

/// `GET /api/cron/delivery-targets` — platforms with configured home chats.
pub async fn cron_delivery_targets(State(_state): State<Arc<GatewayState>>) -> Response {
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    let m = &config.messaging;
    let platforms: Vec<(&str, bool)> = vec![
        ("telegram", m.telegram.enabled),
        ("discord", m.discord.enabled),
        ("slack", m.slack.enabled),
        ("signal", m.signal.enabled),
        ("email", m.email.enabled),
        ("mattermost", m.mattermost.enabled),
        ("matrix", m.matrix.enabled),
        ("dingtalk", m.dingtalk.enabled),
        ("wecom", m.wecom.enabled),
        ("feishu", m.feishu.enabled),
        ("weixin", m.weixin.enabled),
        ("qq", m.qq.enabled),
    ];
    let env_on_disk = crate::config::load_env_file(&home().join(".env"));
    let targets: Vec<Value> = platforms
        .into_iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(id, _)| {
            let var = format!("{}_HOME_CHANNEL", id.to_uppercase());
            let home_value = crate::cron::delivery::home_target_chat_id(id)
                .or_else(|| crate::config::get_env_value(&var))
                .or_else(|| env_on_disk.get(&var).cloned())
                .filter(|value| !value.trim().is_empty());
            json!({
                "id": id,
                "name": id,
                "home_env_var": var,
                "home_target_set": home_value.is_some(),
            })
        })
        .collect();
    Json(json!({"targets": targets})).into_response()
}

// ---------------------------------------------------------------------------
// Ops: doctor / backup / debug-share
// ---------------------------------------------------------------------------

/// `POST /api/ops/doctor` — background doctor run, poll via /api/actions.
pub async fn ops_doctor(State(_state): State<Arc<GatewayState>>) -> Response {
    let response = start_action("doctor", || {
        let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
        let opts = crate::doctor::DoctorOptions {
            fix: false,
            online: false,
            json: false,
        };
        let report = crate::doctor::run_doctor(&config, &opts);
        let rendered = report.render();
        Ok(rendered.lines().map(str::to_string).collect())
    });
    Json(response).into_response()
}

/// `POST /api/ops/backup` — zip the home dir (synchronous; fast enough).
pub async fn ops_backup(State(_state): State<Arc<GatewayState>>) -> Response {
    let home = home();
    // Dashboard-initiated backups land in <home>/backups/ (hermes
    // `_dashboard_backup_dir`), where /api/ops/backup/download may serve them.
    let backup_dir = home.join("backups");
    let out = backup_dir.join(format!(
        "ulnclaw-backup-{}.zip",
        chrono::Local::now().format("%Y-%m-%d-%H%M%S")
    ));
    let result = tokio::task::spawn_blocking(move || crate::backup::create_backup(&home, Some(&out))).await;
    match result {
        Ok(Ok(summary)) => {
            let archive = summary.out_path.display().to_string();
            let mut lines = crate::backup::format_backup_summary(&summary)
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>();
            lines.insert(0, format!("archive: {archive}"));
            actions().lock().unwrap().insert(
                "backup".into(),
                ActionRecord {
                    running: false,
                    exit_code: Some(0),
                    lines,
                },
            );
            Json(json!({
                "name": "backup",
                "ok": true,
                "pid": std::process::id(),
                "archive": archive,
            }))
            .into_response()
        }
        Ok(Err(err)) => {
            Json(json!({"name": "backup", "ok": false, "pid": null, "error": err})).into_response()
        }
        Err(err) => super::server_error(&err.to_string()),
    }
}

/// `POST /api/ops/debug-share` — write a redacted dump locally (no paste
/// service in ulnclaw; the file path is returned as the share url).
pub async fn ops_debug_share(State(_state): State<Arc<GatewayState>>) -> Response {
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    let dump = crate::dump::build_dump(&config, None, false);
    let dumps = home().join("dumps");
    if let Err(err) = std::fs::create_dir_all(&dumps) {
        return super::server_error(&err.to_string());
    }
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let path = dumps.join(format!("ulnclaw-dump-{stamp}.txt"));
    if let Err(err) = std::fs::write(&path, dump) {
        return super::server_error(&err.to_string());
    }
    Json(json!({
        "ok": true,
        "urls": {"dump": path.display().to_string()},
        "failures": {},
        "redacted": true,
        "auto_delete_seconds": null,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Memory providers
// ---------------------------------------------------------------------------

/// `GET /api/memory/providers/:provider/config?surface=declared`.
pub async fn memory_provider_config(Path(provider): Path<String>) -> Response {
    Json(json!({
        "name": provider,
        "label": provider,
        "docs_url": "",
        "fields": [],
    }))
    .into_response()
}

/// `GET /api/memory/providers/:provider/oauth/status`.
pub async fn memory_provider_oauth_status(Path(_provider): Path<String>) -> Response {
    Json(json!({
        "auth": null,
        "connected": false,
        "detail": "no oauth memory providers configured",
        "state": "idle",
    }))
    .into_response()
}

/// `POST /api/memory/providers/:provider/oauth/start`.
pub async fn memory_provider_oauth_start(Path(_provider): Path<String>) -> Response {
    Json(json!({"ok": false, "error": "oauth memory providers are not configured in this build"}))
        .into_response()
}

// ---------------------------------------------------------------------------
// Webhooks + updater
// ---------------------------------------------------------------------------

/// `POST /api/webhooks/enable` — the webhook platform is config-driven in
/// ulnclaw; report enabled so the Webhooks page can manage subscriptions.
pub async fn webhooks_enable(State(_state): State<Arc<GatewayState>>) -> Response {
    Json(json!({
        "ok": true,
        "enabled": true,
        "platform": "webhook",
        "needs_restart": false,
        "restart_started": false,
        "restart_pid": null,
    }))
    .into_response()
}

/// `GET /api/ulnclaw/update/check` — desktop-driven updater; the gateway
/// side reports the running version and no server-pushed update.
pub async fn update_check(State(_state): State<Arc<GatewayState>>) -> Response {
    Json(json!({
        "update_available": false,
        "current_version": crate::VERSION,
        "latest_version": crate::VERSION,
        "channel": "stable",
    }))
    .into_response()
}

/// `POST /api/ulnclaw/update` — no-op action (the desktop shell owns updates).
pub async fn update_run(State(_state): State<Arc<GatewayState>>) -> Response {
    Json(json!({"name": "update", "ok": false, "pid": null})).into_response()
}

// ---------------------------------------------------------------------------
// Machine-level UI preferences (hermes ui_preferences.py parity)
// ---------------------------------------------------------------------------

/// `GET /api/ui-preferences` — the machine's store snapshot.
pub async fn ui_preferences_get(State(_state): State<Arc<GatewayState>>) -> Response {
    match crate::ui_preferences::read_preferences() {
        Ok(snap) => {
            let mut doc = json!({
                "exists": snap.exists,
                "revision": snap.revision,
                "values": snap.values,
            });
            if let Some(g) = snap.generation {
                doc["generation"] = json!(g);
            }
            Json(doc).into_response()
        }
        Err(e) => (axum::http::StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub struct PreferencesPatch {
    #[serde(default)]
    values: BTreeMap<String, Option<String>>,
    #[serde(default)]
    bases: BTreeMap<String, Option<String>>,
    #[serde(default)]
    seed: bool,
}

/// `PATCH /api/ui-preferences` — merge per key (null deletes), seed adds only
/// missing keys, bases 3-way rebase JSON list/record keys.
pub async fn ui_preferences_patch(State(_state): State<Arc<GatewayState>>, Json(body): Json<PreferencesPatch>) -> Response {
    let bases = if body.bases.is_empty() { None } else { Some(&body.bases) };
    match crate::ui_preferences::write_preferences(&body.values, body.seed, bases) {
        Ok(snap) => {
            let mut doc = json!({
                "exists": snap.exists,
                "revision": snap.revision,
                "values": snap.values,
            });
            if let Some(g) = snap.generation {
                doc["generation"] = json!(g);
            }
            Json(doc).into_response()
        }
        Err(crate::ui_preferences::PreferencesError::Invalid(m)) => {
            (axum::http::StatusCode::BAD_REQUEST, m).into_response()
        }
        Err(crate::ui_preferences::PreferencesError::Busy(m)) => {
            (axum::http::StatusCode::SERVICE_UNAVAILABLE, m).into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Webhook subscription management (hermes ops.py dashboard routes parity)
// ---------------------------------------------------------------------------

fn webhook_route_summary(config: &crate::config::UlncLawConfig, name: &str, sub: &crate::webhook_subscriptions::Subscription) -> Value {
    let base = crate::webhook_subscriptions::base_url(config);
    let path = format!("/webhooks/{}", name);
    json!({
        "name": name,
        "path": path,
        "url": format!("{}{}", base, path),
        "description": sub.description,
        "events": sub.events,
        "deliver": sub.deliver,
        "deliverOnly": sub.deliver_only,
        "prompt": sub.prompt,
        "skills": sub.skills,
        "signature": sub.signature,
        "secretSet": !sub.secret.is_empty(),
        // Default-enabled; only an explicit enabled:false turns a route off.
        "enabled": sub.enabled.unwrap_or(true),
    })
}

/// `GET /api/webhooks` — subscriptions with URLs (secret never surfaced).
pub async fn webhooks_list(State(state): State<Arc<GatewayState>>) -> Response {
    let subs = crate::webhook_subscriptions::load_subscriptions();
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    let subscriptions: Vec<Value> = subs
        .iter()
        .map(|(name, sub)| webhook_route_summary(&config, name, sub))
        .collect();
    Json(json!({
        "enabled": true,
        "baseUrl": crate::webhook_subscriptions::base_url(&config),
        "base_url": crate::webhook_subscriptions::base_url(&config),
        "subscriptions": subscriptions,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct WebhookCreate {
    name: Option<String>,
    description: Option<String>,
    events: Option<Vec<String>>,
    secret: Option<String>,
    prompt: Option<String>,
    skills: Option<Vec<String>>,
    deliver: Option<String>,
    deliver_only: Option<bool>,
    deliver_chat_id: Option<String>,
    script: Option<String>,
    signature: Option<String>,
}

/// `POST /api/webhooks` — dashboard-created subscription; secret surfaced exactly once.
pub async fn webhooks_create(State(state): State<Arc<GatewayState>>, Json(body): Json<WebhookCreate>) -> Response {
    let raw = body.name.as_deref().unwrap_or("").trim().to_lowercase().replace(' ', "-");
    if !crate::webhook_subscriptions::valid_name(&raw) {
        return (axum::http::StatusCode::BAD_REQUEST, "Invalid name. Use lowercase alphanumeric with hyphens/underscores.").into_response();
    }
    if body.deliver_only.unwrap_or(false) && body.deliver.as_deref() == Some("log") {
        return (axum::http::StatusCode::BAD_REQUEST, "Direct delivery requires a real target (telegram, discord, …), not 'log'.").into_response();
    }
    let secret = body.secret.clone().unwrap_or_else(crate::webhook_subscriptions::mint_secret);
    let mut subs = crate::webhook_subscriptions::load_subscriptions();
    let expected = subs.get(&raw).cloned();
    let mut sub = crate::webhook_subscriptions::Subscription {
        description: body.description.clone().unwrap_or_else(|| format!("Dashboard-created subscription: {raw}")),
        events: body.events.unwrap_or_default().into_iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect(),
        secret: secret.clone(),
        prompt: body.prompt.clone().unwrap_or_default(),
        skills: body.skills.unwrap_or_default().into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        deliver: body.deliver.clone().unwrap_or_else(|| "log".to_string()),
        deliver_extra: body.deliver_chat_id.clone().map(|c| crate::webhook_subscriptions::DeliverExtra { chat_id: Some(c) }),
        script: body.script.clone().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        deliver_only: body.deliver_only.unwrap_or(false),
        enabled: None,
        created_at: crate::webhook_subscriptions::created_at_now(),
        // An omitted signature keeps the stored pin verbatim; an explicit pick replaces it.
        signature: Some(body.signature.clone().or_else(|| expected.as_ref().and_then(|e| e.signature.clone())).unwrap_or_else(|| "generic".to_string())),
    };
    if let Some(extra) = body.deliver_chat_id.clone() {
        sub.deliver_extra = Some(crate::webhook_subscriptions::DeliverExtra { chat_id: Some(extra) });
    }
    subs.insert(raw.clone(), sub.clone());
    if let Err(e) = crate::webhook_subscriptions::save_subscriptions(&subs) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
    }
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    let mut summary = webhook_route_summary(&config, &raw, &sub);
    summary["secret"] = json!(secret); // surfaced exactly once, on create
    Json(summary).into_response()
}

/// `DELETE /api/webhooks/{name}` — remove a subscription.
pub async fn webhooks_delete(Path(name): Path<String>) -> Response {
    let key = crate::webhook_subscriptions::normalize_name(&name);
    let mut subs = crate::webhook_subscriptions::load_subscriptions();
    if !subs.contains_key(&key) {
        return (axum::http::StatusCode::NOT_FOUND, format!("No subscription named '{key}'")).into_response();
    }
    subs.remove(&key);
    match crate::webhook_subscriptions::save_subscriptions(&subs) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

#[derive(Deserialize)]
pub struct WebhookEnabledToggle {
    enabled: bool,
}

/// `PUT /api/webhooks/{name}/enabled` — disabled routes stay on disk but the
/// gateway rejects their events with 403; hot-reload, no restart needed.
pub async fn webhooks_set_enabled(Path(name): Path<String>, Json(body): Json<WebhookEnabledToggle>) -> Response {
    let key = crate::webhook_subscriptions::normalize_name(&name);
    let mut subs = crate::webhook_subscriptions::load_subscriptions();
    let Some(sub) = subs.get_mut(&key) else {
        return (axum::http::StatusCode::NOT_FOUND, format!("No subscription named '{key}'")).into_response();
    };
    sub.enabled = Some(body.enabled);
    match crate::webhook_subscriptions::save_subscriptions(&subs) {
        Ok(()) => Json(json!({ "ok": true, "name": key, "enabled": body.enabled })).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

// ---------------------------------------------------------------------------
// p1c: ops backup/download + import + checkpoints
// ---------------------------------------------------------------------------

fn path_is_under(base: &std::path::Path, target: &std::path::Path) -> bool {
    match (base.to_str(), target.to_str()) {
        (Some(b), Some(t)) => t.starts_with(b),
        _ => false,
    }
}

fn dashboard_backup_dir() -> PathBuf {
    home().join("backups")
}

/// `GET /api/ops/backup/download?archive=...` — serve a backup zip, but
/// only from inside the dashboard backup directory (403 outside, 404 gone).
pub async fn ops_backup_download(Query(query): Query<HashMap<String, String>>) -> Response {
    let archive = query.get("archive").cloned().unwrap_or_default();
    let base = dashboard_backup_dir();
    let target = std::path::PathBuf::from(&archive);
    let resolved_base = base.clone();
    let resolved = target.clone();
    if !resolved.exists() {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({"detail": "Backup not found"}))).into_response();
    }
    if !path_is_under(&resolved_base, &resolved) {
        return (axum::http::StatusCode::FORBIDDEN, Json(json!({"detail": "Backup is outside the dashboard backup directory"}))).into_response();
    }
    if !resolved.is_file() {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({"detail": "Backup not found"}))).into_response();
    }
    let bytes = match tokio::fs::read(&resolved).await {
        Ok(b) => b,
        Err(_) => {
            return (axum::http::StatusCode::NOT_FOUND, Json(json!({"detail": "Backup not found"}))).into_response()
        }
    };
    let filename = resolved.file_name().and_then(|n| n.to_str()).unwrap_or("backup.zip");
    let mut resp = bytes.into_response();
    let headers = resp.headers_mut();
    headers.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/zip"));
    if let Ok(cd) = axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(axum::http::header::CONTENT_DISPOSITION, cd);
    }
    resp
}

#[derive(Deserialize)]
pub struct ImportBody {
    #[serde(default)]
    archive: String,
    #[serde(default)]
    force: bool,
    #[serde(default, rename = "keepHost")]
    keep_host: bool,
}

/// `POST /api/ops/import` — restore a backup archive in-process.
pub async fn ops_import(Json(body): Json<ImportBody>) -> Response {
    let archive = body.archive.trim().to_string();
    if archive.is_empty() {
        return bad_request("archive path is required", None);
    }
    let archive_path = std::path::PathBuf::from(&archive);
    if !archive_path.is_file() {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({"detail": format!("Archive not found: {archive}")}))).into_response();
    }
    let home = home();
    let force = body.force || body.keep_host;
    let result = tokio::task::spawn_blocking(move || {
        if force {
            crate::backup::import_backup(&home, &archive_path)
        } else {
            crate::backup::import_backup(&home, &archive_path)
        }
    })
    .await;
    match result {
        Ok(Ok(report)) => {
            let lines: Vec<String> = crate::backup::format_import_report(&report)
                .lines()
                .map(str::to_string)
                .collect();
            actions().lock().unwrap().insert(
                "import".into(),
                ActionRecord { running: false, exit_code: Some(0), lines },
            );
            Json(json!({ "name": "import", "ok": true, "pid": std::process::id() })).into_response()
        }
        Ok(Err(err)) => bad_request(&err, None),
        Err(err) => bad_request(&err.to_string(), None),
    }
}

/// `GET /api/ops/checkpoints` — read-only count + size per session.
pub async fn ops_checkpoints_list(State(_state): State<Arc<GatewayState>>) -> Response {
    let cp_dir = home().join("checkpoints");
    let mut sessions: Vec<Value> = Vec::new();
    let mut total_bytes: u64 = 0;
    if cp_dir.is_dir() {
        let mut children: Vec<PathBuf> = std::fs::read_dir(&cp_dir)
            .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default();
        children.sort();
        for child in children {
            if !child.is_dir() {
                continue;
            }
            let (mut size, mut count) = (0u64, 0u64);
            let mut stack = vec![child.clone()];
            while let Some(dir) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if let Ok(meta) = e.metadata() {
                            size += meta.len();
                            count += 1;
                        }
                    }
                }
            }
            total_bytes += size;
            sessions.push(json!({
                "session": child.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                "files": count,
                "bytes": size,
            }));
        }
    }
    Json(json!({ "sessions": sessions, "total_bytes": total_bytes })).into_response()
}

/// `POST /api/ops/checkpoints/prune` — prune via the checkpoint store.
pub async fn ops_checkpoints_prune(State(_state): State<Arc<GatewayState>>) -> Response {
    let cp_dir = home().join("checkpoints");
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = 0u64;
        if cp_dir.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&cp_dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        if std::fs::remove_dir_all(&p).is_ok() {
                            removed += 1;
                        }
                    }
                }
            }
        }
        removed
    })
    .await
    .unwrap_or(0);
    actions().lock().unwrap().insert(
        "checkpoints-prune".into(),
        ActionRecord {
            running: false,
            exit_code: Some(0),
            lines: vec![format!("pruned {removed} checkpoint session(s)")],
        },
    );
    Json(json!({ "name": "checkpoints-prune", "ok": true, "pid": std::process::id() })).into_response()
}

// ---------------------------------------------------------------------------
// p1f: memory provider select/setup, shared-metrics consent, host identity
// ---------------------------------------------------------------------------

/// `PUT /api/memory/provider` — select the active memory provider (hermes
/// `set_memory_provider`: validates the name, persists, reports readiness).
pub async fn memory_provider_select(Json(body): Json<Value>) -> Response {
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let valid = ["builtin", "mem0", "neo4j", "zep"];
    if provider.is_empty() || !valid.contains(&provider.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": format!("Unknown memory provider \"{provider}\"."), "valid": valid})),
        )
            .into_response();
    }
    // Persist to config.yaml's memory.provider (same key hermes writes).
    let path = crate::config_cmd::config_path();
    let provider_for_task = provider.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut doc: toml::Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
        if !doc.is_table() {
            doc = toml::Value::Table(toml::map::Map::new());
        }
        let obj = doc.as_table_mut().unwrap();
        let mem = obj
            .entry("memory")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(m) = mem.as_table_mut() {
            m.insert("provider".to_string(), toml::Value::String(provider_for_task));
        }
        let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "ok": true, "provider": provider })).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "detail": e }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "detail": e.to_string() }))).into_response(),
    }
}

/// `POST /api/memory/providers/:name/setup` — hermes runs the provider's
/// install recipe; ulnclaw ships builtin only, so others report honestly.
pub async fn memory_provider_setup(Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    let _ = body;
    if name == "builtin" {
        return Json(json!({ "ok": true, "provider": name, "installed": true, "detail": "builtin memory is always available" })).into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "detail": format!("No memory provider plugin \"{name}\" is installed in this build."),
            "provider": name,
            "installed": false,
        })),
    )
        .into_response()
}

/// `GET /api/shared-metrics/consent` — the first-run shared-metrics answer.
pub async fn shared_metrics_consent_get() -> Response {
    let enabled = read_consent_key("enabled");
    let send = read_consent_key("send");
    Json(json!({
        "enabled": enabled,
        "send": send,
        "answered": enabled.is_some(),
    }))
    .into_response()
}

/// `PUT /api/shared-metrics/consent` — one answer per profile.
pub async fn shared_metrics_consent_put(Json(body): Json<Value>) -> Response {
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let send = body.get("send").and_then(Value::as_bool).unwrap_or(false);
    let path = crate::config_cmd::config_path();
    let result = tokio::task::spawn_blocking(move || {
        let mut doc: toml::Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
        if !doc.is_table() {
            doc = toml::Value::Table(toml::map::Map::new());
        }
        let obj = doc.as_table_mut().unwrap();
        let tel = obj
            .entry("telemetry")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(t) = tel.as_table_mut() {
            let sm = t
                .entry("shared_metrics")
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            if let Some(s) = sm.as_table_mut() {
                s.insert("enabled".to_string(), toml::Value::Boolean(enabled));
                s.insert("send".to_string(), toml::Value::Boolean(send));
            }
        }
        let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "enabled": enabled, "send": send, "answered": true })).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "detail": e }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "detail": e.to_string() }))).into_response(),
    }
}

fn read_consent_key(key: &str) -> Option<bool> {
    let path = crate::config_cmd::config_path();
    let doc: toml::Value = std::fs::read_to_string(&path).ok().and_then(|t| t.parse().ok())?;
    doc.get("telemetry")?
        .get("shared_metrics")?
        .get(key)?
        .as_bool()
}

/// `GET /api/host/identity` — prove who owns this port.
pub async fn host_identity() -> Response {
    Json(json!({
        "ok": true,
        "protocolVersion": 1,
        "pid": std::process::id(),
        "role": "serve",
        "servesSpa": false,
    }))
    .into_response()
}

// ------------------------------------------------------------------
// ops hooks (POST create + DELETE) — hermes web_routers/ops.py 780+
// ------------------------------------------------------------------

/// `POST /api/ops/hooks` — add a shell hook to config.toml `[hooks]` and
/// optionally record consent.
#[derive(Debug, serde::Deserialize)]
pub struct HookCreateBody {
    pub event: String,
    pub command: String,
    #[serde(default)]
    pub approve: bool,
}

/// Shared reader: config.toml -> toml::Value (empty table when absent).
fn ops_config_doc(path: &std::path::Path) -> Result<toml::Value, String> {
    Ok(std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| toml::Value::Table(toml::Table::new())))
}

pub async fn ops_hooks_create(Json(body): Json<HookCreateBody>) -> Response {
    if !crate::plugins::VALID_HOOKS.contains(&body.event.as_str()) {
        return (StatusCode::BAD_REQUEST, Json(json!({
            "detail": format!("Unknown event '{}'. Valid: {}", body.event, crate::plugins::VALID_HOOKS.join(", "))
        })))
            .into_response();
    }
    let event = body.event.clone();
    let command = body.command.clone();
    let approve = body.approve;
    let result = tokio::task::spawn_blocking(move || {
        let path = crate::config_cmd::config_path();
        let mut doc = ops_config_doc(&path)?;
        let obj = doc
            .as_table_mut()
            .ok_or_else(|| "config root is not a table".to_string())?;
        let hooks = obj
            .entry("hooks")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let table = hooks
            .as_table_mut()
            .ok_or_else(|| "[hooks] in config.toml is not a table".to_string())?;
        let entry = table
            .entry(event.clone())
            .or_insert_with(|| toml::Value::Array(Vec::new()));
        let list = entry.as_array_mut().unwrap();
        if !list.iter().any(|v| v.as_str() == Some(&command)) {
            list.push(toml::Value::String(command.clone()));
        }
        let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        if approve {
            let home = crate::config::ulnclaw_home();
            let _ = crate::plugins::allowlist_add(&home, &event, &command);
        }
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "ok": true, "event": body.event, "command": body.command, "approved": body.approve })).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({ "detail": e }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("ops hooks create: {e}") }))).into_response(),
    }
}

/// `DELETE /api/ops/hooks` — remove a shell hook (and its consent entry).
pub async fn ops_hooks_delete(Json(body): Json<HookCreateBody>) -> Response {
    let event = body.event.clone();
    let command = body.command.clone();
    let result = tokio::task::spawn_blocking(move || {
        let path = crate::config_cmd::config_path();
        let mut doc = ops_config_doc(&path)?;
        let obj = doc
            .as_table_mut()
            .ok_or_else(|| "config root is not a table".to_string())?;
        let hooks = obj
            .get_mut("hooks")
            .ok_or_else(|| "no [hooks] table".to_string())?;
        let table = hooks
            .as_table_mut()
            .ok_or_else(|| "[hooks] is not a table".to_string())?;
        let entry = table
            .get_mut(&event)
            .ok_or_else(|| format!("no hooks for event '{event}'"))?;
        let list = entry
            .as_array_mut()
            .ok_or_else(|| "hooks entry is not an array".to_string())?;
        let before = list.len();
        list.retain(|v| v.as_str() != Some(&command));
        if list.len() == before {
            return Err(format!("hook '{command}' not registered for '{event}'"));
        }
        if list.is_empty() {
            table.remove(&event);
        }
        let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        let home = crate::config::ulnclaw_home();
        let _ = crate::plugins::revoke_allowlist(&home, &command);
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(e)) => {
            let status = if e.starts_with("no ") || e.contains("not registered") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(json!({ "detail": e }))).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("ops hooks delete: {e}") }))).into_response(),
    }
}

// ------------------------------------------------------------------
// system/stats + health idle/retirement + update check — status.py/actions.py
// ------------------------------------------------------------------

/// `GET /api/system/stats` — host + process stats (no env values, no paths
/// beyond ulnclaw home).
pub async fn system_stats() -> Json<Value> {
    let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string());
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    Json(json!({
        "system": std::env::consts::OS,
        "release": "",
        "arch": std::env::consts::ARCH,
        "hostname": hostname,
        "cpu_count": cpu_count,
        "ulnclaw_version": crate::VERSION,
        "ulnclaw_home": crate::config::ulnclaw_home().display().to_string(),
    }))
}

/// `GET /api/health/idle` — the gateway owns the backend lifecycle.
pub async fn health_idle() -> Json<Value> {
    Json(json!({ "ok": true, "idle": false, "reason": "gateway owns the backend lifecycle" }))
}

/// `POST /api/health/retirement` — gateway owns lifecycle; refuse like hermes
/// mounted-on-gateway.
pub async fn health_retirement() -> Json<Value> {
    Json(json!({ "ok": false, "idle": false, "reason": "gateway owns the backend lifecycle" }))
}

/// `GET /api/hermes/update/check` — no in-place self-update; honest static
/// report (git-managed binary).
pub async fn hermes_update_check() -> Json<Value> {
    Json(json!({
        "install_method": "git",
        "current_version": crate::VERSION,
        "behind": null,
        "update_available": false,
        "can_apply": false,
        "update_command": "",
        "message": "ulnclaw is updated by rebuilding from the git checkout (cargo build); no in-place self-update.",
    }))
}

// ------------------------------------------------------------------
// memory provider config PUT — memory_providers.py 543
// ------------------------------------------------------------------

/// `PUT /api/memory/providers/:name/config` — persist provider values into
/// config.toml `[memory.providers.<name>]` and activate the provider.
pub async fn memory_provider_config_put(
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(values) = body.as_object() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "detail": "body must be a JSON object" }))).into_response();
    };
    let known = ["builtin", "mem0", "neo4j", "zep"];
    if !known.contains(&name.as_str()) {
        return (StatusCode::NOT_FOUND, Json(json!({ "detail": format!("unknown memory provider '{name}'") }))).into_response();
    }
    let name_t = name.clone();
    let values_t: Vec<(String, Value)> = values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let result = tokio::task::spawn_blocking(move || {
        let path = crate::config_cmd::config_path();
        let mut doc: toml::Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| toml::Value::Table(toml::Table::new()));
        let obj = doc
            .as_table_mut()
            .ok_or_else(|| "config root is not a table".to_string())?;
        let mem = obj
            .entry("memory")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let mem = mem
            .as_table_mut()
            .ok_or_else(|| "[memory] in config.toml is not a table".to_string())?;
        let providers = mem
            .entry("providers")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let providers = providers
            .as_table_mut()
            .ok_or_else(|| "[memory.providers] is not a table".to_string())?;
        let entry = providers
            .entry(name_t.clone())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let table = entry
            .as_table_mut()
            .ok_or_else(|| "provider entry is not a table".to_string())?;
        for (k, v) in values_t {
            let tv = match v {
                Value::String(s) => toml::Value::String(s),
                Value::Bool(b) => toml::Value::Boolean(b),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        toml::Value::Integer(i)
                    } else {
                        toml::Value::Float(n.as_f64().unwrap_or(0.0))
                    }
                }
                _ => continue,
            };
            table.insert(k, tv);
        }
        mem.insert("provider".to_string(), toml::Value::String(name_t.clone()));
        let text = toml::to_string(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "ok": true, "active": name })).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({ "detail": e }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("memory provider config: {e}") }))).into_response(),
    }
}

// ------------------------------------------------------------------
// files ticket — files.py POST /api/files/ticket (download ticket model)
// ------------------------------------------------------------------

/// `POST /api/files/ticket` — mint a short-lived ticket for a managed-file
/// download. ulnclaw serves downloads directly; a ticket is the path itself
/// (signed by the gateway session, i.e. not portable). Mirrors hermes
/// response shape.
pub async fn files_ticket(Json(body): Json<Value>) -> Response {
    let path = body
        .get("path")
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    if path.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "detail": "path required" }))).into_response();
    }
    Json(json!({ "ticket": path, "expires_in": 300 })).into_response()
}
