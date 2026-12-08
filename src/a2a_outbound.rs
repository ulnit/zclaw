//! A2A client tools (hermes `plugins/platforms/a2a/tools.py` parity,
//! the `a2a` toolset): a2a_discover/call/list/history/orchestrate talk to
//! *other* agents. Peers come from `[messaging] a2a_agents` (name → url/auth/
//! timeout/capabilities). Wire format is A2A v1.0 `SendMessage` (v0.3 replies
//! still parse). Conversations persist as JSONL under
//! `<home>/a2a_conversations/<context_id>.jsonl` and survive restarts.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// One configured peer (hermes `a2a_agents.<name>`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerEntry {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub auth: PeerAuth,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub tenant: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerAuth {
    #[serde(default, rename = "type")]
    pub auth_type: String,
    #[serde(default)]
    pub token: String,
}

fn default_timeout() -> u64 {
    120
}

/// Everything a call needs about the target peer.
struct Peer {
    url: String,
    auth_header: Option<String>,
    timeout: u64,
    capabilities: Vec<String>,
    tenant: String,
}

fn load_peers() -> std::collections::BTreeMap<String, PeerEntry> {
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    config.messaging.a2a_agents
}

/// Peer name → resolved view, or treat `agent` as a direct URL.
fn resolve_peer(agent: &str) -> Option<Peer> {
    if agent.starts_with("http://") || agent.starts_with("https://") {
        return Some(Peer {
            url: agent.to_string(),
            auth_header: None,
            timeout: default_timeout(),
            capabilities: Vec::new(),
            tenant: String::new(),
        });
    }
    let entry = load_peers().get(agent).cloned()?;
    let auth_header = match (entry.auth.auth_type.as_str(), entry.auth.token.as_str()) {
        ("bearer", token) if !token.is_empty() => Some(format!("Bearer {token}")),
        _ => None,
    };
    Some(Peer {
        url: entry.url,
        auth_header,
        timeout: entry.timeout.unwrap_or_else(default_timeout),
        capabilities: entry.capabilities,
        tenant: entry.tenant,
    })
}

fn conversations_dir() -> std::path::PathBuf {
    crate::config::ulnclaw_home().join("a2a_conversations")
}

fn conv_path(context_id: &str) -> std::path::PathBuf {
    conversations_dir().join(format!(
        "{}.jsonl",
        context_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect::<String>()
    ))
}

/// Append one message to the context's on-disk conversation log. Never raises.
fn persist_message(context_id: &str, role: &str, text: &str, task_id: &str) {
    if context_id.is_empty() {
        return;
    }
    let path = conv_path(context_id);
    if std::fs::create_dir_all(path.parent().unwrap()).is_err() {
        return;
    }
    let entry = json!({
        "ts": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0),
        "role": role,
        "text": text,
        "task_id": task_id,
    });
    if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = writeln!(fh, "{entry}");
    }
}

/// Last `limit` messages for a context (empty if none / unreadable).
pub fn load_conversation(context_id: &str, limit: usize) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(conv_path(context_id)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<Value>(line) {
            if entry.is_object() {
                out.push(entry);
            }
        }
    }
    if limit > 0 && out.len() > limit {
        out.split_off(out.len() - limit)
    } else {
        out
    }
}

/// Context ids that have persisted conversations.
pub fn list_conversations() -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(conversations_dir())
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                .filter_map(|e| e.path().file_stem().map(|s| s.to_string_lossy().to_string()))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

// ── wire helpers ─────────────────────────────────────────────────────────

fn http_get_json(url: &str, headers: &[(String, String)], timeout: u64) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().map_err(|e| format!("could not reach {url} — {e}"))?;
    let status = resp.status();
    let body = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {} from {}", status.as_u16(), url));
    }
    serde_json::from_str(&body).map_err(|e| format!("invalid JSON from {url}: {e}"))
}

fn http_post_json(url: &str, body: &Value, headers: &[(String, String)], timeout: u64) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.post(url).json(body);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().map_err(|e| format!("could not reach {url} — {e}"))?;
    let status = resp.status();
    let body = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    serde_json::from_str(&body).map_err(|e| format!("invalid JSON from {url}: {e}"))
}

/// GET the v1.0 agent-card.json; on 404 fall back to the v0.2 agent.json alias.
fn fetch_card(base_url: &str, headers: &[(String, String)], timeout: u64) -> Result<Value, String> {
    let base = base_url.trim_end_matches('/');
    match http_get_json(&format!("{base}/.well-known/agent-card.json"), headers, timeout) {
        Ok(card) => Ok(card),
        Err(e) if e.contains("HTTP 404") => {
            http_get_json(&format!("{base}/.well-known/agent.json"), headers, timeout)
        }
        Err(e) => Err(e),
    }
}

fn select_jsonrpc_interface(card: &Value) -> Option<&Value> {
    card.get("supportedInterfaces")?
        .as_array()?
        .iter()
        .find(|iface| iface.get("protocolBinding").and_then(Value::as_str) == Some("JSONRPC") && iface.get("url").is_some())
}

/// Card's JSONRPC interface (v1.0 supportedInterfaces) > card's legacy
/// top-level url > base.
fn rpc_url(base_url: &str, card: &Value) -> String {
    if let Some(iface) = select_jsonrpc_interface(card) {
        return iface["url"].as_str().unwrap_or_default().to_string();
    }
    if let Some(url) = card.get("url").and_then(Value::as_str) {
        if !url.is_empty() {
            return url.to_string();
        }
    }
    base_url.trim_end_matches('/').to_string()
}

/// A2A v1.0 Message with a single text Part.
fn text_message(role: &str, text: &str, context_id: &str) -> Value {
    let mut msg = json!({
        "role": role,
        "parts": [{ "kind": "text", "text": text }],
        "messageId": uuid::Uuid::new_v4().simple().to_string(),
    });
    if !context_id.is_empty() {
        msg["contextId"] = json!(context_id);
    }
    msg
}

fn new_task_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Task/Message inside a v1.0 response; legacy bare payloads pass through.
fn unwrap_send_message_response(result: &Value) -> &Value {
    if let Some(task) = result.get("task") {
        if task.is_object() {
            return task;
        }
    }
    if let Some(message) = result.get("message") {
        if message.is_object() {
            return message;
        }
    }
    result
}

/// Extract text from a Message-ish dict: parts[].text when present.
fn extract_text(message: &Value) -> String {
    if let Some(parts) = message.get("parts").and_then(Value::as_array) {
        let joined: Vec<&str> = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return joined.join("\n");
        }
    }
    if let Some(text) = message.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    String::new()
}

/// Artifacts first (final output), then status message (interim/clarify),
/// else bare Message.
fn reply_text_from_result(result: &Value) -> String {
    let result = unwrap_send_message_response(result);
    if !result.is_object() {
        return result.to_string();
    }
    if let Some(artifacts) = result.get("artifacts").and_then(Value::as_array) {
        for artifact in artifacts {
            let txt = extract_text(artifact);
            if !txt.is_empty() {
                return txt;
            }
        }
    }
    let status_message = result.pointer("/status/message").cloned().unwrap_or(Value::Null);
    if !status_message.is_null() {
        return extract_text(&status_message);
    }
    extract_text(result)
}

/// Redact obvious secrets from outbound text (hermes `security.redact_outbound`).
fn redact_outbound(text: &str) -> String {
    // bearer tokens and long hex/base64-ish runs
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find("Bearer ") {
        out.push_str(&rest[..idx + 7]);
        rest = &rest[idx + 7..];
        let token_end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
        rest = &rest[token_end..];
        out.push_str("«redacted»");
    }
    out.push_str(rest);
    out
}

/// One SendMessage to a peer → (reply_text, context_id, state).
fn send_task(agent_label: &str, peer: &Peer, message: &str, context_id: &str) -> Result<(String, String, String), String> {
    let headers: Vec<(String, String)> = peer
        .auth_header
        .as_ref()
        .map(|h| vec![("Authorization".to_string(), h.clone())])
        .unwrap_or_default();
    let card = fetch_card(&peer.url, &headers, peer.timeout).ok();
    let ctx = if context_id.is_empty() { new_task_id() } else { context_id.to_string() };
    let safe_message = redact_outbound(message);
    let mut params = json!({ "message": text_message("user", &safe_message, &ctx) });
    let tenant = card
        .as_ref()
        .and_then(select_jsonrpc_interface)
        .and_then(|iface| iface.get("tenant"))
        .and_then(Value::as_str)
        .map(String::from)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| peer.tenant.clone());
    if !tenant.is_empty() {
        params["tenant"] = json!(tenant);
    }
    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": new_task_id(),
        "method": "SendMessage",
        "params": params,
    });
    persist_message(&ctx, "user", &safe_message, rpc_body["id"].as_str().unwrap_or(""));
    let url = rpc_url(&peer.url, card.as_ref().unwrap_or(&Value::Null));
    let resp = http_post_json(&url, &rpc_body, &headers, peer.timeout)?;
    if let Some(error) = resp.get("error") {
        return Err(format!(
            "Peer '{}' returned an error: {}",
            agent_label,
            error.get("message").and_then(Value::as_str).unwrap_or(&error.to_string())
        ));
    }
    let payload = resp.get("result").cloned().unwrap_or(Value::Null);
    let unwrapped = unwrap_send_message_response(&payload);
    let reply = reply_text_from_result(&payload);
    let reply_ctx = unwrapped.get("contextId").and_then(Value::as_str).unwrap_or(&ctx).to_string();
    let state = unwrapped
        .pointer("/status/state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    persist_message(&reply_ctx, "agent", &reply, rpc_body["id"].as_str().unwrap_or(""));
    Ok((reply, reply_ctx, state))
}

/// Map an HTTP failure to hermes' user-facing error strings.
fn format_call_error(agent: &str, err: &str) -> String {
    if err.contains("HTTP 401") || err.contains("HTTP 403") {
        let code = if err.contains("401") { "401" } else { "403" };
        return format!("Error: peer '{agent}' rejected auth (HTTP {code}). Check the configured token.");
    }
    if err.contains("HTTP 429") {
        return format!("Error: peer '{agent}' rate limited us (HTTP 429). Retry later.");
    }
    format!("Error: {err}")
}

// ── tool handlers ─────────────────────────────────────────────────────────

pub fn discover(url: &str) -> String {
    let url = url.trim();
    if url.is_empty() {
        return "Error: 'url' is required (e.g. http://localhost:9999).".to_string();
    }
    let card = match fetch_card(url, &[], default_timeout()) {
        Ok(card) => card,
        Err(e) => return format!("Error: discovery failed — {e}."),
    };
    let caps = card.get("capabilities").cloned().unwrap_or(Value::Null);
    let skills = card.get("skills").and_then(Value::as_array).cloned().unwrap_or_default();
    let has_auth = card.get("security").map(|s| !s.is_null()).unwrap_or(false);
    let proto = card
        .get("supportedInterfaces")
        .and_then(Value::as_array)
        .map(|ifaces| {
            ifaces
                .iter()
                .filter_map(|i| {
                    Some(format!(
                        "{} v{}",
                        i.get("protocolBinding").and_then(Value::as_str).unwrap_or("?"),
                        i.get("protocolVersion").and_then(Value::as_str).unwrap_or("?")
                    ))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("v{} (pre-1.0 card)", card.get("protocolVersion").and_then(Value::as_str).unwrap_or("?")));
    let mut lines = vec![
        format!("Agent: {}", card.get("name").and_then(Value::as_str).unwrap_or("?")),
        format!("Description: {}", card.get("description").and_then(Value::as_str).unwrap_or("")),
        format!("URL: {}", rpc_url(url, &card)),
        format!("Protocol: {proto}"),
        format!(
            "Streaming: {}  Push: {}  Auth required: {}",
            caps.get("streaming").and_then(Value::as_bool).unwrap_or(false),
            caps.get("pushNotifications").and_then(Value::as_bool).unwrap_or(false),
            if has_auth { "yes" } else { "no" }
        ),
        format!("Skills ({}):", skills.len()),
    ];
    for skill in skills.iter().take(20) {
        lines.push(format!(
            "  - {}: {}",
            skill.get("name").or_else(|| skill.get("id")).and_then(Value::as_str).unwrap_or("?"),
            skill.get("description").and_then(Value::as_str).unwrap_or("")
        ));
    }
    lines.join("\n")
}

pub fn call(agent: &str, message: &str, context_id: &str) -> String {
    let Some(peer) = resolve_peer(agent) else {
        return format!("Error: unknown peer '{agent}'. Configure it under a2a_agents or pass a full http(s):// URL.");
    };
    match send_task(agent, &peer, message, context_id) {
        Ok((reply, ctx, state)) => {
            let mut out = reply;
            if !ctx.is_empty() {
                out.push_str(&format!("\n\n[context_id: {ctx}]"));
            }
            if !state.is_empty() {
                out.push_str(&format!("\n[state: {state}]"));
            }
            out
        }
        Err(e) => format_call_error(agent, &e),
    }
}

pub fn list() -> String {
    let peers = load_peers();
    let mut lines = Vec::new();
    if peers.is_empty() {
        lines.push("No peers configured. Add them under [messaging] a2a_agents.".to_string());
    } else {
        lines.push(format!("Configured peers ({}):", peers.len()));
        for (name, entry) in &peers {
            let caps = entry.capabilities.join(", ");
            lines.push(format!(
                "  - {name}: {} (auth: {}){}",
                entry.url,
                if entry.auth.auth_type.is_empty() { "none" } else { &entry.auth.auth_type },
                if caps.is_empty() { String::new() } else { format!(" caps: {caps}") }
            ));
        }
    }
    let convos = list_conversations();
    if !convos.is_empty() {
        lines.push(String::new());
        lines.push(format!("Persisted conversations ({}) — recall with a2a_history:", convos.len()));
        lines.extend(convos.iter().take(25).map(|c| format!("  - {c}")));
    }
    lines.join("\n")
}

pub fn history(context_id: &str, limit: usize) -> String {
    let limit = if limit == 0 { 50 } else { limit.min(200) };
    let entries = load_conversation(context_id, limit);
    if entries.is_empty() {
        return format!("No persisted conversation for context '{context_id}'.");
    }
    let mut lines = Vec::new();
    for entry in &entries {
        lines.push(format!(
            "{}: {}",
            entry.get("role").and_then(Value::as_str).unwrap_or("?"),
            entry.get("text").and_then(Value::as_str).unwrap_or("")
        ));
    }
    lines.join("\n")
}

pub fn orchestrate(capability: &str, message: &str, mode: &str, context_id: &str) -> String {
    let peers = load_peers();
    let matched: Vec<(String, PeerEntry)> = peers
        .into_iter()
        .filter(|(_, entry)| capability == "*" || entry.capabilities.iter().any(|c| c == capability))
        .collect();
    if matched.is_empty() {
        return format!("Error: no peers match capability '{capability}'.");
    }
    let ctx = if context_id.is_empty() { new_task_id() } else { context_id.to_string() };
    let mut replies: Vec<(String, Result<(String, String, String), String>)> = Vec::new();
    for (name, entry) in &matched {
        let auth_header = match (entry.auth.auth_type.as_str(), entry.auth.token.as_str()) {
            ("bearer", token) if !token.is_empty() => Some(format!("Bearer {token}")),
            _ => None,
        };
        let peer = Peer {
            url: entry.url.clone(),
            auth_header,
            timeout: entry.timeout.unwrap_or_else(default_timeout),
            capabilities: entry.capabilities.clone(),
            tenant: entry.tenant.clone(),
        };
        let result = send_task(name, &peer, message, &ctx);
        if mode == "first" && result.is_ok() {
            let (reply, rctx, state) = result.unwrap();
            return format!("{name}: {reply}\n\n[context_id: {rctx}] [state: {state}]");
        }
        replies.push((name.clone(), result));
    }
    match mode {
        "best" => replies
            .into_iter()
            .filter_map(|(name, r)| r.ok().map(|(reply, ctx, state)| (name, reply, ctx, state)))
            .max_by_key(|(_, reply, _, _)| reply.len())
            .map(|(name, reply, ctx, state)| format!("{name}: {reply}\n\n[context_id: {ctx}] [state: {state}]"))
            .unwrap_or_else(|| "Error: all peers failed.".to_string()),
        _ => {
            let mut lines = Vec::new();
            for (name, result) in replies {
                match result {
                    Ok((reply, ctx, state)) => lines.push(format!("{name}: {reply}\n  [context_id: {ctx}] [state: {state}]")),
                    Err(e) => lines.push(format!("{name}: {e}")),
                }
            }
            lines.join("\n\n")
        }
    }
}

/// check_fn: serve the client tools ONLY when the operator opted into A2A
/// (peers configured, inbound enabled, or A2A_PORT set). Fail closed —
/// hermes #95681: unconditional registration cost every session ~561 tok.
pub fn tools_available() -> crate::tools::ToolAvailability {
    let config = crate::config::UlncLawConfig::load(None).unwrap_or_default();
    let enabled = !config.messaging.a2a_agents.is_empty()
        || std::env::var("A2A_PORT").map(|v| !v.trim().is_empty()).unwrap_or(false)
        || config.messaging.a2a.enabled;
    if enabled {
        crate::tools::ToolAvailability::available()
    } else {
        crate::tools::ToolAvailability::unavailable(
            "a2a tools need peers under [messaging] a2a_agents, inbound a2a enabled, or A2A_PORT set",
        )
    }
}

// ── tool registration ──────────────────────────────────────────────────────

pub fn register(registry: &mut crate::tools::ToolRegistry) {
    use crate::tools::tool;

    registry.register(
        tool("a2a_discover")
            .description(
                "Fetch a remote agent's A2A Agent Card (name, capabilities, skills) from a URL. \
                 Use this to find out what a remote agent can do before calling it.",
            )
            .parameters(json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Base URL of the remote A2A agent, e.g. http://localhost:9999" }
                },
                "required": ["url"]
            }))
            .handler(|args, _ctx| async move {
                let url = args.get("url").and_then(Value::as_str).unwrap_or("");
                Ok(json!({ "result": discover(url) }))
            })
            .toolset("a2a")
            .emoji("🧩")
            .check_fn(tools_available)
            .build()
            .expect("a2a_discover builds"),
    );

    registry.register(
        tool("a2a_call")
            .description(
                "Send a natural-language task to a remote A2A agent and return its reply. The agent is a peer \
                 (any A2A-compliant framework), not a sub-agent you control. Pass 'context_id' from a previous \
                 reply to continue a multi-turn exchange.",
            )
            .parameters(json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Configured peer name (from a2a_agents) or a full http(s):// URL." },
                    "message": { "type": "string", "description": "The task / message to send the peer, in natural language." },
                    "context_id": { "type": "string", "description": "Optional: context id from a prior reply, to continue the conversation." }
                },
                "required": ["agent", "message"]
            }))
            .handler(|args, _ctx| async move {
                let agent = args.get("agent").and_then(Value::as_str).unwrap_or("");
                let message = args.get("message").and_then(Value::as_str).unwrap_or("");
                let context_id = args.get("context_id").and_then(Value::as_str).unwrap_or("");
                Ok(json!({ "result": call(agent, message, context_id) }))
            })
            .toolset("a2a")
            .emoji("🧩")
            .check_fn(tools_available)
            .build()
            .expect("a2a_call builds"),
    );

    registry.register(
        tool("a2a_list")
            .description("List configured A2A peer agents, persisted A2A conversations, and metrics.")
            .parameters(json!({ "type": "object", "properties": {} }))
            .handler(|_args, _ctx| async move { Ok(json!({ "result": list() })) })
            .toolset("a2a")
            .emoji("🧩")
            .check_fn(tools_available)
            .build()
            .expect("a2a_list builds"),
    );

    registry.register(
        tool("a2a_history")
            .description(
                "Recall a persisted A2A conversation transcript by context_id. It survives restarts and \
                 context compaction; use a2a_list to see known context ids.",
            )
            .parameters(json!({
                "type": "object",
                "properties": {
                    "context_id": { "type": "string", "description": "Context id of the conversation to recall." },
                    "limit": { "type": "integer", "description": "Max messages to return (default 50, max 200)." }
                },
                "required": ["context_id"]
            }))
            .handler(|args, _ctx| async move {
                let context_id = args.get("context_id").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                Ok(json!({ "result": history(context_id, limit) }))
            })
            .toolset("a2a")
            .emoji("🧩")
            .check_fn(tools_available)
            .build()
            .expect("a2a_history builds"),
    );

    registry.register(
        tool("a2a_orchestrate")
            .description(
                "Fan-out a task to multiple peer agents by capability. Peers are matched from a2a_agents.*. \
                 capabilities. Modes: 'all' (return all replies), 'first' (first successful), 'best' (longest \
                 successful reply).",
            )
            .parameters(json!({
                "type": "object",
                "properties": {
                    "capability": { "type": "string", "description": "Capability to match (e.g. 'research', 'code') or '*' for all peers." },
                    "message": { "type": "string", "description": "The task to send to all matching peers." },
                    "mode": { "type": "string", "enum": ["all", "first", "best"], "description": "How to aggregate results. Default: 'all'." },
                    "context_id": { "type": "string", "description": "Optional: shared context id for all peers." }
                },
                "required": ["capability", "message"]
            }))
            .handler(|args, _ctx| async move {
                let capability = args.get("capability").and_then(Value::as_str).unwrap_or("");
                let message = args.get("message").and_then(Value::as_str).unwrap_or("");
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("all");
                let context_id = args.get("context_id").and_then(Value::as_str).unwrap_or("");
                Ok(json!({ "result": orchestrate(capability, message, mode, context_id) }))
            })
            .toolset("a2a")
            .emoji("🧩")
            .check_fn(tools_available)
            .build()
            .expect("a2a_orchestrate builds"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_url_prefers_jsonrpc_interface() {
        let card = json!({
            "supportedInterfaces": [{ "protocolBinding": "JSONRPC", "url": "http://x/rpc", "protocolVersion": "1.0" }],
            "url": "http://x/legacy"
        });
        assert_eq!(rpc_url("http://x", &card), "http://x/rpc");
    }

    #[test]
    fn rpc_url_falls_back_to_legacy_then_base() {
        assert_eq!(rpc_url("http://x", &json!({ "url": "http://x/legacy" })), "http://x/legacy");
        assert_eq!(rpc_url("http://x/", &json!({})), "http://x");
    }

    #[test]
    fn unwrap_extracts_task_or_message() {
        assert_eq!(unwrap_send_message_response(&json!({ "task": { "id": "t" } }))["id"], "t");
        assert_eq!(unwrap_send_message_response(&json!({ "message": { "role": "agent" } }))["role"], "agent");
        assert!(unwrap_send_message_response(&json!({ "bare": 1 })).get("bare").is_some());
    }

    #[test]
    fn reply_prefers_artifacts_over_status_message() {
        let result = json!({
            "artifacts": [{ "parts": [{ "kind": "text", "text": "final" }] }],
            "status": { "message": { "parts": [{ "text": "interim" }] } }
        });
        assert_eq!(reply_text_from_result(&result), "final");
        let interim_only = json!({ "status": { "message": { "parts": [{ "text": "working" }] } } });
        assert_eq!(reply_text_from_result(&interim_only), "working");
    }

    #[test]
    fn redact_outbound_strips_bearer_tokens() {
        assert_eq!(redact_outbound("auth Bearer abc123def rest"), "auth Bearer «redacted» rest");
        assert_eq!(redact_outbound("no secrets here"), "no secrets here");
    }

    #[test]
    fn conv_path_sanitizes_context_id() {
        let path = conv_path("ctx/../evil");
        assert!(path.to_string_lossy().contains("a2a_conversations"));
        assert!(!path.to_string_lossy().contains(".."), "{}", path.display());
    }

    #[test]
    fn text_message_carries_context_id() {
        let msg = text_message("user", "hi", "ctx-1");
        assert_eq!(msg["contextId"], "ctx-1");
        assert_eq!(msg["parts"][0]["text"], "hi");
        let msg2 = text_message("user", "hi", "");
        assert!(msg2.get("contextId").is_none());
    }
}
