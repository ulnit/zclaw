//! browser_exec — hermes' only core browser tool (tools/browser_use_cli.py parity).
//!
//! Runs Python code through the Browser Use CLI engine (`python -m browser_harness.run`),
//! speaking CDP to whatever browser it resolves. The harness is an external dependency;
//! when it is missing the tool reports hermes' install hint instead of failing the call.

use crate::error::Result;
use crate::tools::{tool, ToolContext, ToolRegistry};
use serde_json::json;
use std::sync::Arc;

/// hermes `_DEFAULT_TIMEOUT_S`.
const DEFAULT_TIMEOUT_S: u64 = 300;
/// hermes `_MAX_TIMEOUT_S`.
const MAX_TIMEOUT_S: u64 = 1800;
/// hermes `_STDERR_CAP_CHARS`.
const STDERR_CAP_CHARS: usize = 4000;

/// The engine command, when the harness is importable by this profile's python.
fn find_cli() -> Option<Vec<String>> {
    for py in ["python3", "python"] {
        let ok = std::process::Command::new(py)
            .args(["-c", "import browser_harness"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(vec![py.to_string(), "-m".into(), "browser_harness.run".into()]);
        }
    }
    None
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register(browser_exec_tool());
}

fn browser_exec_tool() -> crate::tools::Tool {
    tool("browser_exec")
        .description(
            "Drive a real browser for JS pages, logins, forms and clicks (Browser Use CLI). `code` runs as full \
             Python (stdlib available); print(...) any data you need back. Start `code` with a one-line comment \
             describing the step for the user in plain language, max 60 chars (e.g. `# Searching Amazon for paper \
             towels`) — the UI shows it as the step label.\n\n\
             STATE: the browser session and workspace persist across calls; Python variables do NOT (fresh \
             interpreter each call). The workspace dir is $BH_AGENT_WORKSPACE (also `workspace` in every result); \
             functions defined in agent_helpers.py there are auto-imported into every call. For multi-item tasks \
             ('all N products / every entry'), append each batch to a JSON/CSV file in the workspace, then read it \
             back and aggregate in code — dedupe/count/sort with Python, not in your head — and verify the \
             collected count against what was asked before answering.\n\n\
             Batch each sub-procedure (navigate, wait, extract, act) into one call, but for long extractions prefer \
             several medium calls that append to workspace files over one giant call, so progress survives timeouts.",
        )
        .parameters(json!({
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "Python using the pre-imported browser helpers."},
                "session": {"type": "string", "description": "Named isolated browser session — its own daemon and (on cloud backends) own browser, so concurrent tasks don't share tabs. Reuse the same name on every related call; omit for the shared default session."},
                "timeout_s": {"type": "integer", "default": 300, "description": "Max seconds to wait for the code to finish.", "maximum": 1800}
            },
            "required": ["code"]
        }))
        .handler(|args, _ctx| async move {
            let code = args.get("code").and_then(|v| v.as_str()).unwrap_or("");
            if code.trim().is_empty() {
                return Ok(json!({"success": false, "error": "browser_exec: 'code' is required"}));
            }
            let session = args.get("session").and_then(|v| v.as_str()).unwrap_or("");
            if !session.is_empty() && !valid_session(session) {
                let err = format!("Invalid session name {session:?}: use 1-64 letters, digits, dashes, or underscores (e.g. 'r7k2').");
                return Ok(json!({"success": false, "error": err}));
            }
            let timeout_s = args.get("timeout_s").and_then(|v| v.as_u64()).unwrap_or(DEFAULT_TIMEOUT_S);
            let timeout = timeout_s.clamp(1, MAX_TIMEOUT_S);

            let Some(cmd) = find_cli() else {
                return Ok(json!({"success": false, "error":
                    "browser-harness is missing from Hermes's Python environment. Run `hermes update` to re-sync it."}));
            };

            // Named sessions get their own daemon/browser (BU_NAME), hermes parity.
            let mut envs: Vec<(String, String)> = Vec::new();
            if !session.is_empty() {
                envs.push(("BU_NAME".into(), session.to_string()));
            }
            match run_cli(&cmd, code, &envs, timeout).await {
                Ok(out) => Ok(out),
                Err(e) => Ok(json!({"success": false, "error": format!("Failed to launch browser-use CLI: {e}")})),
            }
        })
        .toolset("browser-use")
        .emoji("🌐")
        .check_fn(|| if find_cli().is_some() { crate::tools::ToolAvailability::Available } else { crate::tools::ToolAvailability::unavailable("browser-harness is not importable") })
        .build()
        .expect("browser_exec builds")
}

fn valid_session(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Run the CLI in its own process group; feed `code` on stdin; kill the group on timeout.
async fn run_cli(
    cmd: &[String],
    code: &str,
    extra_env: &[(String, String)],
    timeout_s: u64,
) -> Result<serde_json::Value> {
    let mut cmd_build = tokio::process::Command::new(&cmd[0]);
    cmd_build
        .args(&cmd[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in extra_env {
        cmd_build.env(k, v);
    }
    #[cfg(unix)]
    cmd_build.process_group(0);
    let mut child = cmd_build.spawn()?;
    use tokio::io::AsyncWriteExt;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(code.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(timeout_s), child.wait_with_output())
        .await;
    match output {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut result = json!({
                "success": out.status.success(),
                "exit_code": out.status.code().unwrap_or(-1),
                "output": stdout,
            });
            let stderr = stderr.trim();
            if !stderr.is_empty() {
                let capped: String = stderr.chars().take(STDERR_CAP_CHARS).collect();
                result["stderr"] = if stderr.chars().count() > STDERR_CAP_CHARS {
                    json!(format!("{capped}\n… (stderr truncated)"))
                } else {
                    json!(capped)
                };
            }
            Ok(result)
        }
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Ok(json!({"success": false, "error":
            format!("browser-use exec timed out after {timeout_s}s. The daemon may still be working; retry with a larger timeout_s (max {MAX_TIMEOUT_S}), or split the work into several calls that append to workspace files — anything already written to the workspace is preserved.")})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_validation() {
        assert!(valid_session("r7k2"));
        assert!(valid_session("a-b_c9"));
        assert!(!valid_session(""));
        assert!(!valid_session("-bad"));
        assert!(!valid_session("bad name"));
        assert!(!valid_session(&"x".repeat(65)));
    }

    #[test]
    fn timeout_clamp_matches_hermes() {
        assert_eq!(0u64.clamp(1, MAX_TIMEOUT_S), 1);
        assert_eq!(99999u64.clamp(1, MAX_TIMEOUT_S), MAX_TIMEOUT_S);
    }

    #[tokio::test]
    async fn missing_harness_reports_install_hint() {
        // On a machine without browser_harness, the tool answers with hermes' install hint.
        if find_cli().is_some() {
            return; // environment has the harness; skip negative test
        }
        let t = browser_exec_tool();
        let out = (t.handler)(json!({"code": "print(1)"}), tool_ctx()).await;
        let out = out.unwrap();
        assert_eq!(out["success"], false);
        assert!(out["error"].as_str().unwrap().contains("browser-harness is missing"));
    }

    fn tool_ctx() -> Arc<ToolContext> {
        std::sync::Arc::new(crate::tools::ToolContext::new())
    }
}
