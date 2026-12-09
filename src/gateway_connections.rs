//! Gateway connections store (hermes `hermes_cli/gateway_connections{,_normalize}.py`
//! parity): the machine's ONE saved-gateways list that native Desktop and every
//! browser on this machine's Webapp read and write.
//!
//! File: `<root>/gateway-connections.json` beside the UI preferences store
//! (`~/.ulnclaw` here), mode 0600. Document = Electron's v2 connection registry
//! (`apps/desktop/electron/connection-registry.ts`) + `revision` counter +
//! `importedFrom`. Secrets are `{"encoding": "plain", "value": ...}` envelopes.
//! Writers serialize on an in-process mutex, replace the file whole by
//! temp + rename, keep an unparseable file aside as `.corrupt-<ms>`, and treat
//! only a missing file as "no store".
//!
//! The fields only the Cloud machine sync writes (`SERVER_FIELDS`) never come
//! from a client: a save drops them, an edit keeps the stored row's.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

/// File name of the registry store.
pub const STORE_NAME: &str = "gateway-connections.json";
const REGISTRY_VERSION: i64 = 2;
const LOCAL_CONNECTION_ID: &str = "local";
const LABEL_MAX: usize = 64;
const QUARANTINE_CAP: usize = 20;
const KINDS: [&str; 4] = ["local", "remote", "cloud", "ssh"];
const RESERVED_REMOTE_PROFILES: [&str; 5] = ["hermes", "test", "tmp", "root", "sudo"];
/// Written only by the cloud machine sync; never taken from a client's save.
const SERVER_FIELDS: [&str; 3] = ["cloudAccountId", "cloudMachineId", "autoDiscovered"];

/// One error enum with the status class each variant maps to.
#[derive(Debug)]
pub enum StoreError {
    /// 400 — refused save/mutation.
    Refused(String),
    /// 503 — lock busy / unreadable.
    Busy(String),
    /// 404 — no such connection.
    NoSuch(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Refused(m) => write!(f, "{}", m),
            StoreError::Busy(m) => write!(f, "{}", m),
            StoreError::NoSuch(m) => write!(f, "{}", m),
        }
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Busy(e.to_string())
    }
}

/// Registry path (fixed at `~/.ulnclaw/gateway-connections.json`).
pub fn store_path() -> PathBuf {
    crate::config::ulnclaw_home().join(STORE_NAME)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// In-process writer lock (single gateway process).
static STORE_LOCK: Mutex<()> = Mutex::new(());

fn read_doc(path: &Path) -> StoreResult<(Option<Value>, bool)> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, false)),
        Err(e) => return Err(StoreError::Busy(format!("gateway connections store is unreadable: {e}"))),
    };
    let trimmed = raw.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) if v.is_object() => Ok((Some(v), false)),
        Ok(_) => Ok((None, true)),
        Err(_) => Ok((None, true)),
    }
}

fn revision_of(doc: Option<&Value>) -> i64 {
    match doc.and_then(|d| d.get("revision")) {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

fn atomic_write(path: &Path, doc: &Value) -> StoreResult<()> {
    let parent = path.parent().ok_or_else(|| StoreError::Busy("store path has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".{}.tmp-{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("store"), std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(doc).map_err(|e| StoreError::Busy(e.to_string()))?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn write_doc(path: &Path, doc: &Value, corrupt: bool) -> StoreResult<()> {
    if corrupt {
        let aside = path.with_file_name(format!(
            "{}.corrupt-{}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("store"),
            now_ms()
        ));
        let _ = fs::copy(path, aside);
    }
    atomic_write(path, doc)
}

// ---------------------------------------------------------------------------
// JavaScript-flavoured string coercion (the TS normalizers read loose JSON).
// ---------------------------------------------------------------------------

/// JavaScript `String(value)` for parsed JSON values.
pub fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    (f as i64).to_string()
                } else {
                    let _ = f;
                    n.to_string()
                }
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        Value::Object(_) => "[object Object]".to_string(),
        Value::Array(items) => items
            .iter()
            .map(|v| if v.is_null() { String::new() } else { js_string(v) })
            .collect::<Vec<_>>()
            .join(","),
    }
}

fn js_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::String(s) => s.is_empty(),
        Value::Number(n) => n.as_f64().map(|f| f == 0.0 || f.is_nan()).unwrap_or(false),
        _ => false,
    }
}

/// `String(value || '')`.
fn js_str(value: &Value) -> String {
    if js_falsy(value) { String::new() } else { js_string(value) }
}

fn label_key(label: &Value) -> String {
    js_str(label).trim().to_lowercase()
}

fn unique_label(candidate: &Value, taken: &[String]) -> String {
    let used: std::collections::HashSet<String> = taken.iter().map(|t| t.trim().to_lowercase()).collect();
    let base: String = js_str(candidate).trim().chars().take(LABEL_MAX - 4).collect();
    if !used.contains(&base.trim().to_lowercase()) {
        return base;
    }
    let mut n = 2;
    loop {
        let next = format!("{base} {n}");
        if !used.contains(&next.trim().to_lowercase()) {
            return next;
        }
        n += 1;
    }
}

fn label_slug(label: &Value) -> String {
    let lower = js_str(label).trim().to_lowercase();
    let mut slug = String::new();
    let mut dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
    }
    let slug = slug.trim_matches('-').chars().take(48).collect::<String>();
    if slug.is_empty() { "connection".to_string() } else { slug }
}

fn connection_id_for_label(label: &Value, taken: &[String]) -> String {
    let used: std::collections::HashSet<&str> = taken.iter().map(|s| s.as_str()).collect();
    let base = label_slug(label);
    if !used.contains(base.as_str()) && base != LOCAL_CONNECTION_ID {
        return base;
    }
    let mut n = 2;
    loop {
        let next = format!("{base}-{n}");
        if !used.contains(next.as_str()) && next != LOCAL_CONNECTION_ID {
            return next;
        }
        n += 1;
    }
}

fn norm_auth_mode(mode: &Value) -> String {
    if js_str(mode) == "oauth" { "oauth".to_string() } else { "token".to_string() }
}

fn stored_auth_mode(kind: &str, auth_mode: &Value, token: &str) -> String {
    if kind == "cloud" && token.is_empty() {
        "oauth".to_string()
    } else {
        norm_auth_mode(auth_mode)
    }
}

/// `normalizeRemoteBaseUrl`: scheme-less input gets `http://`; query, fragment
/// and trailing slashes go; only http(s) accepted.
pub fn normalize_remote_base_url(raw: &Value) -> Result<String, StoreError> {
    let mut value = js_str(raw).trim().to_string();
    if value.is_empty() {
        return Err(StoreError::Refused("Remote gateway URL is required.".into()));
    }
    let has_scheme = {
        let mut iter = value.chars();
        match iter.next() {
            Some(c) if c.is_ascii_alphabetic() => {
                let rest: String = iter.collect();
                let scheme_end = rest.find("://");
                match scheme_end {
                    Some(idx) => rest[..idx].chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.' || c == '-'),
                    None => false,
                }
            }
            _ => false,
        }
    };
    if !has_scheme {
        value = format!("http://{value}");
    }
    // Split scheme://authority/path
    let (scheme, rest) = value.split_once("://").ok_or_else(|| StoreError::Refused("Remote gateway URL is required.".into()))?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(StoreError::Refused("Remote gateway URL must use http or https.".into()));
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('?') || authority.contains('#') {
        return Err(StoreError::Refused("Remote gateway URL is required.".into()));
    }
    let path = path.trim_end_matches('/');
    let path = path.split(['?', '#']).next().unwrap_or("");
    Ok(format!("{}://{}{}", scheme.to_ascii_lowercase(), authority, path))
}

// ---------------------------------------------------------------------------
// Header names/values and secret envelopes.
// ---------------------------------------------------------------------------

const FORBIDDEN_HEADERS: [&str; 13] = [
    "authorization", "connection", "content-length", "content-type", "cookie", "host", "origin",
    "referer", "te", "trailer", "transfer-encoding", "upgrade", "x-hermes-session-token",
];

fn header_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            matches!(b,
                b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
                | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-')
        })
}

/// `sanitizeHeaderValue`: strip CR/LF, collapse internal whitespace runs.
fn sanitize_header_value(value: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for ch in value.chars() {
        if ch == '\r' || ch == '\n' {
            continue;
        }
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(ch);
    }
    out
}

fn envelope(value: &str) -> Value {
    json!({"encoding": "plain", "value": value})
}

/// Plaintext of a stored envelope; a safeStorage blob reads as unset.
fn plain(secret: Option<&Value>) -> String {
    match secret {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) if o.get("encoding").and_then(|e| e.as_str()) == Some("safeStorage") => String::new(),
        Some(Value::Object(o)) => o.get("value").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        _ => String::new(),
    }
}

fn token_preview(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if value.len() <= 8 {
        Some("set".to_string())
    } else {
        Some(format!("...{}", &value[value.len() - 6..]))
    }
}

// ---------------------------------------------------------------------------
// Public registry (never a token or header value).
// ---------------------------------------------------------------------------

/// `sanitizeConnectionsRegistry` shape: strips token/headers/ownerTokens,
/// publishes `tokenSet`/`tokenPreview`/`headerNames` instead.
pub fn public_registry(reg: &Value) -> Value {
    let empty = Map::new();
    let connections = reg.get("connections").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    let mut pub_rows = Vec::with_capacity(connections.len());
    for row in &connections {
        let obj = row.as_object().unwrap_or(&empty);
        let mut out = Map::new();
        for (k, v) in obj {
            if k == "token" || k == "headers" || k == "ownerTokens" {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
        let token = plain(obj.get("token"));
        let headers = obj.get("headers").and_then(|h| h.as_object());
        out.insert("tokenSet".into(), Value::Bool(!token.is_empty()));
        out.insert("tokenPreview".into(), match token_preview(&token) {
            Some(p) => Value::String(p),
            None => Value::Null,
        });
        let names: Vec<Value> = headers
            .map(|h| h.keys().map(|k| Value::String(k.clone())).collect())
            .unwrap_or_default();
        out.insert("headerNames".into(), Value::Array(names));
        pub_rows.push(Value::Object(out));
    }
    let quarantined = reg.get("quarantined").and_then(|q| q.as_array()).cloned().unwrap_or_default();
    let pub_quarantine: Vec<Value> = quarantined
        .iter()
        .filter_map(|q| {
            let qo = q.as_object()?;
            let reason = qo.get("reason").and_then(|r| r.as_str()).map(|s| s.to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".to_string());
            let label = qo
                .get("entry")
                .and_then(|e| e.as_object())
                .and_then(|e| e.get("label"))
                .and_then(|l| l.as_str())
                .unwrap_or("")
                .to_string();
            Some(json!({"reason": reason, "label": label}))
        })
        .collect();
    json!({
        "version": reg.get("version").cloned().unwrap_or_else(|| json!(REGISTRY_VERSION)),
        "primary": reg.get("primary").cloned().unwrap_or(Value::Null),
        "launchMode": reg.get("launchMode").cloned().unwrap_or(Value::Null),
        "lastUsed": reg.get("lastUsed").cloned().unwrap_or(Value::Null),
        "secureTokenStorage": true,
        "connections": pub_rows,
        "quarantined": pub_quarantine,
    })
}

/// `normalizeRegistry`: the stored document through the connection
/// normalizer, with defaults for the registry-level fields.
pub fn normalize_registry(doc: Option<&Value>) -> Value {
    let empty = Map::new();
    let obj = doc.and_then(|d| d.as_object()).unwrap_or(&empty);
    let mut connections: Vec<Value> = Vec::new();
    let mut quarantined: Vec<Value> = Vec::new();
    for entry in obj.get("connections").and_then(|c| c.as_array()).cloned().unwrap_or_default() {
        match normalize_connection(entry.clone()) {
            Ok(row) => connections.push(row),
            Err(reason) => {
                if quarantined.len() < QUARANTINE_CAP {
                    quarantined.push(json!({"reason": reason, "entry": entry}));
                }
            }
        }
    }
    let primary = js_str(obj.get("primary").unwrap_or(&Value::Null));
    let launch_mode = js_str(obj.get("launchMode").unwrap_or(&Value::Null));
    let last_used = js_str(obj.get("lastUsed").unwrap_or(&Value::Null));
    json!({
        "version": REGISTRY_VERSION,
        "primary": if primary.is_empty() { Value::Null } else { Value::String(primary) },
        "launchMode": if launch_mode.is_empty() { Value::Null } else { Value::String(launch_mode) },
        "lastUsed": if last_used.is_empty() { Value::Null } else { Value::String(last_used) },
        "connections": connections,
        "quarantined": quarantined,
        "disconnectedCloudMachines": obj.get("disconnectedCloudMachines").cloned().unwrap_or_else(|| json!([])),
    })
}

// ---------------------------------------------------------------------------
// Per-connection normalization.
// ---------------------------------------------------------------------------

fn kind_of(entry: &Map<String, Value>) -> String {
    let raw = js_str(entry.get("kind").unwrap_or(&Value::Null));
    if KINDS.contains(&raw.as_str()) {
        raw
    } else {
        "remote".to_string()
    }
}

fn url_of(kind: &str, entry: &Map<String, Value>) -> Result<String, StoreError> {
    match kind {
        "local" => Ok("local".to_string()),
        "ssh" => {
            // SSH entries carry host/user/port, not a URL.
            Ok(String::new())
        }
        _ => normalize_remote_base_url(entry.get("url").unwrap_or(&Value::Null)),
    }
}

fn str_field(entry: &Map<String, Value>, key: &str) -> String {
    js_str(entry.get(key).unwrap_or(&Value::Null)).trim().to_string()
}

/// `normalizeConnectionInput` for a *stored* row: id assigned when missing.
/// Returns `(row, quarantine_reason)` — `Err(reason)` quarantines the entry.
fn normalize_connection(entry: Value) -> Result<Value, String> {
    let obj = entry.as_object().ok_or_else(|| "not an object".to_string())?;
    let kind = kind_of(obj);
    let url = match url_of(&kind, obj) {
        Ok(u) => u,
        Err(e) => return Err(match e { StoreError::Refused(m) => m, _ => "invalid URL".to_string() }),
    };
    let id = str_field(obj, "id");
    let label_raw = obj.get("label").cloned().unwrap_or(Value::Null);
    let mut row = Map::new();
    row.insert("id".into(), Value::String(if id.is_empty() { connection_id_for_label(&label_raw, &[]) } else { id }));
    row.insert("label".into(), Value::String(js_str(&label_raw).trim().chars().take(LABEL_MAX).collect()));
    row.insert("kind".into(), Value::String(kind.clone()));
    row.insert("url".into(), Value::String(url));
    let token = plain(obj.get("token"));
    let auth_mode = stored_auth_mode(&kind, obj.get("authMode").unwrap_or(&Value::Null), &token);
    row.insert("authMode".into(), Value::String(auth_mode));
    // headers: only valid names, forbidden dropped
    let mut headers = Map::new();
    if let Some(Value::Object(raw)) = obj.get("headers") {
        for (name, value) in raw {
            let key = name.trim();
            if key.is_empty() || !header_name_ok(key) || FORBIDDEN_HEADERS.contains(&key.to_ascii_lowercase().as_str()) {
                continue;
            }
            let text = match value {
                Value::String(s) => s.trim().to_string(),
                Value::Object(o) => plain(Some(&Value::Object(o.clone()))),
                _ => String::new(),
            };
            if !text.is_empty() {
                headers.insert(key.to_string(), envelope(&text));
            }
        }
    }
    if !headers.is_empty() {
        row.insert("headers".into(), Value::Object(headers));
    }
    if !token.is_empty() {
        row.insert("token".into(), obj.get("token").cloned().unwrap_or_else(|| envelope(&token)));
    }
    for field in ["cloudAccountId", "cloudMachineId", "autoDiscovered"] {
        if let Some(v) = obj.get(field) {
            if !v.is_null() {
                row.insert(field.into(), v.clone());
            }
        }
    }
    // SSH fields
    if kind == "ssh" {
        for field in ["host", "user", "port", "keyPath", "remoteulnclawPath", "remoteProfile"] {
            let v = str_field(obj, field);
            if !v.is_empty() {
                row.insert(field.into(), Value::String(v));
            }
        }
        if let Some(p) = obj.get("port").and_then(|p| p.as_i64()) {
            row.insert("port".into(), json!(p));
        }
    }
    Ok(Value::Object(row))
}

// ---------------------------------------------------------------------------
// Registry operations (under the store lock).
// ---------------------------------------------------------------------------

fn rows_of(reg: &Value) -> Vec<Value> {
    reg.get("connections").and_then(|c| c.as_array()).cloned().unwrap_or_default()
}

fn find_in(reg: &Value, id: &str) -> Option<Value> {
    rows_of(reg).into_iter().find(|c| c.get("id").and_then(|i| i.as_str()) == Some(id))
}

/// The registry as stored, secrets included (server-internal), plus `revision`.
pub fn read_registry() -> StoreResult<Value> {
    let _guard = STORE_LOCK.lock().map_err(|_| StoreError::Busy("gateway connections store lock poisoned".into()))?;
    let (doc, _) = read_doc(&store_path())?;
    let mut reg = normalize_registry(doc.as_ref());
    reg["revision"] = json!(revision_of(doc.as_ref()));
    Ok(reg)
}

/// The row `id` names, else None.
pub fn find_connection(id: &str) -> StoreResult<Option<Value>> {
    Ok(find_in(&read_registry()?, id))
}

fn dial_fields(entry: &Value) -> Value {
    json!({
        "kind": entry.get("kind").cloned().unwrap_or(Value::Null),
        "url": entry.get("url").cloned().unwrap_or(Value::Null),
        "authMode": entry.get("authMode").cloned().unwrap_or(Value::Null),
        "token": entry.get("token").cloned().unwrap_or(Value::Null),
        "headers": entry.get("headers").cloned().unwrap_or(Value::Null),
    })
}

/// Apply `change` to the fresh registry under the lock; an unchanged registry
/// writes nothing. `Ok(extra)` is returned alongside the new registry.
fn mutate<F>(change: F) -> StoreResult<(Value, Value)>
where
    F: FnOnce(&Value) -> StoreResult<(Value, Value)>,
{
    let _guard = STORE_LOCK.lock().map_err(|_| StoreError::Busy("gateway connections store lock poisoned".into()))?;
    let path = store_path();
    let (doc, corrupt) = read_doc(&path)?;
    let current = normalize_registry(doc.as_ref());
    let (mut updated, extra) = change(&current)?;
    updated = normalize_registry(Some(&updated));
    let mut revision = revision_of(doc.as_ref());
    if updated != current || doc.is_none() {
        revision += 1;
        let mut out = Map::new();
        out.insert("version".into(), json!(REGISTRY_VERSION));
        out.insert("revision".into(), json!(revision));
        for key in ["importedFrom", "importNotices", "quarantinedOverflow"] {
            if let Some(v) = doc.as_ref().and_then(|d| d.get(key)) {
                out.insert(key.into(), v.clone());
            }
        }
        for key in ["primary", "launchMode", "lastUsed", "connections", "quarantined", "disconnectedCloudMachines"] {
            if let Some(v) = updated.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        write_doc(&path, &Value::Object(out), corrupt)?;
    }
    updated["revision"] = json!(revision);
    Ok((updated, extra))
}

/// `saveConnection`: create or edit. Returns the saved row.
pub fn save_connection(payload: &Value) -> StoreResult<Value> {
    let incoming = payload.as_object().ok_or_else(|| StoreError::Refused("Connection payload must be an object.".into()))?;
    let incoming = incoming.clone();
    mutate(|current| {
        let existing = incoming
            .get("id")
            .and_then(|i| i.as_str())
            .filter(|s| !s.is_empty())
            .and_then(|id| find_in(current, id));
        let row = merge_connection_input(&incoming, existing.as_ref(), current)?;
        // Upsert by id
        let mut rows = rows_of(current);
        let id = row.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
        if let Some(pos) = rows.iter().position(|c| c.get("id").and_then(|i| i.as_str()) == Some(id.as_str())) {
            rows[pos] = row.clone();
        } else {
            rows.push(row.clone());
        }
        let mut next = current.clone();
        next["connections"] = Value::Array(rows);
        Ok((next, row))
    })
    .map(|(reg, row)| {
        let mut out = Map::new();
        out.insert("registry".into(), public_registry(&reg));
        out.insert("connection".into(), public_registry(&json!({"connections": [row]}))["connections"][0].clone());
        Value::Object(out)
    })
}

/// Merge a save payload into the stored row (edit) or build a new row (create).
fn merge_connection_input(
    incoming: &Map<String, Value>,
    existing: Option<&Value>,
    _registry: &Value,
) -> StoreResult<Value> {
    let existing_obj = existing.and_then(|e| e.as_object());
    let base: Map<String, Value> = existing_obj.cloned().unwrap_or_default();
    let mut merged = Map::new();
    for (k, v) in &base {
        // SERVER_FIELDS on an edit keep the stored row's.
        if SERVER_FIELDS.contains(&k.as_str()) {
            merged.insert(k.clone(), v.clone());
        }
    }
    // kind: incoming wins when present; else stored; else remote
    let kind = incoming
        .get("kind")
        .map(|k| js_str(k))
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| base.get("kind").map(|k| js_str(k)).filter(|k| !k.is_empty()).unwrap_or_else(|| "remote".to_string()));
    merged.insert("kind".into(), Value::String(kind.clone()));
    // label
    let label_incoming = incoming.get("label").map(|l| js_str(l).trim().to_string()).filter(|l| !l.is_empty());
    let label = match (&label_incoming, existing.is_some()) {
        (Some(l), _) => l.clone(),
        (None, true) => base.get("label").map(|l| js_str(l)).unwrap_or_default(),
        (None, false) => return Err(StoreError::Refused("Connection needs a label.".into())),
    };
    merged.insert("label".into(), Value::String(label.chars().take(LABEL_MAX).collect()));
    // id: incoming names an edit target; new rows get a fresh id
    let id = incoming
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| base.get("id").and_then(|i| i.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();
    // url (not for local/ssh)
    if kind != "local" && kind != "ssh" {
        let url = incoming
            .get("url")
            .cloned()
            .or_else(|| base.get("url").cloned())
            .unwrap_or(Value::Null);
        merged.insert("url".into(), Value::String(normalize_remote_base_url(&url)?));
    } else if kind == "local" {
        merged.insert("url".into(), Value::String("local".into()));
    }
    // authMode
    let token_candidate = incoming.get("token").cloned().or_else(|| base.get("token").cloned());
    let token_text = plain(token_candidate.as_ref());
    let auth_mode = stored_auth_mode(&kind, incoming.get("authMode").unwrap_or(base.get("authMode").unwrap_or(&Value::Null)), &token_text);
    merged.insert("authMode".into(), Value::String(auth_mode));
    // token: a redacted preview keeps the stored one
    if let Some(t) = incoming.get("token") {
        let text = match t {
            Value::String(s) => s.clone(),
            Value::Object(o) => plain(Some(&Value::Object(o.clone()))),
            _ => String::new(),
        };
        if !text.trim().is_empty() && !is_masked_preview(&text) {
            merged.insert("token".into(), envelope(text.trim()));
        } else if let Some(stored) = base.get("token") {
            merged.insert("token".into(), stored.clone());
        }
    } else if let Some(stored) = base.get("token") {
        merged.insert("token".into(), stored.clone());
    }
    // headers
    if let Some(Value::Object(raw_headers)) = incoming.get("headers") {
        let mut headers = Map::new();
        let stored_headers = base.get("headers").and_then(|h| h.as_object());
        for (name, value) in raw_headers {
            let key = name.trim();
            if key.is_empty() || !header_name_ok(key) || FORBIDDEN_HEADERS.contains(&key.to_ascii_lowercase().as_str()) {
                continue;
            }
            match value {
                Value::String(s) if !s.trim().is_empty() => {
                    headers.insert(key.to_string(), envelope(&sanitize_header_value(s.trim())));
                }
                Value::Null => {
                    if let Some(stored) = stored_headers.and_then(|h| h.get(key)) {
                        headers.insert(key.to_string(), stored.clone());
                    }
                }
                Value::Object(_) => {
                    headers.insert(key.to_string(), value.clone());
                }
                _ => {}
            }
        }
        // names missing from the payload are cleared (edit) or absent (create)
        if !headers.is_empty() {
            merged.insert("headers".into(), Value::Object(headers));
        }
    } else if let Some(stored) = base.get("headers") {
        merged.insert("headers".into(), stored.clone());
    }
    // SSH fields
    if kind == "ssh" {
        for field in ["host", "user", "keyPath", "remoteulnclawPath", "remoteProfile"] {
            let v = incoming.get(field).map(|x| js_str(x).trim().to_string()).filter(|x| !x.is_empty());
            match v {
                Some(text) => {
                    merged.insert(field.into(), Value::String(text));
                },
                None => {
                    if let Some(stored) = base.get(field) {
                        merged.insert(field.into(), stored.clone());
                    }
                },
            }
        }
        let port = incoming.get("port").and_then(|p| p.as_i64()).or_else(|| base.get("port").and_then(|p| p.as_i64()));
        if let Some(p) = port {
            merged.insert("port".into(), json!(p));
        }
        if merged.get("host").and_then(|h| h.as_str()).map(|h| h.is_empty()).unwrap_or(true) {
            return Err(StoreError::Refused("SSH host is required.".into()));
        }
    }
    let _ = id;
    // Final assembly through the row normalizer (id assignment lives there)
    let mut row_input = merged;
    if !id.is_empty() {
        row_input.insert("id".into(), Value::String(id.clone()));
    }
    if !row_input.contains_key("id") {
        let label_value = row_input.get("label").cloned().unwrap_or(Value::Null);
        let taken: Vec<String> = rows_of(_registry).iter().filter_map(|c| c.get("id").and_then(|i| i.as_str()).map(|s| s.to_string())).collect();
        row_input.insert("id".into(), Value::String(connection_id_for_label(&label_value, &taken)));
    }
    normalize_connection(Value::Object(row_input)).map_err(StoreError::Refused)
}

fn is_masked_preview(text: &str) -> bool {
    text.starts_with("«redacted") || text == "***" || (text.len() == 11 && text.as_bytes().get(4..7) == Some(b"..."))
}

/// `removeConnection`.
pub fn remove_connection(id: &str) -> StoreResult<Value> {
    let id = id.trim();
    if id.is_empty() {
        return Err(StoreError::Refused("Connection id is required.".into()));
    }
    mutate(|current| {
        let rows = rows_of(current);
        if !rows.iter().any(|c| c.get("id").and_then(|i| i.as_str()) == Some(id)) {
            return Err(StoreError::NoSuch(format!("No connection with id \"{id}\".")));
        }
        let kept: Vec<Value> = rows.into_iter().filter(|c| c.get("id").and_then(|i| i.as_str()) != Some(id)).collect();
        let mut next = current.clone();
        next["connections"] = Value::Array(kept);
        // A removed primary/lastUsed falls back to the local entry.
        if next.get("primary").and_then(|p| p.as_str()) == Some(id) {
            next["primary"] = Value::String(LOCAL_CONNECTION_ID.into());
        }
        if next.get("lastUsed").and_then(|p| p.as_str()) == Some(id) {
            next["lastUsed"] = Value::String(LOCAL_CONNECTION_ID.into());
        }
        Ok((next, Value::Null))
    })
    .map(|(reg, _)| public_registry(&reg))
}

/// `setLaunchMode`.
pub fn set_launch_mode(mode: &str) -> StoreResult<Value> {
    let mode = mode.trim();
    if mode.is_empty() {
        return Err(StoreError::Refused("Launch mode is required.".into()));
    }
    mutate(|current| {
        let mut next = current.clone();
        next["launchMode"] = Value::String(mode.to_string());
        Ok((next, Value::Null))
    })
    .map(|(reg, _)| public_registry(&reg))
}

/// `setLastUsed`.
pub fn set_last_used(id: &str) -> StoreResult<Value> {
    let id = id.trim();
    if id.is_empty() {
        return Err(StoreError::Refused("Connection id is required.".into()));
    }
    mutate(|current| {
        let rows = rows_of(current);
        if !rows.iter().any(|c| c.get("id").and_then(|i| i.as_str()) == Some(id)) {
            return Err(StoreError::NoSuch(format!("No connection with id \"{id}\".")));
        }
        let mut next = current.clone();
        next["lastUsed"] = Value::String(id.to_string());
        Ok((next, Value::Null))
    })
    .map(|(reg, _)| public_registry(&reg))
}

/// `setPrimary`.
pub fn set_primary(id: &str) -> StoreResult<Value> {
    let id = id.trim();
    if id.is_empty() {
        return Err(StoreError::Refused("Connection id is required.".into()));
    }
    mutate(|current| {
        let rows = rows_of(current);
        if !rows.iter().any(|c| c.get("id").and_then(|i| i.as_str()) == Some(id)) {
            return Err(StoreError::NoSuch(format!("No connection with id \"{id}\".")));
        }
        let mut next = current.clone();
        next["primary"] = Value::String(id.to_string());
        Ok((next, Value::Null))
    })
    .map(|(reg, _)| public_registry(&reg))
}

// ---------------------------------------------------------------------------
// Probe (POST /{id}/test): TCP+HTTP reachability of the saved target.
// ---------------------------------------------------------------------------

/// `probeConnection`: dial the saved target and report reachability. Only
/// local/remote kinds are probed here; ssh/cloud report unreachable-not-probed.
pub async fn probe_connection(id: &str) -> StoreResult<Value> {
    let row = find_connection(id)?.ok_or_else(|| StoreError::NoSuch(format!("No connection with id \"{id}\".")))?;
    let kind = js_str(row.get("kind").unwrap_or(&Value::Null));
    let url = js_str(row.get("url").unwrap_or(&Value::Null));
    let local = kind == "local" || id == LOCAL_CONNECTION_ID;
    let target = if local {
        // The machine's own gateway: probe the serving gateway's own port.
        "http://127.0.0.1:8642".to_string()
    } else {
        url.clone()
    };
    let mut headers = Vec::new();
    let token = plain(row.get("token"));
    if !token.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    let started = std::time::Instant::now();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| StoreError::Busy(e.to_string()))?;
    let endpoint = format!("{}/api/health", target.trim_end_matches('/'));
    let result = client.get(&endpoint).headers(reqwest::header::HeaderMap::from_iter(headers.iter().map(|(k, v)| {
        (reqwest::header::HeaderName::from_lowercase(k.to_lowercase().as_bytes()).unwrap(), reqwest::header::HeaderValue::from_str(v).unwrap())
    }))).send().await;
    match result {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let ok = status.is_success();
            let mut out = json!({
                "ok": ok,
                "reachable": ok || status.as_u16() == 401,
                "status": status.as_u16(),
                "latencyMs": started.elapsed().as_millis() as u64,
            });
            if !body.is_empty() {
                if let Ok(parsed) = serde_json::from_str::<Value>(&body) {
                    out["body"] = parsed;
                }
            }
            Ok(out)
        }
        Err(e) => Ok(json!({
            "ok": false,
            "reachable": false,
            "error": e.to_string(),
            "latencyMs": started.elapsed().as_millis() as u64,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn js_string_coercion_matches_typescript() {
        assert_eq!(js_string(&Value::Null), "null");
        assert_eq!(js_string(&json!(true)), "true");
        assert_eq!(js_string(&json!(false)), "false");
        assert_eq!(js_string(&json!(42)), "42");
        assert_eq!(js_string(&json!(1.5)), "1.5");
        assert_eq!(js_string(&json!(1.0)), "1");
        assert_eq!(js_string(&json!("txt")), "txt");
        assert_eq!(js_string(&json!({"a": 1})), "[object Object]");
        assert_eq!(js_string(&json!(["a", null, "b"])), "a,,b");
        assert_eq!(js_str(&json!("")), "");
        assert_eq!(js_str(&Value::Null), "");
        assert_eq!(js_str(&json!(0)), "");
        assert_eq!(js_str(&json!("x")), "x");
    }

    #[test]
    fn label_helpers() {
        assert_eq!(label_slug(&json!("My Gateway!")), "my-gateway");
        assert_eq!(label_slug(&json!("___")), "connection");
        let taken = vec!["work".to_string()];
        assert_eq!(connection_id_for_label(&json!("Work"), &taken), "work-2");
        assert_eq!(connection_id_for_label(&json!("local"), &[]), "local-2");
        assert_eq!(unique_label(&json!("dev"), &["dev".into()]), "dev 2");
        assert_eq!(unique_label(&json!("fresh"), &["dev".into()]), "fresh");
    }

    #[test]
    fn base_url_normalization() {
        assert_eq!(normalize_remote_base_url(&json!("example.com")).unwrap(), "http://example.com");
        assert_eq!(normalize_remote_base_url(&json!("https://Example.COM/path///")).unwrap(), "https://Example.COM/path");
        assert_eq!(normalize_remote_base_url(&json!("http://h:8080/x?q=1#f")).unwrap(), "http://h:8080/x");
        assert!(normalize_remote_base_url(&json!("ftp://x")).is_err());
        assert!(normalize_remote_base_url(&json!("")).is_err());
    }

    #[test]
    fn public_registry_never_leaks_secrets() {
        let reg = json!({
            "version": 2, "primary": "local", "launchMode": "lastUsed", "lastUsed": "local",
            "connections": [{
                "id": "c1", "label": "Work", "kind": "remote",
                "url": "https://g.example.com", "authMode": "token",
                "token": {"encoding": "plain", "value": "sk-secret-123456"},
                "headers": {"X-Trace": {"encoding": "plain", "value": "v"}}
            }],
            "quarantined": [{"reason": "bad url", "entry": {"label": "oops"}}]
        });
        let public = public_registry(&reg);
        let text = public.to_string();
        assert!(!text.contains("sk-secret"), "token leaked: {text}");
        assert!(!text.contains("X-Trace") || text.contains("headerNames"), "header values leaked");
        let row = &public["connections"][0];
        assert_eq!(row["tokenSet"], true);
        assert_eq!(row["tokenPreview"], "...123456");
        assert_eq!(row["headerNames"], json!(["X-Trace"]));
        assert_eq!(public["quarantined"][0]["label"], "oops");
        assert_eq!(public["secureTokenStorage"], true);
    }

    #[test]
    fn normalize_assigns_ids_and_quarantines_bad_rows() {
        let doc = json!({
            "connections": [
                {"label": "Alpha", "kind": "remote", "url": "alpha.example.com"},
                {"label": "", "kind": "remote", "url": ""}
            ]
        });
        let reg = normalize_registry(Some(&doc));
        assert_eq!(reg["connections"][0]["id"], "alpha");
        assert_eq!(reg["connections"][0]["url"], "http://alpha.example.com");
        assert_eq!(reg["quarantined"].as_array().unwrap().len(), 1);
        assert_eq!(reg["version"], 2);
    }

    #[test]
    fn masked_preview_keeps_stored_token() {
        assert!(is_masked_preview("«redacted:abc»"));
        assert!(is_masked_preview("***"));
        assert!(is_masked_preview("sk-1...cdef"));
        assert!(!is_masked_preview("sk-1234567890abcdef"));
    }
}
