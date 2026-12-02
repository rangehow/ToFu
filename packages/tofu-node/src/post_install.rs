//! Post-install optional component detection, first-launch marker, and installer.
//!
//! Replaces the non-UI core of `desktop/post_install.py` and aligns Chromium
//! binary detection with `chromium_env.py` (checking both full builds and
//! headless shells across Playwright's managed registry and system PATH).

use crate::config;
use serde_json::{json, Value};
use std::fs;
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

/// Install Playwright Chromium (`--only-shell`), returning `(success, machine_token)`.
pub fn install_chromium(
    python_exe: Option<&str>,
    frozen_exe: Option<&str>,
    timeout_secs: u64,
) -> (bool, String) {
    let mut cmd = if let Some(frozen) = frozen_exe.filter(|s| !s.is_empty()) {
        let mut c = Command::new(frozen);
        c.env("TOFU_PLAYWRIGHT_INSTALL", "1");
        c
    } else {
        let py = python_exe
            .filter(|s| !s.is_empty())
            .unwrap_or(if cfg!(windows) { "python" } else { "python3" });
        let mut c = Command::new(py);
        c.args(["-m", "playwright", "install", "--only-shell", "chromium"]);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (false, "chromium_no_module".into());
        }
        Err(err) => return (false, format!("detail:{err}")),
    };

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (false, "chromium_timeout".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return (false, format!("detail:{err}")),
        }
    }

    match child.wait_with_output() {
        Ok(out) if out.status.success() => (true, "chromium_ok".into()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            (false, format!("detail:{detail}"))
        }
        Err(err) => (false, format!("detail:{err}")),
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
}
