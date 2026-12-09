//! `ulnclaw browser` — real-profile browsing helpers
//! (hermes `hermes_cli/subcommands/browser.py` + `browser_connect.py` parity).
//!
//! `close-profile` terminates the browser process tree holding the default
//! profile so a snapshot can copy it — CONSENTED, DESTRUCTIVE (unsaved tabs
//! in that browser are lost). Channel detection fails closed: Beta/Dev/Canary
//! defaults resolve to `UNSUPPORTED_CHANNEL`, never to the stable family
//! (driving the wrong profile is a wrong-principal bug).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNSUPPORTED_CHANNEL: &str = "__unsupported_channel__";

// ── browser table ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Browser {
    pub key: &'static str,
    /// macOS support dir parts under ~/Library/Application Support
    pub mac_support: (&'static str, &'static str),
    /// Windows install parts (relative to PROGRAMFILES/LOCALAPPDATA)
    pub win_install: &'static [&'static [&'static str]],
    /// Windows profile dir parts under %LOCALAPPDATA%
    pub win_profile: &'static [&'static str],
    /// Linux config dir parts under $XDG_CONFIG_HOME
    pub linux_config: &'static str,
}

const BROWSERS: [Browser; 5] = [
    Browser {
        key: "chrome",
        mac_support: ("Google", "Chrome"),
        win_install: &[&["Google", "Chrome", "Application", "chrome.exe"]],
        win_profile: &["Google", "Chrome", "User Data"],
        linux_config: "google-chrome",
    },
    Browser {
        key: "chromium",
        mac_support: ("Chromium", "User Data"),
        win_install: &[
            &["Chromium", "Application", "chrome.exe"],
            &["Chromium", "Application", "chromium.exe"],
        ],
        win_profile: &["Chromium", "User Data"],
        linux_config: "chromium",
    },
    Browser {
        key: "brave",
        mac_support: ("BraveSoftware", "Brave-Browser"),
        win_install: &[&["BraveSoftware", "Brave-Browser", "Application", "brave.exe"]],
        win_profile: &["BraveSoftware", "Brave-Browser", "User Data"],
        linux_config: "BraveSoftware/Brave-Browser",
    },
    Browser {
        key: "brave-origin",
        mac_support: ("BraveSoftware", "Brave-Origin"),
        win_install: &[
            &["BraveSoftware", "Brave-Origin", "Application", "brave.exe"],
            &["BraveSoftware", "Brave-Origin", "Application", "brave-origin.exe"],
        ],
        win_profile: &["BraveSoftware", "Brave-Origin", "User Data"],
        linux_config: "BraveSoftware/Brave-Origin",
    },
    Browser {
        key: "edge",
        mac_support: ("Microsoft Edge", "User Data"),
        win_install: &[&["Microsoft", "Edge", "Application", "msedge.exe"]],
        win_profile: &["Microsoft", "Edge", "User Data"],
        linux_config: "microsoft-edge",
    },
];

fn browser_by_key(key: &str) -> Option<&'static Browser> {
    BROWSERS.iter().find(|b| b.key == key)
}

// ── default-browser detection ──────────────────────────────────────────────

/// Windows UserChoice ProgId prefixes → key. Case-insensitive PREFIX match so
/// version suffixes (`ChromeHTML.X`) still resolve.
const WINDOWS_PROGID_MAP: [(&str, &str); 5] = [
    ("chromehtml", "chrome"),
    ("msedgehtm", "edge"),
    ("braveohtml", "brave-origin"),
    ("bravehtml", "brave"),
    ("chromiumhtm", "chromium"),
];

/// Beta/Dev/Canary ProgIds — recognized but unsupported; matched FIRST so they
/// fail closed instead of being swallowed into the stable family.
const WINDOWS_CHANNEL_PROGIDS: [&str; 12] = [
    "chromebhtml",
    "chromedhtml",
    "chromesshtml",
    "chromecanaryhtml",
    "msedgebhtml",
    "msedgedhtml",
    "msedgechtml",
    "bravebetahtml",
    "bravenightlyhtml",
    "braveobhtml",
    "braveodhtml",
    "braveoshtm",
];

/// Linux xdg default-web-browser .desktop fragments → key (SUBSTRING match).
/// ORDER MATTERS: `brave-origin.desktop` contains the bare `brave` fragment.
const LINUX_DESKTOP_MAP: [(&str, &str); 8] = [
    ("google-chrome", "chrome"),
    ("com.google.chrome", "chrome"),
    ("chromium", "chromium"),
    ("brave-origin", "brave-origin"),
    ("brave", "brave"),
    ("microsoft-edge", "edge"),
    ("com.microsoft.edge", "edge"),
    ("msedge", "edge"),
];

const LINUX_CHANNEL_FRAGMENTS: [&str; 15] = [
    "google-chrome-beta",
    "google-chrome-unstable",
    "google-chrome-canary",
    "com.google.chrome.beta",
    "com.google.chrome.dev",
    "com.google.chrome.canary",
    "microsoft-edge-beta",
    "microsoft-edge-dev",
    "microsoft-edge-canary",
    "brave-browser-beta",
    "brave-browser-nightly",
    "brave-browser-dev",
    "brave-origin-beta",
    "brave-origin-nightly",
    "brave-origin-dev",
];

/// macOS LaunchServices bundle-id → key. EXACT match (not prefix).
const DARWIN_BUNDLE_MAP: [(&str, &str); 5] = [
    ("com.google.chrome", "chrome"),
    ("com.microsoft.edgemac", "edge"),
    ("com.brave.browser", "brave"),
    ("com.brave.browser.origin", "brave-origin"),
    ("org.chromium.chromium", "chromium"),
];

const DARWIN_CHANNEL_BUNDLES: [&str; 11] = [
    "com.google.chrome.beta",
    "com.google.chrome.dev",
    "com.google.chrome.canary",
    "com.microsoft.edgemac.beta",
    "com.microsoft.edgemac.dev",
    "com.microsoft.edgemac.canary",
    "com.brave.browser.beta",
    "com.brave.browser.nightly",
    "com.brave.browser.origin.beta",
    "com.brave.browser.origin.dev",
    "com.brave.browser.origin.nightly",
];

fn run_stdout(argv: &[&str], timeout: u64) -> Option<String> {
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut s) = child.stdout.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut out);
                }
                return if status.success() { Some(out) } else { Some(out) };
            }
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            Err(_) => return None,
        }
    }
}

fn classify_default(
    value: &str,
    channels: &[&'static str],
    table: &[(&'static str, &'static str)],
    exact: bool,
) -> Option<&'static str> {
    // channels first: a recognized-but-unsupported channel fails closed
    for ch in channels {
        let hit = if exact {
            value == *ch
        } else {
            value.contains(*ch)
        };
        if hit {
            return Some(UNSUPPORTED_CHANNEL);
        }
    }
    for (frag, key) in table {
        let hit = if exact {
            value == *frag
        } else {
            value.contains(*frag)
        };
        if hit {
            return Some(key);
        }
    }
    None
}

/// Windows: effective ProgId for `https` as the Shell resolves it (AssocQueryStringW),
/// with a registry fallback (UserChoiceLatest — Win11 25H2 — then legacy UserChoice).
#[cfg(target_os = "windows")]
fn windows_progid() -> Option<String> {
    // shlwapi AssocQueryStringW(0, ASSOCSTR_PROGID=20, "https", None, buf, &len)
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shlwapi")]
    extern "system" {
        fn AssocQueryStringW(
            flags: u32,
            str: u32,
            pszAssoc: *const u16,
            pszExtra: *const u16,
            pszOut: *mut u16,
            pcchOut: *mut u32,
        ) -> i32;
    }
    unsafe {
        let assoc: Vec<u16> = std::ffi::OsStr::new("https")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut buf = vec![0u16; 256];
        let mut len = buf.len() as u32;
        let hr = AssocQueryStringW(0, 20, assoc.as_ptr(), std::ptr::null(), buf.as_mut_ptr(), &mut len);
        if hr != 0 {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len as usize]).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn windows_progid() -> Option<String> {
    None
}

/// Registry fallback for the https handler ProgId.
#[cfg(target_os = "windows")]
fn windows_registry_progid() -> Option<String> {
    let output = Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoiceLatest\ProgId",
            "/v",
            "ProgId",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        // legacy key
        let output = Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
                "/v",
                "ProgId",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        return parse_reg_output(&output.stdout);
    }
    parse_reg_output(&output.stdout)
}

#[cfg(not(target_os = "windows"))]
fn windows_registry_progid() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
fn parse_reg_output(out: &[u8]) -> Option<String> {
    // "    ProgId    REG_SZ    ChromeHTML.XXXX"
    let text = String::from_utf8_lossy(out);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("ProgId") {
            let mut parts = line.split_whitespace().skip(2);
            let v = parts.next()?;
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn parse_reg_output(_out: &[u8]) -> Option<String> {
    None
}

fn detect_default_windows() -> Option<&'static str> {
    let prog_id = windows_progid().or_else(windows_registry_progid)?;
    classify_default(
        &prog_id.to_lowercase(),
        &WINDOWS_CHANNEL_PROGIDS,
        &WINDOWS_PROGID_MAP,
        false,
    )
}

/// The bundle id registered for `https` in LaunchServices' LSHandlers.
fn launchservices_https_handler(dump: &str) -> Option<String> {
    let mut entries: Vec<String> = Vec::new();
    let mut depth: i32 = 0;
    let mut buf = String::new();
    for ch in dump.chars() {
        match ch {
            '{' => {
                depth += 1;
                if depth == 1 {
                    buf.clear();
                } else {
                    buf.push(ch);
                }
            }
            '}' => {
                if depth == 0 {
                    entries.push(buf.clone());
                } else {
                    depth -= 1;
                    if depth == 0 {
                        entries.push(buf.clone());
                        buf.clear();
                    } else {
                        buf.push(ch);
                    }
                }
            }
            _ => {
                if depth >= 1 {
                    buf.push(ch);
                }
            }
        }
    }
    for entry in &entries {
        let low = entry.to_lowercase();
        if !low.contains("lshandlerurlscheme") {
            continue;
        }
        // Only the https entry counts — a browser registered for another
        // scheme must not be mistaken for the default.
        let scheme = low
            .split("lshandlerurlscheme")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap_or("");
        if !scheme.contains("https") {
            continue;
        }
        // Strip the nested LSHandlerPreferredVersions block first (macOS 26
        // carries a version number there, not a bundle id).
        let low = {
            let mut s = low.clone();
            if let Some(start) = s.find("lshandlerpreferredversions") {
                if let Some(rel_end) = s[start..].find('}') {
                    s.replace_range(start..start + rel_end + 1, "");
                }
            }
            s
        };
        // The real bundle id is the first non-"-" role value at this level.
        for marker in ["lshandlerroleall", "lshandlerroleviewer"] {
            if let Some(idx) = low.find(marker) {
                let rest = &low[idx + marker.len()..];
                let rest = rest.trim_start_matches(|c: char| c == ' ' || c == '=');
                let v: String = rest
                    .trim_start_matches('"')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                    .collect();
                if !v.is_empty() && v != "-" {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn detect_default_darwin() -> Option<&'static str> {
    let out = run_stdout(
        &[
            "defaults",
            "read",
            "com.apple.LaunchServices/com.apple.launchservices.secure",
            "LSHandlers",
        ],
        5,
    )?;
    let bundle = launchservices_https_handler(&out)?;
    classify_default(
        &bundle.to_lowercase(),
        &DARWIN_CHANNEL_BUNDLES,
        &DARWIN_BUNDLE_MAP,
        true,
    )
}

fn detect_default_linux() -> Option<&'static str> {
    let out = run_stdout(&["xdg-settings", "get", "default-web-browser"], 5)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    classify_default(&out, &LINUX_CHANNEL_FRAGMENTS, &LINUX_DESKTOP_MAP, false)
}

/// The canonical key of the default Chromium browser, or None (non-Chromium
/// default fails closed).
pub fn detect_default_chromium() -> Option<&'static str> {
    if cfg!(target_os = "windows") {
        detect_default_windows()
    } else if cfg!(target_os = "macos") {
        detect_default_darwin()
    } else {
        detect_default_linux()
    }
}

/// Default user-data-dir for `browser` (None if unknown). Linux tries native
/// ($XDG_CONFIG_HOME), snap and Flatpak — first existing wins.
pub fn real_profile_data_dir(browser: &str) -> Option<PathBuf> {
    let b = browser_by_key(browser)?;
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(target_os = "macos")]
    {
        return Some(
            home.join("Library")
                .join("Application Support")
                .join(b.mac_support.0)
                .join(b.mac_support.1),
        );
    }
    #[cfg(target_os = "windows")]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        let mut p = local;
        for part in b.win_profile.iter() {
            p = p.join(part);
        }
        return Some(p);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let mut candidates = vec![config.join(b.linux_config)];
        match browser {
            "chromium" => candidates.push(home.join("snap").join("chromium").join("common").join("chromium")),
            "brave" => candidates.push(
                home.join("snap")
                    .join("brave")
                    .join("current")
                    .join(".config")
                    .join("BraveSoftware")
                    .join("Brave-Browser"),
            ),
            _ => {}
        }
        if let Some(id) = match browser {
            "chrome" => Some("com.google.Chrome"),
            "chromium" => Some("org.chromium.Chromium"),
            "brave" => Some("com.brave.Browser"),
            "edge" => Some("com.microsoft.Edge"),
            _ => None,
        } {
            candidates.push(home.join(".var").join("app").join(id).join("config").join(b.linux_config));
        }
        let found = candidates.iter().find(|c| c.is_dir()).cloned();
        found.or_else(|| candidates.first().cloned())
    }
}

/// First present executable for a Chromium `browser`.
pub fn chromium_executable(browser: &str) -> Option<PathBuf> {
    let b = browser_by_key(browser)?;
    #[cfg(target_os = "macos")]
    {
        let _ = b;
        None // mac paths are handled by detect; executable lookup not needed for close-profile
    }
    #[cfg(target_os = "windows")]
    {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        let bases = [
            std::env::var_os("PROGRAMFILES").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files")),
            std::env::var_os("PROGRAMFILES(X86)").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)")),
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Local")),
        ];
        for base in &bases {
            for parts in b.win_install {
                let mut p = base.clone();
                for part in parts.iter() {
                    p = p.join(part);
                }
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = b;
        // PATH lookup via which
        for bin in ["google-chrome-stable", "google-chrome", "chromium-browser", "chromium",
                    "brave-browser", "brave-browser-stable", "brave", "microsoft-edge-stable", "microsoft-edge", "msedge"] {
            if let Some(found) = run_stdout(&["which", bin], 3) {
                let t = found.trim();
                if !t.is_empty() {
                    return Some(PathBuf::from(t));
                }
            }
        }
        for p in ["/opt/google/chrome/chrome", "/usr/bin/google-chrome", "/usr/bin/google-chrome-stable",
                  "/usr/bin/chromium-browser", "/usr/bin/chromium", "/usr/bin/brave-browser",
                  "/snap/bin/brave", "/opt/brave.com/brave/brave-browser", "/usr/bin/microsoft-edge",
                  "/opt/microsoft/msedge/microsoft-edge"] {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
        None
    }
}

// ── process inspection ─────────────────────────────────────────────────────

/// Chrome only lists a profile in `Local State` → `profile.last_used` when it
/// has browsed; the signed-in session usually lives there, not in Default.
pub fn last_used_profile(src: &Path) -> String {
    let state = std::fs::read(src.join("Local State"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let last = state
        .as_ref()
        .and_then(|s| s.get("profile"))
        .and_then(|p| p.get("last_used"))
        .and_then(Value::as_str)
        .unwrap_or("Default");
    if src.join(last).is_dir() {
        last.to_string()
    } else {
        "Default".to_string()
    }
}

/// PIDs of Chromium-family processes whose cmdline references `src`
/// (never an unrelated same-name process). Empty when the platform lister
/// fails (callers treat as "already closed").
pub fn processes_holding_profile(src: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    let src_str = src.to_string_lossy().to_lowercase();
    let browser_bins = [
        "chrome", "chromium", "chrome_crashpad", "brave", "msedge", "google chrome",
    ];
    #[cfg(target_os = "windows")]
    {
        // WMIC is deprecated on 25H2; PowerShell CIM is the always-present lister.
        let script = "Get-CimInstance Win32_Process | Select-Object ProcessId,Name,CommandLine | ConvertTo-Json -Compress";
        if let Some(out) = run_stdout(&["powershell", "-NoProfile", "-NonInteractive", "-Command", script], 20) {
            let parsed: Result<Value, _> = serde_json::from_str(out.trim());
            let procs: Vec<Value> = match parsed {
                Ok(Value::Array(a)) => a,
                Ok(v) => vec![v],
                Err(_) => vec![],
            };
            for p in procs {
                let name = p.get("Name").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let cmdline = p.get("CommandLine").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let pid = p.get("ProcessId").and_then(Value::as_u64).unwrap_or(0) as u32;
                if pid == 0 || !browser_bins.iter().any(|b| name.contains(b)) {
                    continue;
                }
                if cmdline.contains(&src_str) || cmdline.contains(&format!("--user-data-dir={}", src.to_string_lossy()).to_lowercase()) {
                    pids.push(pid);
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let pid: u32 = match entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                    Some(p) => p,
                    None => continue,
                };
                let cmd = std::fs::read_to_string(entry.path().join("cmdline"))
                    .map(|c| c.replace('\0', " ").to_lowercase())
                    .unwrap_or_default();
                if cmd.is_empty() {
                    continue;
                }
                let comm = std::fs::read_to_string(entry.path().join("comm"))
                    .map(|c| c.trim().to_lowercase())
                    .unwrap_or_default();
                if !browser_bins.iter().any(|b| comm.contains(b) || cmd.contains(b)) {
                    continue;
                }
                if cmd.contains(&src_str) {
                    pids.push(pid);
                }
            }
        }
    }
    pids
}

/// Terminate the browser process tree holding `src` and wait for release.
/// CONSENTED, DESTRUCTIVE (unsaved tab/form state is lost).
pub fn close_browser_holding_profile(src: &Path, timeout: u64) -> (bool, String) {
    let procs = processes_holding_profile(src);
    if procs.is_empty() {
        return (
            false,
            "no matching browser process found holding the profile.".into(),
        );
    }
    // Include child processes (renderers, GPU, crashpad) for a full tree kill.
    let mut targets = procs.clone();
    for pid in &procs {
        targets.extend(direct_children(*pid));
    }
    for pid in &targets {
        let _ = Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
        #[cfg(target_os = "windows")]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .status();
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(1200));
    // Poll for lock release (Windows releases slightly after process exit).
    let source_profile = last_used_profile(src);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
    while std::time::Instant::now() < deadline {
        if processes_holding_profile(src).is_empty() && !profile_is_locked(src, &source_profile) {
            return true.into_pair("closed the browser and the profile lock released.");
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    (
        false,
        "closed the browser processes but the profile is still locked — another instance may have relaunched (background/tray mode).".into(),
    )
}

trait IntoPair {
    fn into_pair(self, msg: &str) -> (bool, String);
}
impl IntoPair for bool {
    fn into_pair(self, msg: &str) -> (bool, String) {
        (self, msg.to_string())
    }
}

fn direct_children(parent: u32) -> Vec<u32> {
    let mut out = Vec::new();
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let pid: u32 = match entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                    Some(p) => p,
                    None => continue,
                };
                let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
                // field 4 (1-indexed) is ppid, after the comm in parens
                if let Some(ppid) = stat.rsplit(')').next().and_then(|rest| {
                    rest.split_whitespace().nth(1).and_then(|s| s.parse::<u32>().ok())
                }) {
                    if ppid == parent {
                        out.push(pid);
                        out.extend(direct_children(pid));
                    }
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let script = format!(
            "Get-CimInstance Win32_Process -Filter \"ParentProcessId={parent}\" | Select-Object -ExpandProperty ProcessId"
        );
        if let Some(out) = run_stdout(&["powershell", "-NoProfile", "-NonInteractive", "-Command", &script], 15) {
            for line in out.lines() {
                if let Ok(pid) = line.trim().parse::<u32>() {
                    out.push(pid);
                    out.extend(direct_children(pid));
                }
            }
        }
    }
    out
}

/// True when the active profile's cookie DB can't be opened (browser running).
/// Fast probe; always False on POSIX (open doesn't deny there).
pub fn profile_is_locked(src: &Path, source_profile: &str) -> bool {
    let db = [src.join(source_profile).join("Network").join("Cookies"), src.join(source_profile).join("Cookies")]
        .into_iter()
        .find(|p| p.is_file());
    let db = match db {
        Some(d) => d,
        None => return false,
    };
    match std::fs::OpenOptions::new().read(true).open(&db) {
        Ok(_) => false,
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

// ── CLI ────────────────────────────────────────────────────────────────────

/// `ulnclaw browser close-profile [--browser KEY]` — returns the process exit code.
pub fn close_profile_cmd(browser: Option<&str>) -> i32 {
    let browser = browser.unwrap_or("");
    let browser = if browser.is_empty() {
        match detect_default_chromium() {
            Some(b) => b,
            None => {
                eprintln!("✗ No supported Chromium default browser detected.");
                return 1;
            }
        }
    } else {
        browser
    };
    if browser == UNSUPPORTED_CHANNEL {
        eprintln!("✗ The default browser is a Chromium channel (Beta/Dev/Canary) — close it yourself.");
        return 1;
    }
    let src = match real_profile_data_dir(browser) {
        Some(s) => s,
        None => {
            eprintln!("✗ Could not resolve the {browser} profile directory.");
            return 1;
        }
    };
    let (closed, msg) = close_browser_holding_profile(&src, 15);
    if closed {
        println!("✓ {msg}");
        0
    } else {
        eprintln!("✗ {msg}");
        1
    }
}

/// `ulnclaw browser export-signins [--json]` — desktop plumbing: report which
/// stable Chromium is available for the in-app browser sign-in bridge.
pub fn export_signins_cmd(json_out: bool) -> i32 {
    let browser = detect_default_chromium();
    let browser = match browser {
        Some(b) if b != UNSUPPORTED_CHANNEL => b,
        _ => {
            let reply = json!({"ok": false, "reason": "no_default_browser"});
            if json_out {
                println!("{reply}");
            } else {
                eprintln!("✗ No supported Chromium default browser detected.");
            }
            return 1;
        }
    };
    let dir = real_profile_data_dir(browser);
    let installed = chromium_executable(browser).is_some();
    let reply = json!({
        "ok": true,
        "browser": browser,
        "profile_dir": dir.map(|d| d.to_string_lossy().to_string()),
        "installed": installed,
    });
    if json_out {
        println!("{reply}");
    } else if installed {
        println!("✓ {browser} ready for in-app browser sign-in");
    } else {
        println!("✗ {browser} detected but its binary is not installed");
    }
    if installed {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_progids_resolve() {
        assert_eq!(
            classify_default("chromehtml.xxxx", &WINDOWS_CHANNEL_PROGIDS, &WINDOWS_PROGID_MAP, false),
            Some("chrome")
        );
        assert_eq!(
            classify_default("msedgehtm", &WINDOWS_CHANNEL_PROGIDS, &WINDOWS_PROGID_MAP, false),
            Some("edge")
        );
        assert_eq!(
            classify_default("bravehtml", &WINDOWS_CHANNEL_PROGIDS, &WINDOWS_PROGID_MAP, false),
            Some("brave")
        );
        // Brave Origin stable: braveohtml, not brave
        assert_eq!(
            classify_default("braveohtml", &WINDOWS_CHANNEL_PROGIDS, &WINDOWS_PROGID_MAP, false),
            Some("brave-origin")
        );
    }

    #[test]
    fn channels_fail_closed() {
        for ch in WINDOWS_CHANNEL_PROGIDS.iter() {
            let got = classify_default(ch, &WINDOWS_CHANNEL_PROGIDS, &WINDOWS_PROGID_MAP, false);
            assert_eq!(got, Some(UNSUPPORTED_CHANNEL), "windows channel {ch} must fail closed");
        }
        for ch in DARWIN_CHANNEL_BUNDLES.iter() {
            let got = classify_default(ch, &DARWIN_CHANNEL_BUNDLES, &DARWIN_BUNDLE_MAP, true);
            assert_eq!(got, Some(UNSUPPORTED_CHANNEL), "darwin channel {ch} must fail closed");
        }
        assert_eq!(
            classify_default("com.google.chrome.beta", &DARWIN_CHANNEL_BUNDLES, &DARWIN_BUNDLE_MAP, true),
            Some(UNSUPPORTED_CHANNEL)
        );
        assert_eq!(
            classify_default(
                "google-chrome-beta.desktop",
                &LINUX_CHANNEL_FRAGMENTS,
                &LINUX_DESKTOP_MAP,
                false
            ),
            Some(UNSUPPORTED_CHANNEL)
        );
    }

    #[test]
    fn linux_desktop_substring_match() {
        assert_eq!(
            classify_default("google-chrome.desktop", &LINUX_CHANNEL_FRAGMENTS, &LINUX_DESKTOP_MAP, false),
            Some("chrome")
        );
        // ORDER MATTERS: brave-origin before brave
        assert_eq!(
            classify_default("brave-origin.desktop", &LINUX_CHANNEL_FRAGMENTS, &LINUX_DESKTOP_MAP, false),
            Some("brave-origin")
        );
        assert_eq!(
            classify_default("brave-browser.desktop", &LINUX_CHANNEL_FRAGMENTS, &LINUX_DESKTOP_MAP, false),
            Some("brave")
        );
        assert_eq!(
            classify_default("firefox.desktop", &LINUX_CHANNEL_FRAGMENTS, &LINUX_DESKTOP_MAP, false),
            None
        );
    }

    #[test]
    fn launchservices_parser_handles_nested_blocks() {
        let dump = r#"(
    {
        LSHandlerPreferredVersions = {
            LSHandlerRoleAll = "7559.97";
        };
        LSHandlerRoleAll = "com.google.chrome";
        LSHandlerURLScheme = https;
    }
)"#;
        assert_eq!(
            launchservices_https_handler(dump),
            Some("com.google.chrome".to_string())
        );
        let dump2 = r#"(
    { LSHandlerRoleAll = "com.apple.safariproxy"; LSHandlerURLScheme = http; },
    { LSHandlerRoleAll = "com.microsoft.edgemac"; LSHandlerURLScheme = https; }
)"#;
        assert_eq!(
            launchservices_https_handler(dump2),
            Some("com.microsoft.edgemac".to_string())
        );
    }

    #[test]
    fn data_dir_shapes() {
        // Linux shapes are testable cross-platform via the function's logic
        // (this test runs on Linux CI; Windows/macOS use their cfg branches).
        if cfg!(target_os = "windows") {
            let d = real_profile_data_dir("chrome").unwrap();
            assert!(d.to_string_lossy().contains("Google"));
            assert!(d.to_string_lossy().contains("User Data"));
        } else if !cfg!(target_os = "macos") {
            let d = real_profile_data_dir("chrome").unwrap();
            assert!(d.to_string_lossy().contains("google-chrome"));
        }
        assert!(real_profile_data_dir("firefox").is_none());
    }

    #[test]
    fn unsupported_and_none_distinct() {
        // UNSUPPORTED_CHANNEL is distinct from None (non-Chromium)
        assert_ne!(UNSUPPORTED_CHANNEL, "__none__");
        assert_eq!(
            classify_default("firefoxhtml", &WINDOWS_CHANNEL_PROGIDS, &WINDOWS_PROGID_MAP, false),
            None
        );
    }
}
