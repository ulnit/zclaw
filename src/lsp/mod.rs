//! LSP engine for ulnclaw — port of hermes `agent/lsp/`.
//!
//! Modules:
//! - `protocol`: JSON-RPC 2.0 framing (Content-Length headers, 8 KiB/64 MiB caps)
//! - `workspace`: git-worktree gate, project-root resolution, trust
//! - `compat`: tsconfig/pyright deferral gates
//! - `servers`: the registry of built-in language servers
//! - `install`: auto-install recipes (npm/go/pip) into an ulnclaw staging dir
//! - `client`: the stateful client (spawn, initialize, didOpen/didChange/didSave, diagnostics)
//! - `manager`: the service (per-root processes, broken marks, restart budget, check_file)
//! - `edit_check`: write-budget gating for post-write checks
//! - `deferred`: verdicts delivered after the tool result
//! - `noise`/`range_shift`/`sync_diagnostics`/`eventlog`: filters and plumbing

pub mod cli;
pub mod client;
pub mod compat;
pub mod config;
pub mod deferred;
pub mod edit_check;
pub mod eventlog;
pub mod install;
pub mod manager;
pub mod noise;
pub mod protocol;
pub mod reporter;
pub mod range_shift;
pub mod servers;
pub mod sync_diagnostics;
pub mod workspace;

pub use manager::LspService;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_resolves_rust_files() {
        let svc = LspService::new(config::LspConfig::default());
        let def = svc.server_for_file("/repo/lib.rs").expect("rust-analyzer matches .rs");
        assert_eq!(def.server_id, "rust-analyzer");
    }

    #[test]
    fn protocol_roundtrip_smoke() {
        let msg = protocol::make_request(1, "initialize", serde_json::json!({}));
        let bytes = protocol::encode_message(&msg);
        let mut cur = std::io::Cursor::new(bytes);
        let read = protocol::read_message(&mut cur).unwrap().unwrap();
        assert_eq!(read["method"], "initialize");
    }
}
