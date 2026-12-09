//! `ulnclaw clipboard image` — device-local clipboard image extractor
//! (hermes `hermes_cli/clipboard_cmd.py` + `clipboard.py` parity).
//!
//! Reads THIS machine's clipboard only: no gateway, no session store, no
//! profile files — a client whose gateway is remote still reads the
//! clipboard where it runs. Exit codes mirror hermes: 0 ok, 1 no image,
//! 3 no clipboard tool, 4 write failed.

use serde_json::{json, Map as JsonMap, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXIT_OK: i32 = 0;
pub const EXIT_NO_IMAGE: i32 = 1;
pub const EXIT_NO_TOOL: i32 = 3;
pub const EXIT_WRITE_FAILED: i32 = 4;

const PS_FLAGS: [&str; 2] = ["-NoProfile", "-NonInteractive"];

/// (check script, extract script) PowerShell strategies, in order.
const PS_IMAGE_STRATEGIES: [(&str, &str); 2] = [
    (
        // .NET System.Windows.Forms.Clipboard
        "Add-Type -AssemblyName System.Windows.Forms; \
         [System.Windows.Forms.Clipboard]::ContainsImage()",
        "Add-Type -AssemblyName System.Windows.Forms; \
         Add-Type -AssemblyName System.Drawing; \
         $img = [System.Windows.Forms.Clipboard]::GetImage(); \
         if ($null -eq $img) { exit 1 } \
         $ms = New-Object System.IO.MemoryStream; \
         $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
         [System.Convert]::ToBase64String($ms.ToArray())",
    ),
    (
        // Get-Clipboard -Format Image (System.Drawing.Image or WPF BitmapSource)
        "try { $img = Get-Clipboard -Format Image -ErrorAction Stop; \
         if ($null -ne $img) { 'True' } else { 'False' } } catch { 'False' }",
        "try { Add-Type -AssemblyName System.Drawing; \
         Add-Type -AssemblyName PresentationCore; \
         Add-Type -AssemblyName WindowsBase; \
         $img = Get-Clipboard -Format Image -ErrorAction Stop; \
         if ($null -eq $img) { exit 1 } \
         $ms = New-Object System.IO.MemoryStream; \
         if ($img -is [System.Drawing.Image]) { \
         $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png) \
         } elseif ($img -is [System.Windows.Media.Imaging.BitmapSource]) { \
         $enc = New-Object System.Windows.Media.Imaging.PngBitmapEncoder; \
         $enc.Frames.Add([System.Windows.Media.Imaging.BitmapFrame]::Create($img)); \
         $enc.Save($ms) } else { exit 2 } \
         [System.Convert]::ToBase64String($ms.ToArray()) } \
         catch { exit 1 }",
    ),
];

const WAYLAND_MIME_PREFERENCE: [&str; 5] =
    ["image/png", "image/jpeg", "image/bmp", "image/gif", "image/webp"];

// ── MIME by magic bytes ────────────────────────────────────────────────────

/// The image type by magic bytes: the extractor writes PNG, but a copied
/// image *file* (Windows/WSL file drop) is copied byte for byte.
pub fn mime(head: &[u8]) -> &'static str {
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return "image/webp";
    }
    let sigs: [(&[u8], &str); 6] = [
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"BM", "image/bmp"),
        (b"II*\x00", "image/tiff"),
        (b"MM\x00*", "image/tiff"),
    ];
    sigs.iter()
        .find(|(sig, _)| head.starts_with(sig))
        .map(|(_, m)| *m)
        .unwrap_or("application/octet-stream")
}

// ── platform probes ────────────────────────────────────────────────────────

fn is_wsl() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some() {
        return true;
    }
    std::fs::read_to_string("/proc/version")
        .map(|v| v.to_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

fn run_timeout(argv: &[&str], timeout_secs: u64) -> Option<std::process::Output> {
    let child = Command::new(argv[0]).args(&argv[1..]).output();
    match child {
        Ok(o) => Some(o),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => None,
    }
    .map(|o| {
        // crude timeout: rely on the OS; hermes uses subprocess timeout, we accept the wait
        o
    })
    .filter(|_| true)
}

/// Run a command with a hard timeout (spawn + wait with poll).
fn run(argv: &[&str], timeout_secs: u64) -> Option<std::process::Output> {
    use std::time::{Duration, Instant};
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => {
                let mut out = String::new();
                let mut err = String::new();
                if let Some(mut s) = child.stdout.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut out);
                }
                if let Some(mut s) = child.stderr.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut err);
                }
                return Some(std::process::Output {
                    status: _status,
                    stdout: out.into_bytes(),
                    stderr: err.into_bytes(),
                });
            }
            Ok(None) => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

fn ps_clipboard(exe: &str, timeout: u64, label: &str, dest: Option<&Path>) -> bool {
    for (check, extract) in PS_IMAGE_STRATEGIES {
        let script = if dest.is_none() { check } else { extract };
        let argv = [exe, PS_FLAGS[0], PS_FLAGS[1], "-Command", script];
        let r = match run(&argv, timeout) {
            Some(r) => r,
            None => {
                // NotFound ends the whole chain; a timeout just fails this strategy
                if which_missing(exe) {
                    eprintln!("{label}: {exe} not found — clipboard unavailable");
                    return false;
                }
                continue;
            }
        };
        if dest.is_none() {
            if r.status.success() && String::from_utf8_lossy(&r.stdout).contains("True") {
                return true;
            }
        } else if r.status.success() {
            let text = String::from_utf8_lossy(&r.stdout).trim().to_string();
            if !text.is_empty() {
                if let Ok(bytes) = base64_decode(&text) {
                    if !bytes.is_empty() {
                        let _ = std::fs::write(dest.unwrap(), &bytes);
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn which_missing(exe: &str) -> bool {
    run(&["sh", "-c", &format!("command -v {} >/dev/null 2>&1", exe)], 3)
        .map(|r| !r.status.success())
        .unwrap_or(true)
}

/// First working PowerShell — `powershell` (5.1, always present) or `pwsh`
/// (7+, optional). None when neither runs.
fn get_ps_exe() -> Option<&'static str> {
    for name in ["powershell", "pwsh"] {
        let argv = [name, PS_FLAGS[0], PS_FLAGS[1], "-Command", "echo ok"];
        if let Some(r) = run(&argv, 5) {
            if r.status.success() && String::from_utf8_lossy(&r.stdout).contains("ok") {
                return Some(match name {
                    "powershell" => "powershell",
                    _ => "pwsh",
                });
            }
        }
    }
    None
}

fn wayland_save(dest: &Path) -> bool {
    if run(&["wl-paste", "--list-types"], 3)
        .map(|r| r.status.success())
        .unwrap_or(false)
    {
        // PNG preferred; non-PNG payloads are left to the next backend
        // (hermes converts via PIL; here xclip serves image/png directly)
        if let Some(r) = run(&["wl-paste", "--type", "image/png"], 10) {
            if r.status.success() && !r.stdout.is_empty() && r.stdout.starts_with(b"\x89PNG") {
                let _ = std::fs::write(dest, &r.stdout);
                return true;
            }
        }
    }
    let _ = std::fs::remove_file(dest);
    false
}

fn xclip_save(dest: &Path) -> bool {
    // probe: does the X11 clipboard offer image/png?
    let probe = run(
        &["xclip", "-selection", "clipboard", "-t", "image/png", "-o"],
        3,
    );
    match probe {
        Some(r) if r.status.success() && r.stdout.starts_with(b"\x89PNG") => {
            let _ = std::fs::write(dest, &r.stdout);
            true
        }
        _ => {
            let _ = std::fs::remove_file(dest);
            false
        }
    }
}

fn windows_save(dest: &Path) -> bool {
    match get_ps_exe() {
        Some(ps) => ps_clipboard(ps, 15, "Windows", Some(dest)),
        None => false,
    }
}

fn linux_save(dest: &Path) -> bool {
    // WSL (powershell.exe) → Wayland (wl-paste) → X11 (xclip)
    if is_wsl() && ps_clipboard("powershell.exe", 15, "WSL", Some(dest)) {
        return true;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && wayland_save(dest) {
        return true;
    }
    xclip_save(dest)
}

fn macos_save(dest: &Path) -> bool {
    // pngpaste first (fast, handles more formats); osascript fallback
    if let Some(r) = run(&["pngpaste", &dest.to_string_lossy()], 10) {
        if r.status.success() && dest.exists() {
            return true;
        }
    }
    let script = format!(
        "set d to POSIX file \"{}\"\nset cb to the clipboard\nif class of cb is picture then\n\tset f to open for access d with write permission\n\tset eof f to 0\n\twrite (cb as PNG) to f\n\tclose access f\n\treturn \"ok\"\nend if",
        dest.display()
    );
    if let Some(r) = run(&["osascript", "-e", &script], 15) {
        if r.status.success() && dest.exists() {
            return true;
        }
    }
    let _ = std::fs::remove_file(dest);
    false
}

// ── public API ─────────────────────────────────────────────────────────────

/// Save the clipboard image to `dest` as PNG; true when an image was found
/// and written.
pub fn save_clipboard_image(dest: &Path) -> bool {
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    #[cfg(target_os = "macos")]
    {
        macos_save(dest)
    }
    #[cfg(target_os = "windows")]
    {
        windows_save(dest)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        linux_save(dest)
    }
}

/// Executables `save_clipboard_image()` can use on this host, in its fallback
/// order, installed or not.
pub fn clipboard_image_tools() -> Vec<&'static str> {
    if cfg!(target_os = "macos") {
        return vec!["pngpaste", "osascript"];
    }
    if cfg!(target_os = "windows") {
        return vec!["powershell", "pwsh"];
    }
    let mut tools = Vec::new();
    if is_wsl() {
        tools.push("powershell.exe");
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        tools.push("wl-paste");
    }
    tools.push("xclip");
    tools
}

/// Quick check: does the clipboard currently contain an image?
pub fn has_clipboard_image() -> bool {
    #[cfg(target_os = "macos")]
    {
        return run(&["pngpaste", "/dev/null"], 8)
            .map(|r| r.status.success())
            .unwrap_or(false);
    }
    #[cfg(target_os = "windows")]
    {
        return get_ps_exe().map(|ps| ps_clipboard(ps, 5, "Windows", None)).unwrap_or(false);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if is_wsl() && ps_clipboard("powershell.exe", 8, "WSL", None) {
            return true;
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && run(&["wl-paste", "--list-types"], 3)
                .map(|r| {
                    r.status.success()
                        && String::from_utf8_lossy(&r.stdout)
                            .lines()
                            .any(|l| l.starts_with("image/"))
                })
                .unwrap_or(false)
        {
            return true;
        }
        false
    }
}

/// Write the clipboard image to `dest`; `(exit code, JSON reply)` — the
/// `clipboard image` command contract.
pub fn extract_clipboard_image(dest: &Path) -> (i32, Value) {
    let dest = absolutize(dest);
    let mut written: Option<Value> = None;
    // Extract into a private directory beside dest, then rename over it: a
    // failed extraction deletes its target, so dest itself is only ever
    // replaced by a full image.
    let parent = dest.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    if let Err(e) = std::fs::create_dir_all(&parent) {
        return write_failed(&dest, &e.to_string());
    }
    if !writable_dir(&parent) {
        return write_failed(&dest, "directory is not writable");
    }
    if dest.symlink_metadata().is_ok() && (dest.is_dir() || !writable_file(&dest)) {
        return write_failed(&dest, "file is not writable");
    }
    let staged = parent.join(format!(".ulnclaw-clipboard-{}", std::process::id()));
    if save_clipboard_image(&staged) {
        if let Ok(bytes) = std::fs::read(&staged) {
            if !bytes.is_empty() {
                written = Some(json!({
                    "ok": true,
                    "path": dest.to_string_lossy(),
                    "mime": mime(&bytes[..bytes.len().min(16)]),
                    "bytes": bytes.len(),
                }));
                if dest.exists() {
                    // keep an overwritten file's mode: a 0600 temp file stays private
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Ok(meta) = std::fs::metadata(&dest) {
                            let _ = std::fs::set_permissions(
                                &staged,
                                std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
                            );
                        }
                    }
                }
                let _ = std::fs::rename(&staged, &dest);
            }
        }
        let _ = std::fs::remove_file(&staged);
    } else {
        let _ = std::fs::remove_file(&staged);
    }
    if let Some(w) = written {
        return (EXIT_OK, w);
    }
    // Distinguish "no image" from "no tool"
    let tools = clipboard_image_tools();
    let any_tool = tools.iter().any(|t| !which_missing(t));
    if !any_tool {
        return (
            EXIT_NO_TOOL,
            json!({
                "ok": false,
                "reason": "no_tool",
                "tools": tools,
                "message": format!("no clipboard tool found; install one of: {}", tools.join(", ")),
            }),
        );
    }
    (
        EXIT_NO_IMAGE,
        json!({
            "ok": false,
            "reason": "no_image",
            "message": "the clipboard holds no image",
        }),
    )
}

fn write_failed(dest: &Path, msg: &str) -> (i32, Value) {
    (
        EXIT_WRITE_FAILED,
        json!({
            "ok": false,
            "reason": "write_failed",
            "message": format!("cannot write {}: {}", dest.display(), msg),
        }),
    )
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|c| c.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    }
}

fn writable_dir(dir: &Path) -> bool {
    let probe = dir.join(format!(".ulnclaw-write-probe-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn writable_file(f: &Path) -> bool {
    std::fs::OpenOptions::new().append(true).open(f).is_ok()
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for b in s.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if b == b'=' {
            break;
        }
        let v = CHARS
            .iter()
            .position(|c| *c == b)
            .ok_or_else(|| "invalid base64".to_string())? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

// ── CLI ────────────────────────────────────────────────────────────────────

/// `ulnclaw clipboard image --out PATH [--json]` — returns the process exit code.
pub fn clipboard_cmd(out_path: &Path, json_out: bool) -> i32 {
    let (code, reply) = extract_clipboard_image(out_path);
    if json_out {
        println!("{reply}");
    } else if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        println!(
            "{}",
            reply.get("path").and_then(Value::as_str).unwrap_or("")
        );
    } else {
        eprintln!(
            "{}",
            reply.get("message").and_then(Value::as_str).unwrap_or("")
        );
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_by_magic_bytes() {
        assert_eq!(mime(b"\x89PNG\r\n\x1a\nxxxx"), "image/png");
        assert_eq!(mime(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(mime(b"GIF89a"), "image/gif");
        assert_eq!(mime(b"BMxxxx"), "image/bmp");
        assert_eq!(mime(b"RIFF????WEBPVP8 "), "image/webp");
        assert_eq!(mime(b"II*\x00xxxx"), "image/tiff");
        assert_eq!(mime(b"MM\x00*xxxx"), "image/tiff");
        assert_eq!(mime(b"not an image"), "application/octet-stream");
    }

    #[test]
    fn base64_roundtrip() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        assert!(base64_decode("!!!").is_err());
        // whitespace tolerated (PowerShell may wrap long base64)
        assert_eq!(base64_decode("aGVs\nbG8=").unwrap(), b"hello");
    }

    #[test]
    fn tools_list_matches_platform() {
        let tools = clipboard_image_tools();
        if cfg!(target_os = "windows") {
            assert_eq!(tools, vec!["powershell", "pwsh"]);
        } else if cfg!(target_os = "macos") {
            assert_eq!(tools, vec!["pngpaste", "osascript"]);
        } else {
            assert!(tools.contains(&"xclip"));
        }
    }

    #[test]
    fn extract_reports_no_image_or_no_tool() {
        // On a headless CI box with no clipboard image, the reply is a
        // structured no_image/no_tool — never a panic.
        let tmp = std::env::temp_dir().join(format!("ulnclaw-clip-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let dest = tmp.join("clip.png");
        let (code, reply) = extract_clipboard_image(&dest);
        assert!(code == EXIT_OK || code == EXIT_NO_IMAGE || code == EXIT_NO_TOOL);
        assert!(reply.get("ok").is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
