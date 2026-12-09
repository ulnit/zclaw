//! Server registry — per-language LSP server definitions.
//!
//! Port of hermes `agent/lsp/servers.py`. Each `ServerDef` matches files (by
//! extension or basename for extensionless files like `Dockerfile`), resolves a
//! project root, and assembles the spawn command.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::compat::{project_configures_pyright, tsconfig_needs_typescript6};
use super::config::LspConfig;
use super::install::existing_binary;
use super::workspace::nearest_root;

fn language_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: std::sync::OnceLock<HashMap<&'static str, &'static str>> = std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        let groups: &[(&str, &[&str])] = &[
            ("python", &[".py", ".pyi"]),
            ("typescript", &[".ts", ".mts", ".cts"]),
            ("typescriptreact", &[".tsx"]),
            ("javascript", &[".js", ".mjs", ".cjs"]),
            ("javascriptreact", &[".jsx"]),
            ("vue", &[".vue"]),
            ("svelte", &[".svelte"]),
            ("astro", &[".astro"]),
            ("go", &[".go"]),
            ("rust", &[".rs"]),
            ("ruby", &[".rb", ".rake", ".gemspec", ".ru"]),
            ("c", &[".c", ".h"]),
            ("cpp", &[".cc", ".cpp", ".cxx", ".hh", ".hpp", ".hxx"]),
            ("csharp", &[".cs", ".csx"]),
            ("fsharp", &[".fs", ".fsi", ".fsx"]),
            ("swift", &[".swift"]),
            ("java", &[".java"]),
            ("kotlin", &[".kt", ".kts"]),
            ("yaml", &[".yaml", ".yml"]),
            ("json", &[".json"]),
            ("jsonc", &[".jsonc"]),
            ("lua", &[".lua"]),
            ("php", &[".php"]),
            ("blade", &[".blade.php"]),
            ("prisma", &[".prisma"]),
            ("dart", &[".dart"]),
            ("ocaml", &[".ml", ".mli"]),
            ("shellscript", &[".sh", ".bash", ".zsh"]),
            ("terraform", &[".tf", ".tfvars"]),
            ("latex", &[".tex"]),
            ("bibtex", &[".bib"]),
            ("gleam", &[".gleam"]),
            ("clojure", &[".clj", ".cljc", ".edn"]),
            ("clojurescript", &[".cljs"]),
            ("nix", &[".nix"]),
            ("typst", &[".typ", ".typc"]),
            ("haskell", &[".hs", ".lhs"]),
            ("julia", &[".jl"]),
            ("elixir", &[".ex", ".exs"]),
            ("zig", &[".zig", ".zon"]),
            ("dockerfile", &[".dockerfile"]),
            ("powershell", &[".ps1", ".psm1", ".psd1"]),
        ];
        let mut m = HashMap::new();
        for (lang, exts) in groups {
            for e in *exts {
                m.insert(*e, *lang);
            }
        }
        m
    })
}

/// LSP `languageId` for `textDocument/didOpen`.
pub fn language_by_ext(ext: &str) -> Option<&'static str> {
    language_map().get(ext).copied()
}

/// Lower-cased extension (compound ones first), or the full basename when
/// extensionless (`Dockerfile`).
pub fn file_ext_or_basename(path: &str) -> String {
    let base = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    let lower = base.to_lowercase();
    if lower.ends_with(".blade.php") {
        return ".blade.php".to_string();
    }
    let ext = Path::new(&base)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if ext.is_empty() {
        base
    } else {
        ext
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub command: Vec<String>,
    pub workspace_root: String,
    pub cwd: String,
    pub env: HashMap<String, String>,
    pub initialization_options: serde_json::Value,
    pub seed_diagnostics_on_first_push: bool,
}

impl SpawnSpec {
    pub fn new(command: Vec<String>, root: &str, cwd: &str) -> Self {
        Self {
            command,
            workspace_root: root.to_string(),
            cwd: cwd.to_string(),
            env: HashMap::new(),
            initialization_options: serde_json::Value::Null,
            seed_diagnostics_on_first_push: false,
        }
    }
}

/// User policy passed into `ServerDef::build_spawn`.
#[derive(Debug, Clone)]
pub struct ServerContext {
    pub workspace_root: String,
    pub install_strategy: String,
    pub binary_overrides: HashMap<String, Vec<String>>,
    /// `lsp.servers.<id>.*` entries (command/args pins) — hermes _binary_overrides source.
    pub servers: HashMap<String, HashMap<String, String>>,
    pub env_overrides: HashMap<String, HashMap<String, String>>,
    pub init_overrides: HashMap<String, serde_json::Value>,
    /// Whether the server may load code the project ships. Defaults closed.
    pub trusted: bool,
}

impl ServerContext {
    pub fn from_config(cfg: &LspConfig, workspace_root: &str) -> Self {
        Self {
            workspace_root: workspace_root.to_string(),
            install_strategy: cfg.install_strategy.clone(),
            binary_overrides: cfg.binary_overrides.clone(),
            servers: cfg.servers.clone(),
            env_overrides: cfg.env_overrides.clone(),
            init_overrides: cfg.init_overrides.clone(),
            trusted: false,
        }
    }
}

#[derive(Clone)]
pub struct ServerDef {
    pub server_id: &'static str,
    pub extensions: &'static [&'static str],
    pub description: &'static str,
    pub seed_first_push: bool,
    pub multi_root: bool,
    pub language_id: &'static str,
    pub defers_to: &'static str,
    pub resolve_root: fn(&str) -> Option<PathBuf>,
    pub build_spawn: fn(&str, &ServerContext) -> Option<SpawnSpec>,
    pub declines: Option<fn(&str) -> bool>,
}

impl std::fmt::Debug for ServerDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerDef")
            .field("server_id", &self.server_id)
            .field("extensions", &self.extensions)
            .finish()
    }
}

impl ServerDef {
    pub fn matches(&self, file_path: &str) -> bool {
        self.extensions.contains(&file_ext_or_basename(file_path).as_str())
    }
}

// ---- binary resolution ----

/// The bin name a server id installs as.
pub fn recipe_bin_for(server_id: &str) -> &str {
    match server_id {
        "astro-language-server" => "astro-ls",
        "dockerfile-ls" => "docker-langserver",
        "vue-language-server" => "vue-language-server",
        other => other,
    }
}

fn find_binary(server_id: &str, ctx: &ServerContext) -> Option<String> {
    if let Some(argv) = ctx.binary_overrides.get(server_id) {
        if let Some(first) = argv.first() {
            return Some(first.clone());
        }
    }
    existing_binary(recipe_bin_for(server_id))
}

/// Probe several binary names (hermes `which=(a, b, ...)`): first hit wins.
fn find_binary_any(names: &[&str], ctx: &ServerContext) -> Option<String> {
    for n in names {
        if let Some(b) = find_binary(n, ctx) {
            return Some(b);
        }
    }
    None
}

// ---- root resolvers ----

fn root_python(file: &str) -> Option<PathBuf> {
    nearest_root(
        file,
        &[
            "pyproject.toml",
            "setup.py",
            "requirements.txt",
            "Pipfile",
            "poetry.lock",
            "uv.lock",
            "manage.py",
        ],
        &[],
        None,
    )
}

fn root_typescript(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["package.json"], &["deno.json", "deno.jsonc"], None)
}

fn root_deno(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["deno.json", "deno.jsonc"], &[], None)
}

fn root_rust(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["Cargo.toml"], &[], None)
}

fn root_go(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["go.mod"], &[], None)
}

fn root_package_json(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["package.json"], &[], None)
}

fn root_any(_file: &str) -> Option<PathBuf> {
    None
}

// ---- spawn builders ----

fn spawn_ty(_root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("ty", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "server".into()], &ctx.workspace_root, &ctx.workspace_root);
    apply_overrides("ty", &mut spec, ctx);
    Some(spec)
}

fn spawn_pyright(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("pyright", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("pyright", &mut spec, ctx);
    Some(spec)
}

fn spawn_tsrs(_root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("tsrs", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "server".into()], &ctx.workspace_root, &ctx.workspace_root);
    apply_overrides("tsrs", &mut spec, ctx);
    Some(spec)
}

fn spawn_tsls(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    // Pinned `lsp.servers.typescript.command` wins over the probe.
    if let Some(pinned) = ctx.servers.get("typescript").and_then(|c| c.get("command")) {
        let mut cmd = vec![pinned.clone()];
        if let Some(a) = ctx.servers.get("typescript").and_then(|c| c.get("args")) {
            if !a.is_empty() {
                cmd.extend(shell_split(a));
            }
        }
        let mut spec = SpawnSpec::new(cmd, root, &ctx.workspace_root);
        apply_overrides("typescript", &mut spec, ctx);
        return Some(spec);
    }
    let bin = find_binary("typescript-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("typescript", &mut spec, ctx);
    Some(spec)
}

fn spawn_vue(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    if let Some(pinned) = ctx.servers.get("vue-language-server").and_then(|c| c.get("command")) {
        let mut cmd = vec![pinned.clone()];
        if let Some(a) = ctx.servers.get("vue-language-server").and_then(|c| c.get("args")) {
            if !a.is_empty() {
                cmd.extend(shell_split(a));
            }
        }
        let mut spec = SpawnSpec::new(cmd, root, &ctx.workspace_root);
        apply_overrides("vue-language-server", &mut spec, ctx);
        return Some(spec);
    }
    let bin = find_binary("vue-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("vue-language-server", &mut spec, ctx);
    Some(spec)
}

fn spawn_svelte(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("svelte-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("svelte-language-server", &mut spec, ctx);
    Some(spec)
}

fn spawn_astro(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("astro-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("astro-language-server", &mut spec, ctx);
    Some(spec)
}

fn spawn_yaml(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("yaml-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("yaml-language-server", &mut spec, ctx);
    Some(spec)
}

fn spawn_bash(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("bash-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "start".into()], root, &ctx.workspace_root);
    apply_overrides("bash-language-server", &mut spec, ctx);
    Some(spec)
}

fn spawn_gopls(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("gopls", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin], root, root);
    apply_overrides("gopls", &mut spec, ctx);
    Some(spec)
}

fn spawn_rust_analyzer(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("rust-analyzer", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin], root, root);
    apply_overrides("rust-analyzer", &mut spec, ctx);
    Some(spec)
}

fn spawn_clangd(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("clangd", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin], root, root);
    apply_overrides("clangd", &mut spec, ctx);
    Some(spec)
}

fn spawn_lua(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("lua-language-server", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin], root, root);
    apply_overrides("lua-language-server", &mut spec, ctx);
    Some(spec)
}

fn spawn_intelephense(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("intelephense", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("intelephense", &mut spec, ctx);
    Some(spec)
}

fn spawn_dockerfile(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let bin = find_binary("dockerfile-ls", ctx)?;
    let mut spec = SpawnSpec::new(vec![bin, "--stdio".into()], root, &ctx.workspace_root);
    apply_overrides("dockerfile-ls", &mut spec, ctx);
    Some(spec)
}

fn apply_overrides(server_id: &str, spec: &mut SpawnSpec, ctx: &ServerContext) {
    if let Some(extra) = ctx.env_overrides.get(server_id) {
        for (k, v) in extra {
            spec.env.insert(k.clone(), v.clone());
        }
    }
    if let Some(init) = ctx.init_overrides.get(server_id) {
        spec.initialization_options = init.clone();
    }
}

// ---- deferral gates ----

fn declines_for_tsrs(root: &str) -> bool {
    tsconfig_needs_typescript6(root)
}

fn declines_for_ty(root: &str) -> bool {
    project_configures_pyright(root)
}

// ---- registry ----

macro_rules! server {
    ($id:expr, $exts:expr, $desc:expr, $root:expr, $spawn:expr) => {
        ServerDef {
            server_id: $id,
            extensions: $exts,
            description: $desc,
            seed_first_push: false,
            multi_root: false,
            language_id: "",
            defers_to: "",
            resolve_root: $root,
            build_spawn: $spawn,
            declines: None,
        }
    };
}



/// Split a config `args` string the way a shell would (quotes honored).
fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn spawn_simple(bin_names: &[&str], args: &[&str], sid: &str, root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    // A pinned `lsp.servers.<id>.command` replaces the probe entirely (hermes
    // servers.py: override = ctx.binary_overrides.get(server_id)).
    if let Some(pinned) = ctx.servers.get(sid).and_then(|c| c.get("command")) {
        let mut cmd = vec![pinned.clone()];
        if let Some(a) = ctx.servers.get(sid).and_then(|c| c.get("args")) {
            if !a.is_empty() {
                cmd.extend(shell_split(a));
            }
        }
        let mut spec = SpawnSpec::new(cmd, root, &ctx.workspace_root);
        apply_overrides(sid, &mut spec, ctx);
        return Some(spec);
    }
    let bin = find_binary_any(bin_names, ctx)?;
    let mut cmd = vec![bin];
    cmd.extend(args.iter().map(|s| s.to_string()));
    let mut spec = SpawnSpec::new(cmd, root, &ctx.workspace_root);
    apply_overrides(sid, &mut spec, ctx);
    Some(spec)
}

fn spawn_dart(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["dart"], &["language-server", "--lsp"], "dart", root, ctx)
}
fn spawn_haskell(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["haskell-language-server-wrapper", "haskell-language-server"], &["--lsp"], "haskell-language-server", root, ctx)
}
fn spawn_julia(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["julia"], &["--startup-file=no", "--history-file=no", "-e", "using LanguageServer; runserver()"], "julia", root, ctx)
}
fn spawn_clojure(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["clojure-lsp"], &["listen"], "clojure-lsp", root, ctx)
}
fn spawn_nixd(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["nixd"], &[], "nixd", root, ctx)
}
fn spawn_zls(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["zls"], &[], "zls", root, ctx)
}
fn spawn_gleam(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["gleam"], &["lsp"], "gleam", root, ctx)
}
fn spawn_elixir(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["elixir-ls", "language_server.sh"], &[], "elixir-ls", root, ctx)
}
fn spawn_prisma(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["prisma"], &["language-server"], "prisma", root, ctx)
}
fn spawn_kotlin(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["kotlin-language-server"], &[], "kotlin-language-server", root, ctx)
}
fn spawn_jdtls(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["jdtls"], &[], "jdtls", root, ctx)
}
fn spawn_terraform(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    let mut spec = spawn_simple(&["terraform-ls"], &["serve"], "terraform-ls", root, ctx)?;
    spec.initialization_options = serde_json::json!({
        "experimentalFeatures": {"prefillRequiredFields": true, "validateOnSave": true}
    });
    Some(spec)
}
fn spawn_ocaml(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["ocamllsp"], &[], "ocaml-lsp", root, ctx)
}
fn spawn_laravel(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["laravel-lsp"], &["lsp"], "laravel-lsp", root, ctx)
}
fn spawn_powershell_es(root: &str, ctx: &ServerContext) -> Option<SpawnSpec> {
    spawn_simple(&["pwsh"], &["-NoLogo", "-NoProfile"], "powershell", root, ctx)
}

fn root_dart(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["pubspec.yaml", "analysis_options.yaml"], &[], None)
}
fn root_haskell(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["stack.yaml", "cabal.project", "hie.yaml"], &[], None)
}
fn root_julia(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["Project.toml", "Manifest.toml"], &[], None)
}
fn root_clojure(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["deps.edn", "project.clj", "shadow-cljs.edn", "bb.edn", "build.boot"], &[], None)
}
fn root_nix(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["flake.nix"], &[], None)
}
fn root_zig(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["build.zig"], &[], None)
}
fn root_gleam(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["gleam.toml"], &[], None)
}
fn root_elixir(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["mix.exs", "mix.lock"], &[], None)
}
fn root_prisma(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["schema.prisma", "prisma/schema.prisma"], &[], None)
}
fn root_kotlin(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts", "pom.xml"], &[], None)
}
fn root_java(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["pom.xml", "build.gradle", "build.gradle.kts", ".project", ".classpath", "settings.gradle"], &[], None)
}
fn root_terraform(file: &str) -> Option<PathBuf> {
    nearest_root(file, &[".terraform.lock.hcl", "terraform.tfstate"], &[], None)
}
fn root_powershell(file: &str) -> Option<PathBuf> {
    nearest_root(file, &["PSScriptAnalyzerSettings.psd1"], &[], None)
}


pub fn builtin_servers() -> &'static Vec<ServerDef> {
    static SERVERS: std::sync::OnceLock<Vec<ServerDef>> = std::sync::OnceLock::new();
    SERVERS.get_or_init(|| {
        vec![
            ServerDef {
                server_id: "ty",
                extensions: &[".py", ".pyi"],
                description: "Native Python type checker (astral-sh/ty)",
                seed_first_push: true,
                multi_root: true,
                language_id: "python",
                defers_to: "pyright",
                resolve_root: root_python,
                build_spawn: spawn_ty,
                declines: Some(declines_for_ty),
            },
            ServerDef {
                server_id: "pyright",
                extensions: &[".py", ".pyi"],
                description: "Pyright language server (Microsoft)",
                seed_first_push: false,
                multi_root: false,
                language_id: "python",
                defers_to: "",
                resolve_root: root_python,
                build_spawn: spawn_pyright,
                declines: None,
            },
            ServerDef {
                server_id: "tsrs",
                extensions: &[".ts", ".mts", ".cts", ".tsx", ".js", ".mjs", ".cjs", ".jsx"],
                description: "TypeScript 7 native (tsrs)",
                seed_first_push: true,
                multi_root: true,
                language_id: "",
                defers_to: "typescript-language-server",
                resolve_root: root_typescript,
                build_spawn: spawn_tsrs,
                declines: Some(declines_for_tsrs),
            },
            
            ServerDef {
                server_id: "vue-language-server",
                extensions: &[".vue"],
                description: "Vue language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "vue",
                defers_to: "",
                resolve_root: root_package_json,
                build_spawn: spawn_vue,
                declines: None,
            },
            ServerDef {
                server_id: "svelte-language-server",
                extensions: &[".svelte"],
                description: "Svelte language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "svelte",
                defers_to: "",
                resolve_root: root_package_json,
                build_spawn: spawn_svelte,
                declines: None,
            },
            ServerDef {
                server_id: "astro-language-server",
                extensions: &[".astro"],
                description: "Astro language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "astro",
                defers_to: "",
                resolve_root: root_package_json,
                build_spawn: spawn_astro,
                declines: None,
            },
            ServerDef {
                server_id: "yaml-language-server",
                extensions: &[".yaml", ".yml"],
                description: "YAML language server (Red Hat)",
                seed_first_push: false,
                multi_root: false,
                language_id: "yaml",
                defers_to: "",
                resolve_root: root_any,
                build_spawn: spawn_yaml,
                declines: None,
            },
            ServerDef {
                server_id: "bash-language-server",
                extensions: &[".sh", ".bash", ".zsh", ".ksh"],
                description: "Bash language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "shellscript",
                defers_to: "",
                resolve_root: root_any,
                build_spawn: spawn_bash,
                declines: None,
            },
            ServerDef {
                server_id: "gopls",
                extensions: &[".go"],
                description: "Go language server (gopls)",
                seed_first_push: false,
                multi_root: true,
                language_id: "go",
                defers_to: "",
                resolve_root: root_go,
                build_spawn: spawn_gopls,
                declines: None,
            },
            ServerDef {
                server_id: "rust-analyzer",
                extensions: &[".rs"],
                description: "Rust language server (rust-analyzer)",
                seed_first_push: false,
                multi_root: false,
                language_id: "rust",
                defers_to: "",
                resolve_root: root_rust,
                build_spawn: spawn_rust_analyzer,
                declines: None,
            },
            ServerDef {
                server_id: "clangd",
                extensions: &[".c", ".h", ".cc", ".cpp", ".cxx", ".hh", ".hpp", ".hxx"],
                description: "C/C++ language server (clangd)",
                seed_first_push: false,
                multi_root: false,
                language_id: "",
                defers_to: "",
                resolve_root: root_any,
                build_spawn: spawn_clangd,
                declines: None,
            },
            ServerDef {
                server_id: "lua-language-server",
                extensions: &[".lua"],
                description: "Lua language server (sumneko)",
                seed_first_push: false,
                multi_root: false,
                language_id: "lua",
                defers_to: "",
                resolve_root: root_any,
                build_spawn: spawn_lua,
                declines: None,
            },
            ServerDef {
                server_id: "intelephense",
                extensions: &[".php", ".blade.php"],
                description: "PHP language server (intelephense)",
                seed_first_push: false,
                multi_root: false,
                language_id: "php",
                defers_to: "",
                resolve_root: root_package_json,
                build_spawn: spawn_intelephense,
                declines: None,
            },
            ServerDef {
                server_id: "dockerfile-ls",
                extensions: &[".dockerfile", "Dockerfile"],
                description: "Dockerfile language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "dockerfile",
                defers_to: "",
                resolve_root: root_any,
                build_spawn: spawn_dockerfile,
                declines: None,
            },
            ServerDef {
                server_id: "typescript",
                extensions: &[".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"],
                description: "JavaScript/TypeScript \u{2014} typescript-language-server",
                seed_first_push: true,
                multi_root: false,
                language_id: "",
                defers_to: "",
                resolve_root: root_typescript,
                build_spawn: spawn_tsls,
                declines: None,
            },
            ServerDef {
                server_id: "laravel-lsp",
                extensions: &[".blade.php"],
                description: "Laravel Blade \u{2014} laravel-lsp (manual: composer global require laravel/lsp)",
                seed_first_push: false,
                multi_root: false,
                language_id: "blade",
                defers_to: "",
                resolve_root: root_package_json,
                build_spawn: spawn_laravel,
                declines: None,
            },
            ServerDef {
                server_id: "ocaml-lsp",
                extensions: &[".ml", ".mli"],
                description: "OCaml \u{2014} ocaml-lsp",
                seed_first_push: false,
                multi_root: false,
                language_id: "ocaml",
                defers_to: "",
                resolve_root: root_any,
                build_spawn: spawn_ocaml,
                declines: None,
            },
            ServerDef {
                server_id: "terraform-ls",
                extensions: &[".tf", ".tfvars"],
                description: "Terraform \u{2014} terraform-ls",
                seed_first_push: false,
                multi_root: false,
                language_id: "terraform",
                defers_to: "",
                resolve_root: root_terraform,
                build_spawn: spawn_terraform,
                declines: None,
            },
            ServerDef {
                server_id: "dart",
                extensions: &[".dart"],
                description: "Dart \u{2014} built-in language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "dart",
                defers_to: "",
                resolve_root: root_dart,
                build_spawn: spawn_dart,
                declines: None,
            },
            ServerDef {
                server_id: "haskell-language-server",
                extensions: &[".hs", ".lhs"],
                description: "Haskell \u{2014} haskell-language-server",
                seed_first_push: false,
                multi_root: false,
                language_id: "haskell",
                defers_to: "",
                resolve_root: root_haskell,
                build_spawn: spawn_haskell,
                declines: None,
            },
            ServerDef {
                server_id: "julia",
                extensions: &[".jl"],
                description: "Julia \u{2014} LanguageServer.jl",
                seed_first_push: false,
                multi_root: false,
                language_id: "julia",
                defers_to: "",
                resolve_root: root_julia,
                build_spawn: spawn_julia,
                declines: None,
            },
            ServerDef {
                server_id: "clojure-lsp",
                extensions: &[".clj", ".cljs", ".cljc", ".edn"],
                description: "Clojure \u{2014} clojure-lsp",
                seed_first_push: false,
                multi_root: false,
                language_id: "clojure",
                defers_to: "",
                resolve_root: root_clojure,
                build_spawn: spawn_clojure,
                declines: None,
            },
            ServerDef {
                server_id: "nixd",
                extensions: &[".nix"],
                description: "Nix \u{2014} nixd",
                seed_first_push: false,
                multi_root: false,
                language_id: "nix",
                defers_to: "",
                resolve_root: root_nix,
                build_spawn: spawn_nixd,
                declines: None,
            },
            ServerDef {
                server_id: "zls",
                extensions: &[".zig", ".zon"],
                description: "Zig \u{2014} zls",
                seed_first_push: false,
                multi_root: false,
                language_id: "zig",
                defers_to: "",
                resolve_root: root_zig,
                build_spawn: spawn_zls,
                declines: None,
            },
            ServerDef {
                server_id: "gleam",
                extensions: &[".gleam"],
                description: "Gleam \u{2014} built-in language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "gleam",
                defers_to: "",
                resolve_root: root_gleam,
                build_spawn: spawn_gleam,
                declines: None,
            },
            ServerDef {
                server_id: "elixir-ls",
                extensions: &[".ex", ".exs"],
                description: "Elixir \u{2014} elixir-ls",
                seed_first_push: false,
                multi_root: false,
                language_id: "elixir",
                defers_to: "",
                resolve_root: root_elixir,
                build_spawn: spawn_elixir,
                declines: None,
            },
            ServerDef {
                server_id: "prisma",
                extensions: &[".prisma"],
                description: "Prisma \u{2014} built-in language server",
                seed_first_push: false,
                multi_root: false,
                language_id: "prisma",
                defers_to: "",
                resolve_root: root_prisma,
                build_spawn: spawn_prisma,
                declines: None,
            },
            ServerDef {
                server_id: "kotlin-language-server",
                extensions: &[".kt", ".kts"],
                description: "Kotlin \u{2014} kotlin-language-server",
                seed_first_push: false,
                multi_root: false,
                language_id: "kotlin",
                defers_to: "",
                resolve_root: root_kotlin,
                build_spawn: spawn_kotlin,
                declines: None,
            },
            ServerDef {
                server_id: "jdtls",
                extensions: &[".java"],
                description: "Java \u{2014} Eclipse JDT Language Server",
                seed_first_push: false,
                multi_root: false,
                language_id: "java",
                defers_to: "",
                resolve_root: root_java,
                build_spawn: spawn_jdtls,
                declines: None,
            },
            ServerDef {
                server_id: "powershell",
                extensions: &[".ps1", ".psm1", ".psd1"],
                description: "PowerShell \u{2014} PowerShellEditorServices (manual bundle)",
                seed_first_push: false,
                multi_root: false,
                language_id: "powershell",
                defers_to: "",
                resolve_root: root_powershell,
                build_spawn: spawn_powershell_es,
                declines: None,
            },
        ]
    })
}

/// Servers that never execute project code, so they may run even in an
/// untrusted workspace (hermes `UNTRUSTED_SAFE_SERVERS`).
pub const UNTRUSTED_SAFE_SERVERS: &[&str] = &[
    "ty",
    "pyright",
    "tsrs",
    "typescript",
    "svelte-language-server",
    "bash-language-server",
    "yaml-language-server",
    "dockerfile-ls",
    "intelephense",
    "clangd",
];

pub fn is_untrusted_safe(server_id: &str) -> bool {
    UNTRUSTED_SAFE_SERVERS.contains(&server_id)
}

/// The id the CLI shows for each built-in; `lsp list` iterates this.
pub fn builtin_ids() -> Vec<&'static str> {
    builtin_servers().iter().map(|s| s.server_id).collect()
}

/// Find the server whose extension set matches `file_path`, honoring the
/// deferral gates and the disabled list.
pub fn server_for_file(
    file_path: &str,
    disabled: &[String],
    pinned: &[String],
) -> Option<ServerDef> {
    let ext = file_ext_or_basename(file_path);
    // hermes _candidates: registry order, but servers with a pinned
    // `lsp.servers.<id>.command` sort ahead of the rest (stable otherwise).
    let mut cands: Vec<ServerDef> = builtin_servers()
        .iter()
        .filter(|def| def.extensions.contains(&ext.as_str()))
        .filter(|def| !disabled.iter().any(|d| d == def.server_id))
        // Disabling a server disables the native checker standing in for it.
        .filter(|def| def.defers_to.is_empty() || !disabled.iter().any(|d| d == def.defers_to))
        .cloned()
        .collect();
    cands.sort_by_key(|def| !pinned.iter().any(|p| p == def.server_id));
    // hermes _declined: a checker handing this project to the server it
    // stands in for is never a candidate — not even as last resort.
    cands.retain(|def| match def.declines {
        Some(gate) => !gate(file_path),
        None => true,
    });
    cands.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_detection() {
        assert_eq!(file_ext_or_basename("/a/b/c.PY"), ".py");
        assert_eq!(file_ext_or_basename("/a/Dockerfile"), "Dockerfile");
        assert_eq!(file_ext_or_basename("/x/home.blade.php"), ".blade.php");
        assert_eq!(file_ext_or_basename("/x/y.tar.gz"), ".gz");
    }

    #[test]
    fn language_by_ext_map() {
        assert_eq!(language_by_ext(".py"), Some("python"));
        assert_eq!(language_by_ext(".tsx"), Some("typescriptreact"));
        assert_eq!(language_by_ext(".notreal"), None);
    }

    #[test]
    fn registry_matches_python() {
        let def = server_for_file("/repo/x.py", &[], &[]).unwrap();
        assert_eq!(def.server_id, "ty");
    }

    #[test]
    fn registry_honors_disabled_list() {
        let disabled = vec!["ty".to_string()];
        let def = server_for_file("/repo/x.py", &disabled, &[]).unwrap();
        assert_eq!(def.server_id, "pyright");
    }

    #[test]
    fn registry_matches_rust() {
        let def = server_for_file("/repo/x.rs", &[], &[]).unwrap();
        assert_eq!(def.server_id, "rust-analyzer");
    }

    #[test]
    fn all_builtins_present() {
        let ids = builtin_ids();
        for want in [
            "ty", "pyright", "tsrs", "typescript", "vue-language-server",
            "svelte-language-server", "astro-language-server", "yaml-language-server",
            "bash-language-server", "gopls", "rust-analyzer", "clangd", "lua-language-server",
            "intelephense", "dockerfile-ls", "laravel-lsp", "ocaml-lsp", "terraform-ls",
            "dart", "powershell", "kotlin-language-server", "jdtls", "gleam", "elixir-ls",
            "haskell-language-server", "julia", "clojure-lsp", "nixd", "prisma", "zls",
        ] {
            assert!(ids.contains(&want), "missing {want}");
        }
    }
}

#[cfg(test)]
mod override_tests {
    use super::*;

    /// hermes _candidates: a pinned `lsp.servers.<id>.command` sorts that server
    /// ahead of an earlier-registry sibling claiming the same extension.
    #[test]
    fn binary_override_sorts_first() {
        let pinned = vec!["typescript".to_string()];
        let def = server_for_file("/repo/x.ts", &[], &pinned).unwrap();
        assert_eq!(def.server_id, "typescript");
        // without the pin, registry order wins (tsrs first)
        let def = server_for_file("/repo/x.ts", &[], &[]).unwrap();
        assert_eq!(def.server_id, "tsrs");
    }

    /// Disabling a server also disables the checker standing in for it (hermes
    /// `defers_to` rule): "typescript disabled" means no TS checking at all.
    #[test]
    fn disabling_deferred_target_disables_stand_in() {
        let disabled = vec!["pyright".to_string()];
        assert!(server_for_file("/repo/x.py", &disabled, &[]).is_none());
    }
}
