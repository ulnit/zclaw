//! Auto-installation of LSP server binaries.
//!
//! Port of hermes `agent/lsp/install.py`. Installs go to an ulnclaw-owned
//! staging dir, `<config_home>/lsp/bin/`, so the user's global toolchain stays
//! untouched. Strategies: `auto` (install with the best available package
//! manager), `manual`/`off` (probe only).

use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::config::lsp_config_home;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Strategy {
    Npm,
    Go,
    Pip,
    Manual,
}

#[derive(Debug, Clone)]
pub struct Recipe {
    pub strategy: Strategy,
    pub pkg: String,
    pub bin: String,
    pub extra_pkgs: Vec<String>,
}

fn npm(pkg: &str, bin: &str) -> Recipe {
    Recipe { strategy: Strategy::Npm, pkg: pkg.into(), bin: bin.into(), extra_pkgs: vec![] }
}
fn npm_with(pkg: &str, bin: &str, extra: &[&str]) -> Recipe {
    Recipe { strategy: Strategy::Npm, pkg: pkg.into(), bin: bin.into(), extra_pkgs: extra.iter().map(|s| s.to_string()).collect() }
}
fn go(pkg: &str, bin: &str) -> Recipe {
    Recipe { strategy: Strategy::Go, pkg: pkg.into(), bin: bin.into(), extra_pkgs: vec![] }
}
fn pip(pkg: &str, bin: &str) -> Recipe {
    Recipe { strategy: Strategy::Pip, pkg: pkg.into(), bin: bin.into(), extra_pkgs: vec![] }
}
fn manual(bin: &str) -> Recipe {
    Recipe { strategy: Strategy::Manual, pkg: String::new(), bin: bin.into(), extra_pkgs: vec![] }
}

/// TypeScript 7+ is the Go-native port and ships no `lib/tsserver.js`, so JS-based
/// servers cannot load it as their SDK.
pub const TYPESCRIPT_SDK_PKG: &str = "typescript@6.0.3";

/// Recipe key → recipe. After install we look for `bin` in `<home>/lsp/bin/`
/// first, then on PATH. Every installer spec is an exact version.
pub fn install_recipes() -> &'static HashMap<String, Recipe> {
    static RECIPES: OnceLock<HashMap<String, Recipe>> = OnceLock::new();
    RECIPES.get_or_init(|| {
        let mut m = HashMap::new();
        m.insert("ty".into(), pip("ty==0.0.112", "ty"));
        m.insert("pyright".into(), npm("pyright@1.1.414", "pyright-langserver"));
        m.insert("tsrs".into(), npm("tsrs@7.1.0-beta.tsrs3", "tsrs"));
        m.insert(
            "typescript-language-server".into(),
            npm_with("typescript-language-server@6.0.2", "typescript-language-server", &[TYPESCRIPT_SDK_PKG]),
        );
        m.insert(
            "@vue/language-server".into(),
            npm_with("@vue/language-server@2.2.12", "vue-language-server", &[TYPESCRIPT_SDK_PKG]),
        );
        m.insert("svelte-language-server".into(), npm("svelte-language-server@0.18.5", "svelteserver"));
        m.insert("@astrojs/language-server".into(), npm("@astrojs/language-server@2.17.3", "astro-ls"));
        m.insert("yaml-language-server".into(), npm("yaml-language-server@2.0.0", "yaml-language-server"));
        m.insert("bash-language-server".into(), npm("bash-language-server@5.8.1", "bash-language-server"));
        m.insert("intelephense".into(), npm("intelephense@1.18.5", "intelephense"));
        m.insert(
            "dockerfile-language-server-nodejs".into(),
            npm("dockerfile-language-server-nodejs@0.15.0", "docker-langserver"),
        );
        m.insert("gopls".into(), go("golang.org/x/tools/gopls@v0.24.0", "gopls"));
        m.insert("rust-analyzer".into(), manual("rust-analyzer"));
        m.insert("clangd".into(), manual("clangd"));
        m.insert("lua-language-server".into(), manual("lua-language-server"));
        m.insert("laravel-lsp".into(), manual("laravel-lsp"));
        m.insert("powershell".into(), manual("pwsh"));
        m
    })
}

/// server_id → install-recipe key, where the two differ.
pub fn recipe_pkg_for(server_id: &str) -> &str {
    match server_id {
        "vue-language-server" => "@vue/language-server",
        "astro-language-server" => "@astrojs/language-server",
        "dockerfile-ls" => "dockerfile-language-server-nodejs",
        "typescript" => "typescript-language-server",
        other => other,
    }
}

/// Return (and create) the ulnclaw-owned bin staging dir for LSP servers.
pub fn lsp_bin_dir() -> PathBuf {
    let p = lsp_config_home().join("lsp").join("bin");
    let _ = std::fs::create_dir_all(&p);
    p
}

fn is_windows() -> bool {
    cfg!(target_os = "windows")
}

const WINDOWS_WRAPPER_SUFFIXES: [&str; 3] = [".cmd", ".exe", ".bat"];

/// Platform-native executable candidates for a staged binary, most runnable first.
/// On Windows `.cmd`/`.exe`/`.bat` wrappers come BEFORE the bare name.
fn native_binary_candidates(base: &Path, is_win: bool) -> Vec<PathBuf> {
    if !is_win {
        return vec![base.to_path_buf()];
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let base_lower = base.to_string_lossy().to_lowercase();
    let base_ext = base.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase()));
    for s in WINDOWS_WRAPPER_SUFFIXES {
        // a base already carrying this suffix must not be doubled (tool.exe + ".exe")
        if base_ext.as_deref() == Some(s) {
            continue;
        }
        let mut os = base.as_os_str().to_os_string();
        os.push(s);
        let c = PathBuf::from(os);
        let c_lower = c.to_string_lossy().to_lowercase();
        if c_lower != base_lower && !out.iter().any(|e| e.to_string_lossy().to_lowercase() == c_lower) {
            out.push(c);
        }
    }
    if !out.iter().any(|e| e == base) {
        out.push(base.to_path_buf());
    }
    out
}

fn first_existing(bases: &[PathBuf], is_win: bool) -> Option<PathBuf> {
    for base in bases {
        for c in native_binary_candidates(base, is_win) {
            if c.exists() {
                return Some(c);
            }
        }
    }
    None
}

fn npm_bin_dir() -> PathBuf {
    lsp_bin_dir().parent().map(|p| p.join("node_modules").join(".bin")).unwrap_or_else(lsp_bin_dir)
}

fn executable_exists(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(path) {
            Ok(md) => md.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Probe the staging dir (+ npm's bin dir on Windows) then PATH for a binary named `name`.
pub fn existing_binary(name: &str) -> Option<String> {
    existing_binary_os(name, is_windows())
}

fn existing_binary_os(name: &str, is_win: bool) -> Option<String> {
    let mut bases = vec![lsp_bin_dir().join(name)];
    if is_win {
        bases.push(npm_bin_dir().join(name));
    }
    for base in &bases {
        for staged in native_binary_candidates(base, is_win) {
            if staged.exists() && executable_exists(&staged) {
                return Some(staged.to_string_lossy().into_owned());
            }
        }
    }
    // PATH probe (Windows: wrapper suffixes first).
    let suffixes: &[&str] = if is_win { &[".cmd", ".exe", ".bat", ""] } else { &[""] };
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for s in suffixes {
                let mut os = dir.join(name).into_os_string();
                os.push(s);
                let candidate = PathBuf::from(os);
                if candidate.exists() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

fn run_installer(tool: &str, pkg: &str, cmd: &[String], timeout_secs: u64, env: Option<&std::collections::HashMap<String, String>>) -> bool {
    let program = &cmd[0];
    let output = std::process::Command::new(program)
        .args(&cmd[1..])
        .env_clear()
        .envs(env.unwrap_or(&Default::default()))
        .stdin(std::process::Stdio::null())
        .output();
    let output = match output {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[install] {tool} install errored for {pkg}: {e}");
            return false;
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        eprintln!("[install] {tool} install failed for {pkg}: {}", &detail[..detail.len().min(500)]);
        return false;
    }
    true
}

fn link_into_bin(target: &Path) -> String {
    let link = lsp_bin_dir().join(target.file_name().unwrap_or_default());
    if !link.exists() {
        #[cfg(unix)]
        {
            if std::os::unix::fs::symlink(target, &link).is_err() {
                let _ = std::fs::copy(target, &link);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::copy(target, &link);
        }
    }
    if link.exists() {
        link.to_string_lossy().into_owned()
    } else {
        target.to_string_lossy().into_owned()
    }
}

fn node_pm_argv(pm: &str, staging: &str) -> Vec<String> {
    match pm {
        "npm" => vec!["install".into(), "--prefix".into(), staging.into(), "--silent".into(), "--no-fund".into(), "--no-audit".into()],
        "pnpm" => vec!["add".into(), "--dir".into(), staging.into()],
        "yarn" => vec!["--cwd".into(), staging.into(), "add".into()],
        _ => vec![],
    }
}

/// `lsp.package_manager` from config (npm default); an unknown value fails closed (`None`).
fn node_package_manager() -> Option<String> {
    let pm = super::config::lsp_package_manager();
    match pm.as_str() {
        "npm" | "pnpm" | "yarn" => Some(pm),
        _ => {
            eprintln!("[install] lsp.package_manager={pm:?} is not one of npm/pnpm/yarn; skipping install");
            None
        }
    }
}

fn install_npm(pkg: &str, bin_name: &str, extra_pkgs: &[String]) -> Option<String> {
    let pm = node_package_manager()?;
    let pm_bin = existing_binary(&pm).or_else(|| which_in_path(&pm))?;
    let staging = lsp_bin_dir().parent()?.to_path_buf();
    let mut cmd = vec![pm_bin];
    cmd.extend(node_pm_argv(&pm, &staging.to_string_lossy()));
    cmd.push(pkg.to_string());
    for extra in extra_pkgs {
        cmd.push(extra.clone());
    }
    // Package install scripts are third-party code: scrubbed env, never our credentials.
    let env = scrubbed_env();
    if !run_installer(&pm, pkg, &cmd, 300, Some(&env)) {
        return None;
    }
    let found = first_existing(&[staging.join("node_modules").join(".bin").join(bin_name)], is_windows())?;
    // npm's Windows wrappers resolve their payload via %~dp0\..\<pkg>, so a copy or
    // symlink in lsp/bin/ points at nothing; use them where npm put them.
    if is_windows() {
        let lower = found.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        if lower == "cmd" || lower == "bat" {
            return Some(found.to_string_lossy().into_owned());
        }
    }
    Some(link_into_bin(&found))
}

fn which_in_path(name: &str) -> Option<String> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(name);
        if candidate.exists() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn scrubbed_env() -> HashMap<String, String> {
    // Scrubbed env for third-party install scripts: no provider keys or tokens.
    let mut env = HashMap::new();
    for key in ["PATH", "HOME", "USERPROFILE", "TEMP", "TMP", "TMPDIR", "SystemRoot", "COMSPEC", "PATHEXT", "APPDATA", "LOCALAPPDATA", "LANG", "LC_ALL"] {
        if let Some(v) = std::env::var_os(key) {
            env.insert(key.to_string(), v.to_string_lossy().into_owned());
        }
    }
    env
}

fn install_go(pkg: &str, bin_name: &str) -> Option<String> {
    let go = which_in_path("go")?;
    let staging = lsp_bin_dir();
    let mut env = scrubbed_env();
    env.insert("GOBIN".into(), staging.to_string_lossy().into_owned());
    let cmd = vec![go, "install".into(), pkg.to_string()];
    if !run_installer("go", pkg, &cmd, 600, Some(&env)) {
        return None;
    }
    let bin_path = if is_windows() {
        let mut os = staging.join(bin_name).into_os_string();
        os.push(".exe");
        PathBuf::from(os)
    } else {
        staging.join(bin_name)
    };
    if bin_path.exists() {
        Some(bin_path.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn install_pip(pkg: &str, bin_name: &str) -> Option<String> {
    // Provision a Python server in its own venv under the staging dir.
    let venv_dir = lsp_bin_dir().parent()?.join("py").join(bin_name);
    let python = which_in_path("python3").or_else(|| which_in_path("python"))?;
    if !venv_dir.join("pyvenv.cfg").exists() {
        let cmd = vec![python.clone(), "-m".into(), "venv".into(), venv_dir.to_string_lossy().into_owned()];
        if !run_installer("pip", pkg, &cmd, 120, Some(&scrubbed_env())) {
            return None;
        }
    }
    let pip_bin = venv_dir.join("bin").join("pip");
    let cmd = vec![pip_bin.to_string_lossy().into_owned(), "install".into(), "-q".into(), pkg.to_string()];
    if !run_installer("pip", pkg, &cmd, 300, Some(&scrubbed_env())) {
        return None;
    }
    let bin_path = venv_dir.join("bin").join(bin_name);
    if bin_path.exists() {
        return Some(link_into_bin(&bin_path));
    }
    None
}

fn do_install(pkg: &str) -> Option<String> {
    let recipes = install_recipes();
    let recipe = match recipes.get(pkg) {
        Some(r) => r.clone(),
        None => return which_in_path(pkg), // not in our registry — best-effort PATH probe
    };
    if let Some(existing) = existing_binary(&recipe.bin) {
        return Some(existing);
    }
    match recipe.strategy {
        Strategy::Manual => None,
        Strategy::Npm => install_npm(&recipe.pkg, &recipe.bin, &recipe.extra_pkgs),
        Strategy::Go => install_go(&recipe.pkg, &recipe.bin),
        Strategy::Pip => install_pip(&recipe.pkg, &recipe.bin),
    }
}

fn install_results() -> &'static Mutex<HashMap<String, Option<String>>> {
    static RESULTS: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    RESULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Try to install `pkg`; return the binary path or `None`.
/// Only `"auto"` installs; `"manual"`/`"off"` just probe for an existing binary.
/// Results are cached per package.
pub fn try_install(pkg: &str, strategy: &str) -> Option<String> {
    if strategy != "auto" {
        let bin = install_recipes().get(pkg).map(|r| r.bin.clone()).unwrap_or_else(|| pkg.to_string());
        return existing_binary(&bin);
    }
    let cache = install_results();
    if let Some(hit) = cache.lock().ok()?.get(pkg) {
        return hit.clone();
    }
    let result = do_install(pkg);
    if let Ok(mut c) = cache.lock() {
        c.insert(pkg.to_string(), result.clone());
    }
    return result;
}

/// Return `installed`, `missing`, or `manual-only` (spawns nothing).
pub fn detect_status(pkg: &str) -> &'static str {
    let bin = install_recipes().get(pkg).map(|r| r.bin.as_str()).unwrap_or(pkg);
    if existing_binary(bin).is_some() {
        return "installed";
    }
    match install_recipes().get(pkg) {
        Some(r) if r.strategy == Strategy::Manual => "manual-only",
        _ => "missing",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_all_builtins() {
        let r = install_recipes();
        for key in [
            "ty", "pyright", "tsrs", "typescript-language-server", "@vue/language-server",
            "svelte-language-server", "@astrojs/language-server", "yaml-language-server",
            "bash-language-server", "intelephense", "dockerfile-language-server-nodejs", "gopls",
            "rust-analyzer", "clangd", "lua-language-server", "laravel-lsp", "powershell",
        ] {
            assert!(r.contains_key(key), "missing recipe {key}");
        }
    }

    #[test]
    fn recipe_aliases_map() {
        assert_eq!(recipe_pkg_for("vue-language-server"), "@vue/language-server");
        assert_eq!(recipe_pkg_for("astro-language-server"), "@astrojs/language-server");
        assert_eq!(recipe_pkg_for("dockerfile-ls"), "dockerfile-language-server-nodejs");
        assert_eq!(recipe_pkg_for("typescript"), "typescript-language-server");
        assert_eq!(recipe_pkg_for("gopls"), "gopls");
    }

    #[test]
    fn manual_recipes_are_manual() {
        let r = install_recipes();
        assert_eq!(r["rust-analyzer"].strategy, Strategy::Manual);
        assert_eq!(r["clangd"].strategy, Strategy::Manual);
        assert_eq!(r["gopls"].strategy, Strategy::Go);
        assert_eq!(r["ty"].strategy, Strategy::Pip);
    }

    #[test]
    fn windows_candidates_put_wrappers_first() {
        let base = Path::new("/staging/pyright-langserver");
        let cands = native_binary_candidates(base, true);
        assert_eq!(cands.len(), 4);
        assert!(cands[0].to_string_lossy().ends_with(".cmd"));
        assert!(cands[3].to_string_lossy().ends_with("pyright-langserver"));
        // dedupe: a base already ending in .exe must not repeat
        let base_exe = Path::new("/staging/tool.exe");
        let cands2 = native_binary_candidates(base_exe, true);
        assert_eq!(cands2.len(), 3);
    }

    #[test]
    fn npm_argv_per_manager() {
        assert!(node_pm_argv("npm", "/st").contains(&"--prefix".to_string()));
        assert_eq!(node_pm_argv("pnpm", "/st")[0], "add");
        assert_eq!(node_pm_argv("yarn", "/st")[0], "--cwd");
    }
}
