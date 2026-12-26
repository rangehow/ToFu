//! Standalone Chromium `--app=` desktop window launching and default browser fallback.

use crate::geometry::{compute_surface_geometry, SurfaceKind, WindowGeometry};
use crate::window::{
    configure_background_command, primary_work_area_dip, style_app_window_for_pid, WindowFrameStyle,
};
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tofu_bytes_util::path_norm::normalize_path;

/// Optional standalone app-window chrome, profile isolation, and Win32 frame styling.
#[derive(Clone, Debug, Default)]
pub struct DesktopSurfaceOptions<'a> {
    pub profile_dir: Option<&'a Path>,
    pub icon_path: Option<&'a Path>,
    pub frame_style: Option<WindowFrameStyle>,
    pub geometry: Option<WindowGeometry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenedSurface {
    AppWindow { pid: u32 },
    BrowserTab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMode {
    App,
    Browser,
}

pub fn configured_window_mode(force_browser_tab: bool) -> WindowMode {
    if force_browser_tab {
        return WindowMode::Browser;
    }
    match std::env::var("TOFU_DESKTOP_WINDOW_MODE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("browser" | "tab" | "default") => WindowMode::Browser,
        _ => WindowMode::App,
    }
}

pub fn is_loopback_http_url(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://localhost:")
        || url.starts_with("http://[::1]:")
}

/// Pre-seed an isolated Chromium app-shell profile directory so Chrome/Edge
/// opens cleanly with zero first-run tour, sign-in nag, or translate banner.
/// Existing user preferences (theme, layout) are preserved untouched.
pub fn prepare_isolated_shell_profile(profile_dir: &Path) -> io::Result<()> {
    let default_dir = profile_dir.join("Default");
    std::fs::create_dir_all(&default_dir)?;
    let first_run = profile_dir.join("First Run");
    if !first_run.exists() {
        let _ = std::fs::write(&first_run, b"");
    }
    let prefs_path = default_dir.join("Preferences");
    if !prefs_path.exists() {
        let initial_prefs = json!({
            "browser": {
                "has_seen_welcome_page": true,
                "check_default_browser": false
            },
            "edge": {
                "fre": {
                    "has_completed": true
                }
            },
            "profile": {
                "exit_type": "Normal",
                "exited_cleanly": true
            },
            "translate": {
                "enabled": false
            }
        });
        let _ = std::fs::write(&prefs_path, initial_prefs.to_string());
    }
    Ok(())
}

/// Build the clean, dedicated Chromium `--app=` argument list for a Tofu
/// standalone desktop window.
pub fn build_chromium_app_args(
    launch_url: &str,
    geom: WindowGeometry,
    profile_dir: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        format!("--app={launch_url}"),
        format!("--window-size={},{}", geom.width, geom.height),
        format!("--window-position={},{}", geom.x, geom.y),
        "--new-window".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-sync".into(),
        "--disable-default-apps".into(),
        "--disable-component-extensions-with-background-pages".into(),
        "--disable-features=Translate,msEdgeSidebarV2,EdgeDiscover,msEdgeMiniMenu,HubApps".into(),
    ];
    if let Some(dir) = profile_dir {
        let clean = normalize_path(dir.to_path_buf());
        args.push(format!("--user-data-dir={}", clean.to_string_lossy()));
    }
    #[cfg(target_os = "linux")]
    args.push("--class=Tofu".into());
    args
}

/// Discover an installed Chromium-family browser supporting `--app=` standalone windows.
pub fn discover_chromium_app_browser() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut roots: Vec<PathBuf> = Vec::new();
        for key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    roots.push(PathBuf::from(trimmed));
                }
            }
        }
        // Prefer Chrome if explicitly installed by the user, otherwise Edge
        // (present on every Windows 10/11 machine), then Brave.
        let rels = [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ];
        for rel in rels {
            for root in &roots {
                let candidate = root.join(rel);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let candidates = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ];
        for path in candidates {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let home_apps = Path::new(&home).join("Applications");
            for rel in [
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Brave Browser.app/Contents/MacOS/Brave Browser",
                "Chromium.app/Contents/MacOS/Chromium",
            ] {
                let p = home_apps.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let path_var = std::env::var_os("PATH")?;
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "microsoft-edge-stable",
            "chromium",
            "chromium-browser",
            "brave-browser",
        ];
        for name in names {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

/// Mark a workspace URL launched inside a standalone Chromium `--app=` window
/// with `desktop=1` so the web shell immediately recognizes desktop app chrome
/// before first paint (and strips the flag cleanly via `history.replaceState`).
pub fn decorate_desktop_app_url(url: &str) -> String {
    let (without_hash, hash) = match url.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (url, None),
    };
    let already_has_flag = without_hash
        .split_once('?')
        .is_some_and(|(_, q)| q.split('&').any(|pair| pair == "desktop=1"));
    if already_has_flag {
        return url.to_owned();
    }
    let sep = if without_hash.contains('?') { '&' } else { '?' };
    match hash {
        Some(h) => format!("{without_hash}{sep}desktop=1#{h}"),
        None => format!("{without_hash}{sep}desktop=1"),
    }
}

pub fn resolved_surface_geometry(
    kind: SurfaceKind,
    opts: &DesktopSurfaceOptions<'_>,
) -> WindowGeometry {
    opts.geometry
        .unwrap_or_else(|| compute_surface_geometry(kind, primary_work_area_dip()))
}

fn spawn_chromium_app_window(
    browser: &Path,
    url: &str,
    kind: SurfaceKind,
    opts: &DesktopSurfaceOptions<'_>,
) -> io::Result<u32> {
    let geom = resolved_surface_geometry(kind, opts);
    let launch_url = match kind {
        SurfaceKind::Splash | SurfaceKind::Dialog => url.to_owned(),
        SurfaceKind::Workspace => decorate_desktop_app_url(url),
    };
    if let Some(profile_dir) = opts.profile_dir {
        let _ = prepare_isolated_shell_profile(profile_dir);
    }
    let args = build_chromium_app_args(&launch_url, geom, opts.profile_dir);
    let mut cmd = Command::new(browser);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_background_command(&mut cmd);
    let child = cmd.spawn()?;
    if let Some(style) = opts.frame_style {
        style_app_window_for_pid(child.id(), opts.icon_path.map(Path::to_path_buf), style);
    }
    Ok(child.id())
}

pub fn open_default_browser_url(url: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        if crate::windows::open_url_native(url).is_ok() {
            return Ok(());
        }
        let mut command = Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        configure_background_command(&mut command);
        return command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ());
    }
    #[cfg(target_os = "macos")]
    {
        return Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ());
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }
}

/// Open `url` in the unified Tofu desktop surface with explicit isolated
/// profile, icon, and native Win32 outer-frame styling.
pub fn open_desktop_surface_with_options(
    url: &str,
    kind: SurfaceKind,
    mode: WindowMode,
    opts: &DesktopSurfaceOptions<'_>,
) -> io::Result<OpenedSurface> {
    if mode == WindowMode::App {
        if let Some(browser) = discover_chromium_app_browser() {
            if let Ok(pid) = spawn_chromium_app_window(&browser, url, kind, opts) {
                return Ok(OpenedSurface::AppWindow { pid });
            }
        }
    }
    open_default_browser_url(url)?;
    Ok(OpenedSurface::BrowserTab)
}

/// Open `url` in the unified Tofu desktop surface: a standalone borderless-bar
/// Chromium app window when available and enabled, else the OS default browser.
pub fn open_desktop_surface(
    url: &str,
    kind: SurfaceKind,
    mode: WindowMode,
) -> io::Result<OpenedSurface> {
    open_desktop_surface_with_options(url, kind, mode, &DesktopSurfaceOptions::default())
}
