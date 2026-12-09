//! `ulnclaw peer` — bot-to-bot DMs across machines/gateways
//! (hermes `hermes_cli/subcommands/peer.py` parity).
//!
//! A *peer* is another gateway running the `api_server` platform; its stock
//! API is the transport (no new server surface). `dm` resolves the remote
//! canonical "Bot Chat" session (creating it when missing) and runs ONE
//! synchronous turn. `run`/`status`/`stop` do the same turn through the
//! async Runs API. Peer labels/URLs live in config.toml (`bot_peers`); the
//! key lives in `~/.ulnclaw/.env` as `ULNCLAW_PEER_<NAME>_KEY`.
//! `<peer>/<profile>` targets the `/p/<profile>/` mirror.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::time::Duration;

pub const BOT_CHAT_TITLE: &str = "Bot Chat";
pub const DEFAULT_PROFILE_HANDLE: &str = "hermes";
const UNKNOWN_PROFILE_CODE: &str = "profile_unknown";
const UNKNOWN_PROFILE_ERROR: &str = "Unknown or unconfigured profile";

/// One synchronous agent turn can legitimately take minutes.
const DM_TIMEOUT_S: u64 = 600;
const LIST_TIMEOUT_S: u64 = 30;

// ── registry (config.toml [bot_peers]) ─────────────────────────────────────

fn config_path() -> std::path::PathBuf {
    crate::config_cmd::config_path()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Peer {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Load the `[bot_peers]` table from config.toml.
pub fn load_peers() -> BTreeMap<String, Peer> {
    let path = config_path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let value: toml::Value = text.parse().unwrap_or_else(|_| toml::Value::Table(toml::Table::new()));
    let mut out = BTreeMap::new();
    if let Some(peers) = value.get("bot_peers").and_then(|v| v.as_table()) {
        for (name, entry) in peers {
            if let Ok(p) = entry.clone().try_into::<Peer>() {
                out.insert(name.clone(), p);
            }
        }
    }
    out
}

/// Persist the `[bot_peers]` table back into config.toml (preserving other keys).
pub fn save_peers(peers: &BTreeMap<String, Peer>) -> Result<(), String> {
    let path = config_path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut value: toml::Value = text.parse().unwrap_or_else(|_| toml::Value::Table(toml::Table::new()));
    let mut table = toml::Table::new();
    for (name, peer) in peers {
        let mut entry = toml::Table::new();
        entry.insert("url".into(), toml::Value::String(peer.url.clone()));
        if let Some(note) = &peer.note {
            entry.insert("note".into(), toml::Value::String(note.clone()));
        }
        table.insert(name.clone(), toml::Value::Table(entry));
    }
    if let Some(root) = value.as_table_mut() {
        root.insert("bot_peers".into(), toml::Value::Table(table));
    }
    std::fs::write(&path, value.to_string()).map_err(|e| e.to_string())
}

fn peer_key_env(name: &str) -> String {
    format!("ULNCLAW_PEER_{}_KEY", name.to_uppercase().replace('-', "_"))
}

/// The peer's API key: `.env` file lookup (the secret store), raw env fallback.
fn peer_secret(name: &str) -> String {
    let env_name = peer_key_env(name);
    let env_file = crate::config::ulnclaw_home().join(".env");
    let from_file = crate::config::load_env_file(&env_file)
        .get(&env_name)
        .cloned()
        .unwrap_or_default();
    if !from_file.trim().is_empty() {
        return from_file.trim().to_string();
    }
    std::env::var(&env_name)
        .unwrap_or_default()
        .trim()
        .to_string()
}

// ── HTTP ───────────────────────────────────────────────────────────────────

/// One peer request. Bearer-authenticated; a redirect to a different origin
/// must not carry the Authorization header with it (reqwest strips
/// sensitive headers on cross-origin redirects by default).
fn request(
    url: &str,
    key: &str,
    method: &str,
    body: Option<&Value>,
    timeout: u64,
    headers: &[(&str, &str)],
) -> Result<Value, PeerError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .build()
        .map_err(|e| PeerError::Transport(e.to_string()))?;
    let mut req = client.request(
        method.parse().unwrap_or(reqwest::Method::GET),
        url,
    );
    req = req.header("Authorization", format!("Bearer {key}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", "ulnclaw-peer-dm");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req.send().map_err(|e| PeerError::Transport(e.to_string()))?;
    let status = resp.status();
    let payload = resp
        .text()
        .map_err(|e| PeerError::Transport(e.to_string()))?;
    let parsed: Value = serde_json::from_str(&payload)
        .map_err(|_| PeerError::Malformed(payload.chars().take(200).collect()))?;
    if !parsed.is_object() {
        return Err(PeerError::Malformed("non-object JSON response".into()));
    }
    if !status.is_success() {
        return Err(PeerError::Http(status.as_u16(), parsed));
    }
    Ok(parsed)
}

#[derive(Debug)]
enum PeerError {
    Transport(String),
    Http(u16, Value),
    Malformed(String),
}

impl PeerError {
    fn detail(&self) -> String {
        match self {
            PeerError::Transport(e) => sanitize(e),
            PeerError::Http(code, body) => {
                let fallback = sanitize(&body.to_string());
                let msg = body
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or(fallback);
                format!("HTTP {code}: {}", sanitize(&msg))
            }
            PeerError::Malformed(p) => format!("malformed response: {}", sanitize(p)),
        }
    }
}

/// The peer's own "no such profile" verdict: the 404 its /p/<profile>/
/// prefix middleware returns before any handler runs.
fn peer_lacks_profile(err: &PeerError) -> bool {
    match err {
        PeerError::Http(404, body) => {
            if let Some(code) = body.get("code").and_then(Value::as_str) {
                return code == UNKNOWN_PROFILE_CODE;
            }
            body.get("error").and_then(Value::as_str) == Some(UNKNOWN_PROFILE_ERROR)
        }
        _ => false,
    }
}

fn base_url(peer: &Peer, profile: Option<&str>) -> String {
    let url = peer.url.trim_end_matches('/');
    match profile {
        Some(p) => format!("{}/p/{}", url, urlencode(p)),
        None => url.to_string(),
    }
}

/// The mirror a target addresses. Bot Mode shows a peer's default profile as
/// @hermes; an upgraded peer aliases `/p/hermes` to its default itself. The
/// client never reroutes on its own: an ambiguous answer becomes an error
/// naming the explicit `<peer>/default` address instead.
fn resolve_base(peer: &Peer, profile: Option<&str>, key: &str, peer_name: &str) -> Result<String, String> {
    let base = base_url(peer, profile);
    if profile != Some(DEFAULT_PROFILE_HANDLE) {
        return Ok(base);
    }
    if let Err(e) = request(&format!("{base}/health"), key, "GET", None, LIST_TIMEOUT_S, &[]) {
        if peer_lacks_profile(&e) {
            return Err(format!(
                "Peer '{peer_name}' answered that it serves no '{DEFAULT_PROFILE_HANDLE}' profile. That answer is ambiguous: an up-to-date gateway gives it when it does not serve its default profile, and an older one also when it has a '{DEFAULT_PROFILE_HANDLE}' profile it does not serve. If the peer serves its default profile, address that bot as {peer_name}/default."
            ));
        }
    }
    Ok(base)
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The remote canonical Bot Chat's session id, or None. Bot Mode always HIDES
/// canonical chats, so the plain listing misses an existing Bot Chat — newer
/// peers support an exact-title lookup with include_hidden=1.
fn find_bot_chat(base: &str, key: &str) -> Option<String> {
    let query = format!("limit=200&title={}&include_hidden=1", urlencode(BOT_CHAT_TITLE));
    let listing = request(&format!("{base}/api/sessions?{query}"), key, "GET", None, LIST_TIMEOUT_S, &[]).ok()?;
    for session in listing.get("data").and_then(Value::as_array).into_iter().flatten() {
        let title = session.get("title").and_then(Value::as_str).unwrap_or("").trim();
        if title == BOT_CHAT_TITLE {
            let id = session.get("id").and_then(Value::as_str).unwrap_or("");
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn ensure_bot_chat(base: &str, key: &str) -> Result<String, String> {
    if let Some(existing) = find_bot_chat(base, key) {
        return Ok(existing);
    }
    let created = request(
        &format!("{base}/api/sessions"),
        key,
        "POST",
        Some(&json!({"title": BOT_CHAT_TITLE, "source": "bot_peer_dm"})),
        LIST_TIMEOUT_S,
        &[],
    );
    match created {
        Ok(c) => {
            // Real api_server wraps the row: {"object": "hermes.session", "session": {...}}
            let session = c.get("session").filter(|s| s.is_object()).unwrap_or(&c);
            let id = session
                .get("id")
                .or_else(|| session.get("session_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if id.is_empty() {
                Err("Peer did not return a session id for the new Bot Chat".into())
            } else {
                Ok(id.to_string())
            }
        }
        Err(PeerError::Http(400, body)) => {
            let detail = sanitize(&body.to_string());
            if detail.to_lowercase().contains("title") {
                Err(format!(
                    "Peer already has a '{BOT_CHAT_TITLE}' session but it is hidden and the peer's gateway is too old to expose hidden sessions to this lookup (HTTP 400: {detail}). Update the peer's gateway, or unhide the session there: PATCH /api/sessions/<id> {{\"hidden\": false}}."
                ))
            } else {
                Err(format!("Peer rejected the request: HTTP 400: {detail}"))
            }
        }
        Err(e) => Err(format!("Peer rejected the request: {}", e.detail())),
    }
}

/// Request body for one turn. `author` is added only when a dispatcher set
/// HERMES_TURN_AUTHOR.
fn turn_body(message: &str, message_key: &str, extra: Value) -> Value {
    let mut body = json!({ message_key: message });
    if let (Some(obj), Some(extra_obj)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }
    if let Ok(author) = std::env::var("HERMES_TURN_AUTHOR") {
        if !author.trim().is_empty() {
            body["author"] = json!(author);
        }
    }
    body
}

/// Durable-run support, or None when an older peer cannot advertise it.
fn peer_run_durability(base: &str, key: &str) -> Option<bool> {
    let caps = request(&format!("{base}/v1/capabilities"), key, "GET", None, LIST_TIMEOUT_S, &[]).ok()?;
    caps.get("features")
        .and_then(|f| f.get("runs_idempotency"))
        .and_then(|c| c.get("supported"))
        .and_then(Value::as_bool)
        .filter(|s| *s)
        .and_then(|_| caps.get("features")?.get("runs_idempotency")?.get("durable")?.as_bool())
}

// ── target parsing ─────────────────────────────────────────────────────────

fn parse_target(target: &str) -> Result<(String, Option<String>), String> {
    let raw = target.trim();
    let (peer, profile) = raw.split_once('/').unwrap_or((raw, ""));
    let peer = peer.trim();
    let profile = if profile.trim().is_empty() {
        None
    } else {
        Some(profile.trim().to_lowercase())
    };
    if peer.is_empty() {
        return Err("Peer name required (ulnclaw peer dm <peer>[/<agent>] ...)".into());
    }
    Ok((peer.to_string(), profile))
}

// ── CLI handlers ───────────────────────────────────────────────────────────

pub struct PeerArgs {
    pub name: Option<String>,
    pub url: Option<String>,
    pub key: Option<String>,
    pub note: Option<String>,
    pub target: Option<String>,
    pub message: Option<String>,
    pub run_id: Option<String>,
    pub idempotency_key: Option<String>,
    pub json: bool,
}

fn sanitize(s: &str) -> String {
    // strip control chars (sanitize_display_text parity)
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}

fn peer_failure(peer_name: &str, err: &PeerError) -> i32 {
    match err {
        PeerError::Http(_, _) => eprintln!("Peer '{peer_name}' rejected the request: {}", err.detail()),
        _ => eprintln!("Could not reach peer '{peer_name}': {}", err.detail()),
    }
    1
}

fn emit(json_out: bool, payload: &Value, lines: &[String]) -> i32 {
    if json_out {
        println!("{payload}");
    } else {
        for line in lines {
            println!("{}", sanitize(line));
        }
    }
    0
}

pub fn peer_add(args: &PeerArgs) -> i32 {
    let name = args.name.as_deref().unwrap_or("").trim().to_lowercase();
    if name.is_empty()
        || !name.chars().next().map(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).unwrap_or(false)
        || name.len() > 64
        || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        eprintln!("Invalid peer name: {name:?} (lowercase, digits, -, _; max 64)");
        return 2;
    }
    let url = args.url.as_deref().unwrap_or("").trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        eprintln!("Peer --url must be an http(s) gateway base URL, e.g. http://spark.lan:8377");
        return 2;
    }
    let mut peers = load_peers();
    peers.insert(
        name.clone(),
        Peer {
            url: url.trim_end_matches('/').to_string(),
            note: args.note.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(String::from),
        },
    );
    if let Err(e) = save_peers(&peers) {
        eprintln!("Could not save config: {e}");
        return 1;
    }
    let key = args.key.as_deref().unwrap_or("").trim();
    if !key.is_empty() {
        if let Err(e) = crate::config_cmd::set_env_value(&peer_key_env(&name), key) {
            eprintln!("{e}");
            return 1;
        }
        println!(
            "Peer '{name}' saved ({url}) — key stored as {} in ~/.ulnclaw/.env",
            peer_key_env(&name)
        );
    } else {
        println!(
            "Peer '{name}' saved ({url}). No key given — set the peer's API_SERVER_KEY with:\n  ulnclaw peer add {name} --url {url} --key <key>\n  (or add {}=<key> to ~/.ulnclaw/.env)",
            peer_key_env(&name)
        );
    }
    0
}

pub fn peer_remove(args: &PeerArgs) -> i32 {
    let name = args.name.as_deref().unwrap_or("").trim().to_lowercase();
    let mut peers = load_peers();
    if peers.remove(&name).is_none() {
        eprintln!("No peer named '{name}'.");
        return 1;
    }
    if let Err(e) = save_peers(&peers) {
        eprintln!("{e}");
        return 1;
    }
    println!(
        "Peer '{name}' removed (its {} entry in .env is kept; delete it manually if unused).",
        peer_key_env(&name)
    );
    0
}

pub fn peer_list() -> i32 {
    let peers = load_peers();
    if peers.is_empty() {
        println!("No peers registered. Add one: ulnclaw peer add <name> --url http://host:port --key <API_SERVER_KEY>");
        return 0;
    }
    for (name, entry) in &peers {
        let has_key = if peer_secret(name).is_empty() {
            format!("NO KEY ({} unset)", peer_key_env(name))
        } else {
            "key set".to_string()
        };
        let note = entry
            .note
            .as_deref()
            .map(|n| format!(" — {n}"))
            .unwrap_or_default();
        println!("{}\t{}\t[{has_key}]{note}", name, entry.url);
    }
    0
}

fn message_from_args(message: &Option<String>) -> String {
    let msg = message.as_deref().unwrap_or("").trim().to_string();
    if !msg.is_empty() {
        return msg;
    }
    // stdin fallback
    if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        let _ = std::io::stdin().read_to_string(&mut buf);
        return buf.trim().to_string();
    }
    String::new()
}

fn peer_run_ctl(
    args: &PeerArgs,
    action: &str,
    peer_name: &str,
    profile: Option<&str>,
    base: &str,
    key: &str,
) -> i32 {
    let run_id = args.run_id.as_deref().unwrap_or("").trim();
    if run_id.is_empty() {
        eprintln!("Run ID required.");
        return 2;
    }
    let stop = action == "stop";
    let empty_body = json!({});
    let result = request(
        &format!("{base}/v1/runs/{}{}", urlencode(run_id), if stop { "/stop" } else { "" }),
        key,
        if stop { "POST" } else { "GET" },
        if stop { Some(&empty_body) } else { None },
        LIST_TIMEOUT_S,
        &[],
    );
    match result {
        Ok(result) => {
            if args.json {
                let mut payload = json!({"peer": peer_name, "profile": profile});
                if let (Some(obj), Some(res)) = (payload.as_object_mut(), result.as_object()) {
                    for (k, v) in res {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                println!("{payload}");
                return 0;
            }
            let status = sanitize(result.get("status").and_then(Value::as_str).unwrap_or("unknown"));
            println!("{run_id}: {status}");
            if !stop {
                if let Some(output) = result.get("output").filter(|o| !o.is_null()) {
                    println!("{}", sanitize(&output.to_string()));
                }
                if let Some(error) = result.get("error").filter(|e| !e.is_null()) {
                    eprintln!("{}", sanitize(&error.to_string()));
                }
            }
            0
        }
        Err(e) => peer_failure(peer_name, &e),
    }
}

fn peer_run(
    args: &PeerArgs,
    message: &str,
    peer_name: &str,
    profile: Option<&str>,
    base: &str,
    key: &str,
) -> i32 {
    let idempotency_key = args
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("peer-{}", uuid_v4()))
        .trim()
        .to_string();
    if idempotency_key.is_empty()
        || idempotency_key.len() > 255
        || idempotency_key.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
    {
        eprintln!("Idempotency key must be 1-255 characters without control newlines.");
        return 2;
    }
    if peer_run_durability(base, key) != Some(true) {
        eprintln!(
            "Warning: this peer does not advertise restart-durable run replay; keep the run ID and avoid blind retries after a gateway restart."
        );
    }
    let session_id = match ensure_bot_chat(base, key) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Peer '{peer_name}': {e}");
            return 1;
        }
    };
    let result = request(
        &format!("{base}/v1/runs"),
        key,
        "POST",
        Some(&turn_body(message, "input", json!({"session_id": session_id}))),
        LIST_TIMEOUT_S,
        &[("Idempotency-Key", idempotency_key.as_str())],
    );
    match result {
        Ok(result) => {
            let run_id = result.get("run_id").and_then(Value::as_str).unwrap_or("");
            if run_id.is_empty() {
                eprintln!("Peer '{peer_name}' did not return a run ID.");
                return 1;
            }
            let payload = json!({
                "peer": peer_name,
                "profile": profile,
                "session_id": session_id,
                "run_id": run_id,
                "status": result.get("status").and_then(Value::as_str).unwrap_or("started"),
                "idempotency_key": idempotency_key,
                "replayed": result.get("replayed").and_then(Value::as_bool).unwrap_or(false),
            });
            let replay = if payload["replayed"].as_bool() == Some(true) { " (replayed)" } else { "" };
            emit(
                args.json,
                &payload,
                &[
                    format!("{run_id}: {}{replay}", payload["status"].as_str().unwrap_or("started")),
                    format!("session_id: {session_id}"),
                    format!("idempotency_key: {idempotency_key}"),
                ],
            )
        }
        Err(e) => peer_failure(peer_name, &e),
    }
}

fn peer_dm(
    args: &PeerArgs,
    message: &str,
    peer_name: &str,
    profile: Option<&str>,
    base: &str,
    key: &str,
) -> i32 {
    let mut session_id = String::new();
    let result = match ensure_bot_chat(base, key) {
        Ok(sid) => {
            session_id = sid;
            request(
                &format!("{base}/api/sessions/{}/chat", urlencode(&session_id)),
                key,
                "POST",
                Some(&turn_body(message, "message", json!({}))),
                DM_TIMEOUT_S,
                &[],
            )
        }
        Err(e) => Err(PeerError::Transport(e)),
    };
    match result {
        Err(e) => {
            // A timeout once the Bot Chat is known means the peer took this
            // turn: the message is already in its Bot Chat. Do NOT resend.
            if !session_id.is_empty() && matches!(&e, PeerError::Transport(t) if t.to_lowercase().contains("timed out")) {
                eprintln!(
                    "Peer '{peer_name}' accepted the message but its turn is still running after {DM_TIMEOUT_S}s: the message is already in its Bot Chat (session {session_id}) and will be answered there. The reply cannot come back on this call. Do NOT resend."
                );
                return 1;
            }
            eprintln!("Peer '{peer_name}': {}", e.detail());
            1
        }
        Ok(result) => {
            if result.get("object").and_then(Value::as_str) == Some("hermes.session.chat.queued") {
                let queued_in = result
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&session_id)
                    .to_string();
                return emit(
                    args.json,
                    &json!({
                        "peer": peer_name,
                        "profile": profile,
                        "session_id": queued_in,
                        "status": result.get("status").and_then(Value::as_str).unwrap_or("queued"),
                        "delivery_id": result.get("delivery_id"),
                    }),
                    &[format!(
                        "Peer '{peer_name}' has its Bot Chat open, so the message went into that chat (session {queued_in}) and is answered there. The reply cannot come back on this call. Do NOT resend."
                    )],
                );
            }
            let reply = result
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            // Intentional-silence markers are a delivery decision, not a message.
            let reply = strip_silence(reply);
            let payload = json!({
                "peer": peer_name,
                "profile": profile,
                "session_id": result.get("session_id").and_then(Value::as_str).unwrap_or(&session_id),
                "reply": reply,
            });
            emit(args.json, &payload, &[if reply.is_empty() { "(no reply)".to_string() } else { reply.to_string() }])
        }
    }
}

/// NO_REPLY/[SILENT] markers are stripped — a bare silence marker is not a
/// real reply (Bot Mode delivery rule).
fn strip_silence(reply: &str) -> String {
    let t = reply.trim();
    if t == "NO_REPLY" || t == "[SILENT]" || t.is_empty() {
        return String::new();
    }
    let trimmed = t.trim_end_matches("[SILENT]").trim_end();
    trimmed.to_string()
}

fn uuid_v4() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let pid = std::process::id() as u128;
    let mut x = nanos ^ (pid << 64);
    // xorshift for a hex-ish id; not cryptographic, uniqueness only
    let mut out = String::new();
    for i in 0..4 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if i > 0 {
            out.push('-');
        }
        out.push_str(&format!("{:08x}", (x & 0xFFFF_FFFF) as u32));
    }
    out
}

// ── dispatch ───────────────────────────────────────────────────────────────

pub fn peer_cmd(action: &str, args: &PeerArgs) -> i32 {
    match action {
        "add" | "set" => return peer_add(args),
        "remove" | "rm" => return peer_remove(args),
        "list" | "ls" | "" => return peer_list(),
        _ => {}
    }
    // dm / run / status / stop need a resolved target
    let target = args.target.as_deref().unwrap_or("");
    let (peer_name, profile) = match parse_target(target) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let peers = load_peers();
    let peer = match peers.get(&peer_name) {
        Some(p) if !p.url.is_empty() => p.clone(),
        _ => {
            eprintln!("No peer named '{peer_name}'. Run: ulnclaw peer list");
            return 1;
        }
    };
    let key = peer_secret(&peer_name);
    if key.is_empty() {
        eprintln!(
            "No API key for peer '{peer_name}'. Set it: ulnclaw peer add {peer_name} --url <url> --key <key> (or add {}=<key> to ~/.ulnclaw/.env)",
            peer_key_env(&peer_name)
        );
        return 1;
    }
    let base = match resolve_base(&peer, profile.as_deref(), &key, &peer_name) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if action == "status" || action == "stop" {
        return peer_run_ctl(args, action, &peer_name, profile.as_deref(), &base, &key);
    }
    let message = message_from_args(&args.message);
    if message.is_empty() {
        eprintln!("Message required (argument or stdin).");
        return 2;
    }
    if action == "run" {
        peer_run(args, &message, &peer_name, profile.as_deref(), &base, &key)
    } else {
        peer_dm(args, &message, &peer_name, profile.as_deref(), &base, &key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_parsing() {
        assert_eq!(parse_target("spark").unwrap(), ("spark".to_string(), None));
        assert_eq!(
            parse_target("spark/researcher").unwrap(),
            ("spark".to_string(), Some("researcher".to_string()))
        );
        // profile ids are lowercase
        assert_eq!(
            parse_target("box/Hermes").unwrap().1,
            Some("hermes".to_string())
        );
        assert!(parse_target("").is_err());
        assert!(parse_target("  ").is_err());
    }

    #[test]
    fn base_url_profile_mirror() {
        let p = Peer { url: "http://spark.lan:8377".into(), note: None };
        assert_eq!(base_url(&p, None), "http://spark.lan:8377");
        assert_eq!(base_url(&p, Some("research")), "http://spark.lan:8377/p/research");
        let trailing = Peer { url: "http://x/".into(), note: None };
        assert_eq!(base_url(&trailing, None), "http://x");
    }

    #[test]
    fn silence_markers_stripped() {
        assert_eq!(strip_silence("NO_REPLY"), "");
        assert_eq!(strip_silence("[SILENT]"), "");
        assert_eq!(strip_silence("Done. [SILENT]"), "Done.");
        assert_eq!(strip_silence("Real reply"), "Real reply");
    }

    #[test]
    fn key_env_name() {
        assert_eq!(peer_key_env("spark"), "ULNCLAW_PEER_SPARK_KEY");
        assert_eq!(peer_key_env("home-lab"), "ULNCLAW_PEER_HOME_LAB_KEY");
    }

    #[test]
    fn urlencode_specials() {
        assert_eq!(urlencode("a b"), "a%20b");
        assert_eq!(urlencode("hermes"), "hermes");
        assert_eq!(urlencode("信道"), "%E4%BF%A1%E9%81%93");
    }
}
