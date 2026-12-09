//! Server-side RFC 8252 sign-in to an oauth-mode saved gateway (hermes
//! `gateway_connections_oauth` parity), and SSH reach answers.
//!
//! Lean port: PKCE flights live in memory (a restart drops pending sign-ins,
//! same as hermes), tokens persist in `ULNCLAW_HOME/gateway-tokens.json`
//! keyed by connection id. No SSH transport ships in this build: the ssh
//! routes answer 502 `no-ssh-transport` rather than pretending.

use serde::Serialize;
use serde_json::{json, Value};

use crate::gateway_connections::{find_connection, StoreError};

pub const CALLBACK_PATH: &str = "/webapp/gateway-connections/oauth/callback";
/// The remote keeps a pending native authorization this long.
pub const LOGIN_TTL_S: u64 = 600;
/// Refresh this early (the server's cookie floor).
pub const REFRESH_SKEW_S: u64 = 60;
const _MAX_FLIGHTS: usize = 64;

#[derive(Debug, Clone)]
pub struct Flight {
    connection_id: String,
    base_url: String,
    verifier: String,
    redirect_uri: String,
    authorize_url: String,
    state: String,
    expires_at: f64,
}

/// View of a flight handed to the browser-launching layer.
#[derive(Debug, Clone, Serialize)]
pub struct FlightView {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub expires_at: f64,
}

#[derive(Debug)]
pub enum OAuthError {
    /// The message is safe to show.
    SignIn(String),
    /// The user must sign in again.
    NotSignedIn(String),
    Store(StoreError),
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthError::SignIn(m) => write!(f, "{}", m),
            OAuthError::NotSignedIn(m) => write!(f, "{}", m),
            OAuthError::Store(e) => write!(f, "{}", e),
        }
    }
}

impl From<StoreError> for OAuthError {
    fn from(e: StoreError) -> Self {
        OAuthError::Store(e)
    }
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn b64url(raw: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

fn random_token(n: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut buf);
    b64url(&buf)
}

/// Random PKCE pair (RFC 7636): `(verifier, challenge)`.
pub fn generate_pkce_pair() -> (String, String) {
    use sha2::{Digest, Sha256};
    let verifier = random_token(32);
    let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn endpoint(base_url: &str, path: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), path)
}

fn authorize_url(base_url: &str, challenge: &str, redirect_uri: &str, state: &str, provider: &str) -> String {
    let mut url = endpoint(base_url, "/auth/native/authorize");
    let mut params = vec![
        ("response_type", "code".to_string()),
        ("code_challenge", challenge.to_string()),
        ("code_challenge_method", "S256".to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("state", state.to_string()),
    ];
    if !provider.is_empty() {
        params.push(("provider", provider.to_string()));
    }
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    url.push('?');
    url.push_str(&query);
    url
}

/// `parse_token_response` — the shape `/auth/native/*` answers, with the
/// camelCase keys the store uses.
pub fn parse_token_response(body: &Value) -> Result<Value, String> {
    let access = body
        .get("access_token")
        .or_else(|| body.get("accessToken"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let refresh = body
        .get("refresh_token")
        .or_else(|| body.get("refreshToken"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if access.is_empty() || refresh.is_empty() {
        return Err("The sign-in response did not include tokens.".to_string());
    }
    let provider = body.get("provider").and_then(Value::as_str).unwrap_or("");
    let user_id = body
        .get("user_id")
        .or_else(|| body.get("userId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let expires_at = body
        .get("expires_at")
        .or_else(|| body.get("expiresAt"))
        .and_then(Value::as_f64)
        .unwrap_or_else(|| now() + 3600.0);
    Ok(json!({
        "accessToken": access,
        "refreshToken": refresh,
        "provider": provider,
        "userId": user_id,
        "expiresAt": expires_at,
    }))
}

fn token_needs_refresh(tokens: &Value, now_ts: Option<f64>) -> bool {
    let exp = tokens.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
    exp <= now_ts.unwrap_or_else(now) + REFRESH_SKEW_S as f64
}

/// A loopback redirect address for the serving port.
pub fn loopback_redirect_uri(host: &str, port: u16) -> String {
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    format!("http://{}:{}/webapp/gateway-connections/oauth/callback", host, port)
}

// ── Token store ──────────────────────────────────────────────────────────────

fn tokens_path() -> std::path::PathBuf {
    crate::config::ulnclaw_home().join("gateway-tokens.json")
}

pub fn read_tokens(connection_id: &str) -> Value {
    let path = tokens_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Value::Null;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return Value::Null;
    };
    doc.get(connection_id).cloned().unwrap_or(Value::Null)
}

pub fn write_tokens(connection_id: &str, tokens: Option<&Value>) -> Result<(), StoreError> {
    let path = tokens_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut doc: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    if !doc.is_object() {
        doc = json!({});
    }
    let obj = doc.as_object_mut().unwrap();
    match tokens {
        Some(t) => {
            obj.insert(connection_id.to_string(), t.clone());
        }
        None => {
            obj.remove(connection_id);
        }
    }
    let text = serde_json::to_string_pretty(&doc).map_err(|e| StoreError::Refused(e.to_string()))?;
    std::fs::write(&path, text)?;
    Ok(())
}

// ── Flights ──────────────────────────────────────────────────────────────────

#[derive(Default)]
struct FlightState {
    map: std::collections::HashMap<String, Flight>,   // by state
    by_conn: std::collections::HashMap<String, String>, // connection_id -> state
}

static FLIGHTS: std::sync::Mutex<Option<FlightState>> = std::sync::Mutex::new(None);

fn flights_lock() -> std::sync::MutexGuard<'static, Option<FlightState>> {
    FLIGHTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn gc_flights_locked(state: &mut FlightState, now_ts: f64) {
    let expired: Vec<String> = state
        .map
        .iter()
        .filter(|(_, f)| f.expires_at <= now_ts)
        .map(|(s, _)| s.clone())
        .collect();
    for s in expired {
        if let Some(f) = state.map.remove(&s) {
            state.by_conn.remove(&f.connection_id);
        }
    }
}

fn connection_snapshot(connection_id: &str) -> Result<(String, String), OAuthError> {
    let entry = find_connection(connection_id)?.ok_or_else(|| {
        OAuthError::Store(StoreError::NoSuch(format!(
            "No connection with id \"{}\".",
            connection_id
        )))
    })?;
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    let auth_mode = entry.get("authMode").and_then(Value::as_str).unwrap_or("");
    let label = entry.get("label").and_then(Value::as_str).unwrap_or(connection_id);
    if kind != "remote" && kind != "cloud" {
        return Err(OAuthError::Store(StoreError::Refused(format!(
            "\"{}\" does not sign in with OAuth.",
            label
        ))));
    }
    if auth_mode != "oauth" {
        return Err(OAuthError::Store(StoreError::Refused(format!(
            "\"{}\" does not sign in with OAuth.",
            label
        ))));
    }
    let base_url = entry
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    Ok((base_url, label.to_string()))
}

/// `POST /api/gateway-connections/{id}/oauth/start` — mint a PKCE pair for
/// this connection and hand back the remote's authorize URL.
pub fn start_sign_in(connection_id: &str, bound_host: &str, bound_port: u16, provider: &str) -> Result<Value, OAuthError> {
    let (base_url, _label) = connection_snapshot(connection_id)?;
    if base_url.is_empty() {
        return Err(OAuthError::SignIn("This connection has no gateway URL.".to_string()));
    }
    let (verifier, challenge) = generate_pkce_pair();
    let state = random_token(16);
    let redirect_uri = loopback_redirect_uri(bound_host, bound_port);
    let authorize_url = authorize_url(&base_url, &challenge, &redirect_uri, &state, provider);
    let mut guard = flights_lock();
    let st = guard.get_or_insert_with(FlightState::default);
    gc_flights_locked(st, now());
    // One in-flight sign-in per connection: a new start replaces the old.
    if let Some(old_state) = st.by_conn.get(connection_id).cloned() {
        st.map.remove(&old_state);
        st.by_conn.remove(connection_id);
    }
    if st.map.len() >= _MAX_FLIGHTS {
        return Err(OAuthError::SignIn("Too many pending sign-ins; try again shortly.".to_string()));
    }
    st.map.insert(
        state.clone(),
        Flight {
            connection_id: connection_id.to_string(),
            base_url: base_url.clone(),
            verifier,
            redirect_uri: redirect_uri.clone(),
            authorize_url: authorize_url.clone(),
            state: state.clone(),
            expires_at: now() + LOGIN_TTL_S as f64,
        },
    );
    st.by_conn.insert(connection_id.to_string(), state);
    Ok(json!({
        "authorizeUrl": authorize_url,
        "redirectUri": redirect_uri,
        "expiresAt": now() + LOGIN_TTL_S as f64,
    }))
}

pub fn pending_sign_in(connection_id: &str) -> bool {
    let mut guard = flights_lock();
    let Some(st) = guard.as_mut() else {
        return false;
    };
    gc_flights_locked(st, now());
    st.by_conn.contains_key(connection_id)
}

pub fn cancel_sign_in(connection_id: &str) {
    let mut guard = flights_lock();
    let Some(st) = guard.as_mut() else {
        return;
    };
    if let Some(state) = st.by_conn.remove(connection_id) {
        st.map.remove(&state);
    }
}

/// `POST .../oauth/complete {url}` — finish from a pasted redirect address.
pub fn complete_from_url(callback_url: &str, connection_id: &str) -> Result<Value, OAuthError> {
    let parsed = url::Url::parse(callback_url).map_err(|_| {
        OAuthError::SignIn("That does not look like the redirect address.".to_string())
    })?;
    let mut code = String::new();
    let mut state = String::new();
    let mut error = String::new();
    let mut error_description = String::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = v.into_owned(),
            "state" => state = v.into_owned(),
            "error" => error = v.into_owned(),
            "error_description" => error_description = v.into_owned(),
            _ => {}
        }
    }
    complete_sign_in(&code, &state, &error, &error_description, Some(connection_id), None)
}

/// Redeem the loopback redirect's query against the pending flight.
pub fn complete_sign_in(
    code: &str,
    state: &str,
    error: &str,
    error_description: &str,
    bind_connection: Option<&str>,
    remote_status: Option<&Value>,
) -> Result<Value, OAuthError> {
    let _ = remote_status;
    if !error.is_empty() {
        return Err(OAuthError::SignIn(format!(
            "The sign-in was refused{}{}",
            if error_description.is_empty() { ": " } else { ": " },
            if error_description.is_empty() { error } else { error_description }
        )));
    }
    if code.is_empty() || state.is_empty() {
        return Err(OAuthError::SignIn(
            "The redirect address did not include a code and state.".to_string(),
        ));
    }
    let flight = {
        let mut guard = flights_lock();
        let st = guard.as_mut().ok_or_else(|| OAuthError::SignIn("That sign-in link has expired; start again.".to_string()))?;
        gc_flights_locked(st, now());
        // The flight is matched to this connection before its code is redeemed
        // (a mismatch is a 400 that leaves the other connection's flight usable).
        if let Some(bind) = bind_connection {
            let matches = st.map.get(state).map(|f| f.connection_id == bind).unwrap_or(false);
            if !matches {
                return Err(OAuthError::Store(StoreError::Refused(
                    "That redirect belongs to a different connection; start the sign-in again.".to_string(),
                )));
            }
        }
        st.map.remove(state).ok_or_else(|| OAuthError::SignIn("That sign-in link has expired; start again.".to_string()))?
    };
    // remove by_conn index
    {
        let mut guard = flights_lock();
        if let Some(st) = guard.as_mut() {
            st.by_conn.remove(&flight.connection_id);
        }
    }
    let redeem_body = json!({
        "code": code,
        "code_verifier": flight.verifier,
        "redirect_uri": flight.redirect_uri,
    });
    let redeem_url = endpoint(&flight.base_url, "/auth/native/token");
    let response = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| OAuthError::SignIn(format!("Could not reach {}: {}", flight.base_url, e)))?
        .post(redeem_url)
        .json(&redeem_body)
        .send()
        .map_err(|e| OAuthError::SignIn(format!("Could not reach {}: {}", flight.base_url, e)))?;
    if response.status().as_u16() == 401 {
        return Err(OAuthError::NotSignedIn(
            "The gateway ended this sign-in; sign in again.".to_string(),
        ));
    }
    if !response.status().is_success() {
        return Err(OAuthError::SignIn(format!(
            "{} could not complete the sign-in ({}).",
            flight.base_url,
            response.status().as_u16()
        )));
    }
    let body: Value = response.json().unwrap_or(Value::Null);
    let mut tokens = parse_token_response(&body).map_err(OAuthError::SignIn)?;
    // The entry may have been edited or removed while the browser was away: a
    // sign-in for the old address must not land on the new one.
    let (current_base, _) = connection_snapshot(&flight.connection_id)?;
    if current_base != flight.base_url {
        return Err(OAuthError::SignIn(
            "The connection changed while signing in; sign in again.".to_string(),
        ));
    }
    if let Some(obj) = tokens.as_object_mut() {
        obj.insert("baseUrl".to_string(), Value::String(flight.base_url.clone()));
    }
    write_tokens(&flight.connection_id, Some(&tokens))?;
    Ok(json!({ "signedIn": true }))
}

pub fn sign_out(connection_id: &str) -> Result<(), OAuthError> {
    cancel_sign_in(connection_id);
    write_tokens(connection_id, None)?;
    Ok(())
}

/// `{signedIn, provider, userId, expiresAt, pending}` — never a token.
pub fn sign_in_status(connection_id: &str) -> Result<Value, OAuthError> {
    let _ = connection_snapshot(connection_id)?;
    let tokens = read_tokens(connection_id);
    let signed_in = tokens.get("accessToken").and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false);
    Ok(json!({
        "signedIn": signed_in,
        "provider": tokens.get("provider").and_then(Value::as_str).unwrap_or(""),
        "userId": tokens.get("userId").and_then(Value::as_str).unwrap_or(""),
        "expiresAt": tokens.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0),
        "pending": pending_sign_in(connection_id),
    }))
}

/// Refresh-when-needed access token for dialing the connection (hermes
/// `ensure_access_token`): a 401 on refresh drops the sign-in, any other
/// failure keeps it.
pub fn ensure_access_token(connection_id: &str, rejected_token: &str) -> Result<String, OAuthError> {
    let (base_url, _) = connection_snapshot(connection_id)?;
    let tokens = read_tokens(connection_id);
    if tokens.is_null() {
        return Err(OAuthError::NotSignedIn("Sign in to this gateway first.".to_string()));
    }
    let access = tokens.get("accessToken").and_then(Value::as_str).unwrap_or("");
    let forced = !rejected_token.is_empty() && rejected_token == access;
    if !forced && !token_needs_refresh(&tokens, None) {
        return Ok(access.to_string());
    }
    let refresh = tokens.get("refreshToken").and_then(Value::as_str).unwrap_or("");
    if refresh.is_empty() {
        write_tokens(connection_id, None)?;
        return Err(OAuthError::NotSignedIn(
            "The sign-in expired; sign in again.".to_string(),
        ));
    }
    let refresh_body = json!({
        "refresh_token": refresh,
        "provider": tokens.get("provider").and_then(Value::as_str).unwrap_or(""),
    });
    let refresh_url = endpoint(&base_url, "/auth/native/refresh");
    let response = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| OAuthError::SignIn(format!("Could not reach {} to renew the sign-in: {}", base_url, e)))?
        .post(refresh_url)
        .json(&refresh_body)
        .send()
        .map_err(|e| OAuthError::SignIn(format!("Could not reach {} to renew the sign-in: {}", base_url, e)))?;
    if response.status().as_u16() == 401 {
        write_tokens(connection_id, None)?;
        return Err(OAuthError::NotSignedIn(
            "The gateway ended this sign-in; sign in again.".to_string(),
        ));
    }
    if !response.status().is_success() {
        return Err(OAuthError::SignIn(format!(
            "{} could not renew the sign-in ({}).",
            base_url,
            response.status().as_u16()
        )));
    }
    let body: Value = response.json().unwrap_or(Value::Null);
    let mut rotated = parse_token_response(&body).map_err(OAuthError::SignIn)?;
    if let Some(obj) = rotated.as_object_mut() {
        obj.insert("baseUrl".to_string(), Value::String(base_url.clone()));
    }
    write_tokens(connection_id, Some(&rotated))?;
    Ok(rotated.get("accessToken").and_then(Value::as_str).unwrap_or("").to_string())
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ── SSH reach ────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct SshReachError {
    pub message: String,
    pub kind: String,
}

impl std::fmt::Display for SshReachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

pub fn tunnel_status(_connection_id: &str) -> Result<Option<Value>, SshReachError> {
    // No SSH transport in this build.
    Ok(None)
}

pub fn ensure_tunnel(_connection_id: &str) -> Result<Value, SshReachError> {
    Err(SshReachError {
        message: "This build has no SSH transport; use a direct URL or a local port-forward.".to_string(),
        kind: "no-ssh-transport".to_string(),
    })
}

pub fn disconnect(_connection_id: &str) -> Result<bool, SshReachError> {
    Ok(false)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_pair_roundtrip() {
        let (verifier, challenge) = generate_pkce_pair();
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(verifier.as_bytes());
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        assert_eq!(challenge, expected);
        assert!(verifier.len() >= 43);
    }

    #[test]
    fn token_response_parses_camel_and_snake() {
        let camel = parse_token_response(&json!({
            "accessToken": "a", "refreshToken": "r", "provider": "p", "userId": "u", "expiresAt": 123.0
        }))
        .unwrap();
        assert_eq!(camel["accessToken"], "a");
        let snake = parse_token_response(&json!({
            "access_token": "a2", "refresh_token": "r2"
        }))
        .unwrap();
        assert_eq!(snake["refreshToken"], "r2");
        assert!(parse_token_response(&json!({"accessToken": "only"})).is_err());
    }

    #[test]
    fn refresh_needed_near_expiry() {
        let t = now();
        assert!(!token_needs_refresh(&json!({"expiresAt": t + 3600.0}), Some(t)));
        assert!(token_needs_refresh(&json!({"expiresAt": t + 30.0}), Some(t)));
    }

    #[test]
    fn redirect_uri_defaults_loopback() {
        assert_eq!(
            loopback_redirect_uri("", 8420),
            "http://127.0.0.1:8420/webapp/gateway-connections/oauth/callback"
        );
        assert!(loopback_redirect_uri("127.0.0.1", 8420).starts_with("http://127.0.0.1:8420/"));
    }
}
