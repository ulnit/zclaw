//! `ulnclaw lsp` subcommand surface.
//!
//! Verbatim port of hermes `agent/lsp/cli.py`: status / list / install /
//! install-all / restart / which. Enable/disable live in config
//! (`lsp.enabled`), not as subcommands — same as hermes.

use super::install::{self, Strategy};
use super::LspService;

#[derive(clap::Subcommand, Debug)]
pub enum LspArgs {
    /// Show LSP service status
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List supported language servers
    List {
        /// Only show servers whose binary is currently available
        #[arg(long)]
        installed_only: bool,
    },
    /// Install a server binary
    Install { server: String },
    /// Install every server with a known auto-install recipe
    InstallAll {
        /// Even attempt servers marked manual-install (best effort)
        #[arg(long)]
        include_manual: bool,
    },
    /// Tear down running LSP clients (next edit re-spawns)
    Restart,
    /// Print binary path for a server
    Which { server: String },
}

pub fn dispatch(args: LspArgs) -> i32 {
    match args {
        LspArgs::Status { json } => status_cmd(json),
        LspArgs::List { installed_only } => list_cmd(installed_only),
        LspArgs::Install { server } => install_cmd(&server),
        LspArgs::InstallAll { include_manual } => install_all_cmd(include_manual),
        LspArgs::Restart => restart_cmd(),
        LspArgs::Which { server } => which_cmd(&server),
    }
}

fn status_cmd(json: bool) -> i32 {
    let svc = LspService::from_env();
    let st = svc.status();
    if json {
        println!("{}", serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".into()));
        return 0;
    }
    let service = &st["service"];
    let enabled = service["enabled"].as_bool().unwrap_or(false);
    println!("LSP Service");
    println!("===========");
    println!("  enabled:         {enabled}");
    println!("  wait_mode:       {}", service["wait_mode"].as_str().unwrap_or("auto"));
    println!("  wait_timeout:    {}s", service["wait_timeout"].as_f64().unwrap_or(0.0));
    println!("  install_strategy:{}", service["install_strategy"].as_str().unwrap_or("auto"));
    let mut active = 0usize;
    if let Some(servers) = service["servers"].as_array() {
        for s in servers {
            if let Some(run) = s["running"].as_array() {
                active += run.len();
                for r in run {
                    println!(
                        "    - {:<20} state={:<10} root={}",
                        s["id"].as_str().unwrap_or("?"),
                        r["state"].as_str().unwrap_or("?"),
                        r["root"].as_str().unwrap_or("?")
                    );
                }
            }
        }
    }
    if active > 0 {
        println!("  active clients:  {active}");
    } else {
        println!("  active clients:  none");
    }
    // Sidecar gaps the registry table can't show (bash-language-server -> shellcheck).
    let warnings = backend_warnings();
    if !warnings.is_empty() {
        println!();
        println!("Backend warnings");
        println!("================");
        for w in &warnings {
            println!("  ! {w}");
        }
    }
    println!();
    println!("Registered Servers");
    println!("==================");
    if let Some(registry) = st["registry"].as_array() {
        for s in registry {
            let status = s["binary_status"].as_str().unwrap_or("missing");
            let marker = match status {
                "installed" => "\u{2713}",
                "manual-only" => "?",
                _ => "\u{b7}",
            };
            let mut exts: Vec<&str> = s["extensions"].as_array().map(|a| a.iter().filter_map(|e| e.as_str()).collect()).unwrap_or_default();
            let mut ext_summary = exts.iter().take(5).copied().collect::<Vec<_>>().join(", ");
            if exts.len() > 5 {
                ext_summary.push_str(&format!(", \u{2026} (+{})", exts.len() - 5));
            }
            exts.clear();
            println!("  {marker} {:<24} [{:<11}] {ext_summary}", s["server_id"].as_str().unwrap_or("?"), status);
            if let Some(desc) = s["description"].as_str() {
                if !desc.is_empty() {
                    println!("      {desc}");
                }
            }
        }
    }
    0
}

/// Notes about missing sidecar tools that make a server spawn fine but emit nothing.
fn backend_warnings() -> Vec<String> {
    let mut out = Vec::new();
    if install::existing_binary("bash-language-server").is_some() {
        let shellcheck = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|d| d.join("shellcheck").exists()))
            .unwrap_or(false);
        if !shellcheck {
            out.push(
                "bash-language-server is installed but shellcheck is missing \u{2014} diagnostics will be empty (apt: shellcheck, brew: shellcheck, scoop: shellcheck)."
                    .to_string(),
            );
        }
    }
    out
}

fn list_cmd(installed_only: bool) -> i32 {
    let svc = LspService::from_env();
    let st = svc.status();
    if let Some(servers) = st["service"]["servers"].as_array() {
        for s in servers {
            let inst = s["install"].as_str().unwrap_or("?");
            if installed_only && inst != "installed" {
                continue;
            }
            println!(
                "{:<24} [{:<11}] {}",
                s["id"].as_str().unwrap_or("?"),
                inst,
                s["extensions"].as_array()
                    .map(|a| a.iter().filter_map(|e| e.as_str()).collect::<Vec<_>>().join(","))
                    .unwrap_or_default()
            );
        }
    }
    0
}

fn install_cmd(server: &str) -> i32 {
    let recipes = install::install_recipes();
    let Some(r) = recipes.get(server) else {
        eprintln!("unknown server: {server}");
        return 1;
    };
    if install::detect_status(install::recipe_pkg_for(server)) == "installed" {
        println!("{server} already installed");
        return 0;
    }
    if r.strategy == Strategy::Manual {
        eprintln!("{server} is manual-install; see the install notes");
        return 1;
    }
    println!("installing {server} (pkg={}) ...", r.pkg);
    match install::try_install(&r.pkg, "auto") {
        Some(_) => {
            println!("installed {server}");
            0
        }
        None => {
            eprintln!("install {server} failed");
            1
        }
    }
}

fn install_all_cmd(include_manual: bool) -> i32 {
    let svc = LspService::from_env();
    let st = svc.status();
    let recipes = install::install_recipes();
    let mut rc = 0;
    if let Some(registry) = st["registry"].as_array() {
        for s in registry {
            let id = s["server_id"].as_str().unwrap_or("");
            let pkg = install::recipe_pkg_for(id);
            let Some(r) = recipes.get(pkg) else { continue };
            if r.strategy == Strategy::Manual && !include_manual {
                continue;
            }
            if install::detect_status(pkg) == "installed" {
                println!("  {:<24} already installed", id);
                continue;
            }
            print!("  installing {} (pkg={}) ... ", id, pkg);
            use std::io::Write;
            let _ = std::io::stdout().flush();
            match install::try_install(&r.pkg, "auto") {
                Some(_) => println!("ok"),
                None => {
                    println!("FAILED");
                    rc = 1;
                }
            }
        }
    }
    rc
}

fn restart_cmd() -> i32 {
    let svc = LspService::from_env();
    svc.shutdown_all();
    println!("LSP service shut down. Next edit will respawn clients.");
    0
}

fn which_cmd(server: &str) -> i32 {
    let recipes = install::install_recipes();
    let bin = recipes.get(server).map(|r| r.bin.clone()).unwrap_or_else(|| server.to_string());
    match install::existing_binary(&bin).or_else(|| install::existing_binary(server)) {
        Some(p) => {
            println!("{p}");
            0
        }
        None => {
            eprintln!("{server}: not installed");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_matches_extension() {
        let svc = LspService::from_env();
        let def = svc.server_for_file("/x/a.rs").unwrap();
        assert_eq!(def.server_id, "rust-analyzer");
    }
}
