//! Post-install optional component detection, first-launch marker, and installer.
//!
//! Replaces the non-UI core of `desktop/post_install.py` and aligns Chromium
//! binary detection with `chromium_env.py` (checking both full builds and
//! headless shells across Playwright's managed registry and system PATH).

use crate::config;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Executable paths relative to a Playwright build directory, most-capable first.
const CHROMIUM_REL_PATHS: &[&str] = &[
    // Full builds — Linux, macOS, Windows
    "chrome-linux64/chrome",
    "chrome-linux/chrome",
    "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
    "chrome-mac-arm64/Chromium.app/Contents/MacOS/Chromium",
    "chrome-win64/chrome.exe",
    "chrome-win/chrome.exe",
    // Headless shells — Linux, macOS, Windows
    "chrome-headless-shell-linux64/chrome-headless-shell",
    "chrome-headless-shell-mac/chrome-headless-shell",
    "chrome-headless-shell-mac-x64/chrome-headless-shell",
    "chrome-headless-shell-mac-arm64/chrome-headless-shell",
    "chrome-headless-shell-win64/chrome-headless-shell.exe",
    "chrome-headless-shell-win/chrome-headless-shell.exe",
    "chrome-linux/headless_shell",
];

const SYSTEM_BROWSERS: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "msedge",
];

pub const COMPONENT_CHROMIUM_KEY: &str = "chromium";
pub const COMPONENT_CHROMIUM_NAME: &str = "Browser Engine (Chromium)";
pub const COMPONENT_CHROMIUM_DESC: &str =
    "Enables advanced web page fetching, JavaScript rendering, and browser automation. Required for fetch_url on JS-heavy sites.";

pub fn resolve_data_dir(explicit: Option<&str>) -> PathBuf {
    if let Some(dir) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(env_dir) = std::env::var_os("TOFU_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_dir);
    }
    config::home_dir().join(".tofu").join("data")
}

pub fn first_launch_marker(data_dir: &Path) -> PathBuf {
    data_dir.join(".components_prompted")
}

pub fn is_first_launch(data_dir: &Path) -> bool {
    !first_launch_marker(data_dir).is_file()
}

pub fn mark_prompted(data_dir: &Path) -> Result<PathBuf, String> {
    let marker = first_launch_marker(data_dir);
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create data dir {}: {e}", parent.display()))?;
    }
    fs::write(&marker, b"1").map_err(|e| format!("write marker {}: {e}", marker.display()))?;
    Ok(marker)
}

/// Resolve Playwright's managed browser registry directory (matching `chromium_env.playwright_registry`).
pub fn playwright_registry() -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let trimmed = override_path.trim();
        if trimmed == "0" {
            // Package-local `.local-browsers` is Python-package relative; caller may
            // pass it explicitly via `TOFU_PLAYWRIGHT_LOCAL_BROWSERS` when needed.
            return std::env::var_os("TOFU_PLAYWRIGHT_LOCAL_BROWSERS")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
        }
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return Some(if p.is_absolute() {
                p
            } else {
                std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
            });
        }
    }
    let home = config::home_dir();
    if cfg!(target_os = "macos") {
        Some(home.join("Library").join("Caches").join("ms-playwright"))
    } else if cfg!(windows) {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        Some(base.join("ms-playwright"))
    } else if cfg!(target_os = "linux") {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"));
        Some(base.join("ms-playwright"))
    } else {
        None
    }
}

fn build_revision(name: &str) -> i64 {
    let after_dash = name.rsplit_once('-').map(|(_, t)| t).unwrap_or(name);
    let tail = after_dash
        .rsplit_once('_')
        .map(|(_, t)| t)
        .unwrap_or(after_dash);
    tail.parse::<i64>().unwrap_or(0)
}

fn which_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{binary}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

/// Every usable Chromium executable, ranked newest revision -> full build -> shell -> system.
pub fn chromium_binaries(include_system: bool) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    if let Some(root) = playwright_registry().filter(|p| p.is_dir()) {
        if let Ok(entries) = fs::read_dir(&root) {
            let mut ranked: Vec<(i64, usize, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if !name.starts_with("chromium-") && !name.starts_with("chromium_") {
                    continue;
                }
                let rev = build_revision(&name);
                let build_dir = root.join(&name);
                for (tier, rel) in CHROMIUM_REL_PATHS.iter().enumerate() {
                    let mut path = build_dir.clone();
                    for seg in rel.split('/') {
                        path.push(seg);
                    }
                    if path.is_file() {
                        ranked.push((-rev, tier, path));
                    }
                }
            }
            ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            for (_, _, path) in ranked {
                if !found.contains(&path) {
                    found.push(path);
                }
            }
        }
    }
    if include_system {
        for name in SYSTEM_BROWSERS {
            if let Some(path) = which_on_path(name) {
                if !found.contains(&path) {
                    found.push(path);
                }
            }
        }
    }
    found
}

/// The best Chromium executable to use, honoring `HYPERFRAMES_BROWSER_PATH`.
pub fn chromium_executable(include_system: bool) -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var("HYPERFRAMES_BROWSER_PATH") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    chromium_binaries(include_system).into_iter().next()
}

pub fn status_json(data_dir: &Path, include_system: bool) -> Value {
    let exe = chromium_executable(include_system);
    let installed = exe.is_some();
    let comp = json!({
        "key": COMPONENT_CHROMIUM_KEY,
        "name": COMPONENT_CHROMIUM_NAME,
        "description": COMPONENT_CHROMIUM_DESC,
        "recommended": true,
        "installed": installed,
        "executable": exe.map(|p| p.to_string_lossy().into_owned()),
    });
    let uninstalled = if installed {
        vec![]
    } else {
        vec![COMPONENT_CHROMIUM_KEY]
    };
    json!({
        "data_dir": data_dir.to_string_lossy(),
        "marker_path": first_launch_marker(data_dir).to_string_lossy(),
        "first_launch": is_first_launch(data_dir),
        "components": [comp],
        "uninstalled": uninstalled,
    })
}

const INSTALL_OUTPUT_CAP: usize = 256 * 1024;

fn drain_bounded(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = (cap - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

/// Run an explicit bundled Chromium installer binary when provided, returning
/// `(success, machine_token)`.
///
/// Legacy `python3 -m playwright install` subprocess spawning was retired; when
/// no explicit `frozen_exe` installer is supplied, return pure-Rust guidance.
pub fn install_chromium(
    _python_exe: Option<&str>,
    frozen_exe: Option<&str>,
    timeout_secs: u64,
) -> (bool, String) {
    let Some(frozen) = frozen_exe.filter(|s| !s.is_empty()) else {
        return (
            false,
            "detail:Automatic Python Playwright installation was retired; install Chromium or Google Chrome via your system package manager or set HYPERFRAMES_BROWSER_PATH.".into(),
        );
    };

    let mut cmd = Command::new(frozen);
    cmd.env("TOFU_PLAYWRIGHT_INSTALL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (false, "chromium_no_module".into());
        }
        Err(err) => return (false, format!("detail:{err}")),
    };

    // Drain stdout and stderr concurrently so a verbose installer can never
    // fill an OS pipe buffer and deadlock while waiting for completion.
    let stdout_reader = child
        .stdout
        .take()
        .map(|pipe| std::thread::spawn(move || drain_bounded(pipe, INSTALL_OUTPUT_CAP)));
    let stderr_reader = child
        .stderr
        .take()
        .map(|pipe| std::thread::spawn(move || drain_bounded(pipe, INSTALL_OUTPUT_CAP)));

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("chromium_timeout".to_owned());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("detail:{err}"));
            }
        }
    };

    let stdout_bytes = stdout_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    match status {
        Ok(st) if st.success() => (true, "chromium_ok".into()),
        Ok(_) => {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let stdout = String::from_utf8_lossy(&stdout_bytes);
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            (false, format!("detail:{detail}"))
        }
        Err(token) => (false, token),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_lifecycle_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_first_launch(dir.path()));
        let marker = mark_prompted(dir.path()).unwrap();
        assert!(marker.is_file());
        assert!(!is_first_launch(dir.path()));
    }

    #[test]
    fn build_revision_parses_numeric_suffix() {
        assert_eq!(build_revision("chromium_headless_shell-1223"), 1223);
        assert_eq!(build_revision("chromium-1148"), 1148);
        assert_eq!(build_revision("chromium-unknown"), 0);
    }

    #[test]
    fn chromium_binaries_ranks_full_over_shell_and_newer_first() {
        let dir = tempfile::tempdir().unwrap();
        let shell_old = dir
            .path()
            .join("chromium_headless_shell-1100")
            .join("chrome-headless-shell-linux64")
            .join("chrome-headless-shell");
        let shell_new = dir
            .path()
            .join("chromium_headless_shell-1223")
            .join("chrome-headless-shell-linux64")
            .join("chrome-headless-shell");
        let full_new = dir
            .path()
            .join("chromium-1223")
            .join("chrome-linux64")
            .join("chrome");
        for p in [&shell_old, &shell_new, &full_new] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"bin").unwrap();
        }
        // Test the ranking logic directly without mutating process env (parallel-safe)
        let mut ranked: Vec<(i64, usize, PathBuf)> = Vec::new();
        for entry in fs::read_dir(dir.path()).unwrap().flatten() {
            let name = entry.file_name().to_str().unwrap().to_string();
            let rev = build_revision(&name);
            for (tier, rel) in CHROMIUM_REL_PATHS.iter().enumerate() {
                let mut p = dir.path().join(&name);
                for seg in rel.split('/') {
                    p.push(seg);
                }
                if p.is_file() {
                    ranked.push((-rev, tier, p));
                }
            }
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let ordered: Vec<PathBuf> = ranked.into_iter().map(|(_, _, p)| p).collect();
        assert_eq!(ordered, vec![full_new, shell_new, shell_old]);
    }

    #[test]
    fn install_chromium_without_frozen_exe_returns_guidance_without_spawning_python() {
        let (ok, token) = install_chromium(Some("python3"), None, 5);
        assert!(!ok);
        assert!(token.contains("retired"), "{token}");
        assert!(token.contains("HYPERFRAMES_BROWSER_PATH"), "{token}");
    }

    #[cfg(unix)]
    #[test]
    fn install_chromium_drains_large_piped_output_without_deadlock() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-installer.sh");
        // Write >128 KiB to both stdout and stderr to exceed Linux's 64 KiB pipe buffer.
        fs::write(
            &script,
            "#!/bin/sh\nline='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\n\
             block=\"$line$line$line$line$line$line$line$line$line$line$line$line$line$line$line$line\"\n\
             i=0\nwhile [ \"$i\" -lt 160 ]; do\n  printf '%s\\n' \"$block\"\n  printf '%s\\n' \"$block\" >&2\n  i=$((i + 1))\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let (ok, token) = install_chromium(None, Some(script.to_str().unwrap()), 10);
        assert!(ok, "expected success, got {token}");
        assert_eq!(token, "chromium_ok");
    }
}
