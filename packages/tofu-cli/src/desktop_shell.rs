//! Unified cross-platform desktop launch shell (Windows / macOS / Linux).
//!
//! Responsibilities:
//! 1. Bilingual locale detection (`TOFU_LANG`, OS locale, fallback EN).
//! 2. Standalone Chromium `--app=` desktop window launch with clean OS default
//!    browser fallback (`ShellExecuteW`, `open`, `xdg-open`).
//! 3. Unified native OS error dialogs (`MessageBoxW`, `osascript`, `zenity`/`kdialog`).
//! 4. Instant in-process loopback branded splash & recovery UI so double-clicking
//!    `Tofu` gives immediate visual feedback (<100ms), live startup stages,
//!    transparent port auto-switch notices, seamless handoff to the workspace,
//!    and interactive recovery (Retry / Switch to Free Port / Copy Diagnostics)
//!    on failure — identical across Windows, macOS, and Linux with zero extra
//!    Cargo dependencies.

use serde_json::json;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) const EMBEDDED_FAVICON_SVG: &str =
    include_str!("../../../static/icons/tofu-welcome.svg");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopLang {
    En,
    Zh,
}

impl DesktopLang {
    pub fn is_zh(self) -> bool {
        self == DesktopLang::Zh
    }

    pub fn html_lang(self) -> &'static str {
        match self {
            DesktopLang::Zh => "zh-CN",
            DesktopLang::En => "en",
        }
    }
}

fn lang_of(raw: &str) -> Option<DesktopLang> {
    let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if norm.is_empty() {
        None
    } else if norm.starts_with("zh") || norm.starts_with("chinese") {
        Some(DesktopLang::Zh)
    } else {
        Some(DesktopLang::En)
    }
}

/// Detect the desktop UI language using the same precedence as `tofu-node`:
/// `TOFU_LANG`, then OS user locale, then `LC_ALL`/`LC_MESSAGES`/`LANG`, else EN.
pub fn detect_lang() -> DesktopLang {
    if let Ok(explicit) = std::env::var("TOFU_LANG") {
        if let Some(lang) = lang_of(&explicit) {
            return lang;
        }
    }
    if let Some(os) = os_locale().as_deref().and_then(lang_of) {
        return os;
    }
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(raw) = std::env::var(key) {
            if let Some(lang) = lang_of(&raw) {
                return lang;
            }
        }
    }
    DesktopLang::En
}

#[cfg(windows)]
fn os_locale() -> Option<String> {
    tofu_manager::win32::user_locale_name()
}

#[cfg(target_os = "macos")]
fn os_locale() -> Option<String> {
    let output = Command::new("defaults")
        .args(["read", "-g", "AppleLocale"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_locale() -> Option<String> {
    None
}

// ── Unified Surface Launching (Standalone App Window + Browser Fallback) ────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    Splash,
    Dialog,
    Workspace,
}

/// Centered window bounds in logical DIPs (compatible with Chromium `--window-size`
/// and `--window-position`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowGeometry {
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

/// Optional standalone app-window chrome, profile isolation, and Win32 frame styling.
#[derive(Clone, Debug, Default)]
pub struct DesktopSurfaceOptions<'a> {
    pub profile_dir: Option<&'a Path>,
    pub icon_path: Option<&'a Path>,
    pub frame_style: Option<tofu_manager::win32::WindowFrameStyle>,
    pub geometry: Option<WindowGeometry>,
}

/// Compute harmonious, DPI-aware centered window proportions for `kind` given
/// an optional monitor work area (excluding taskbar/dock).
///
/// Never overflows standard 1080p@125% (1536×816) or 1080p@150% (1280×672)
/// Windows laptop displays while keeping an editorial ~16:10 workspace ratio.
pub fn compute_surface_geometry(
    kind: SurfaceKind,
    work_area: Option<tofu_manager::win32::WorkArea>,
) -> WindowGeometry {
    let area = work_area.unwrap_or(tofu_manager::win32::WorkArea {
        x: 0,
        y: 0,
        width: 1536,
        height: 864,
    });
    match kind {
        SurfaceKind::Splash => {
            let max_w = (area.width - 32).max(360);
            let max_h = (area.height - 32).max(320);
            let width = 440.min(max_w);
            let height = 380.min(max_h);
            let x = area.x + (area.width - width) / 2;
            let y = area.y + ((area.height - height) * 44) / 100;
            WindowGeometry {
                width,
                height,
                x: x.max(area.x),
                y: y.max(area.y),
            }
        }
        SurfaceKind::Dialog => {
            let max_w = (area.width - 32).max(400);
            let max_h = (area.height - 40).max(460);
            let width = 480.min(max_w);
            let height = 620.min(max_h);
            let x = area.x + (area.width - width) / 2;
            let y = area.y + ((area.height - height) * 45) / 100;
            WindowGeometry {
                width,
                height,
                x: x.max(area.x),
                y: y.max(area.y),
            }
        }
        SurfaceKind::Workspace => {
            let max_w = (area.width - 32).max(760);
            let max_h = (area.height - 28).max(540);
            let target_w = ((i64::from(area.width) * 84) / 100) as i32;
            let target_h = ((i64::from(area.height) * 88) / 100) as i32;
            let mut width = target_w.clamp(1040.min(max_w), 1480.min(max_w));
            let mut height = target_h.clamp(660.min(max_h), 920.min(max_h));
            // Maintain a balanced desktop aspect ratio (~1.42 .. 1.72) without
            // clipping against the monitor work area.
            let max_ratio_w = ((i64::from(height) * 172) / 100) as i32;
            if width > max_ratio_w {
                width = max_ratio_w.max(960.min(max_w));
            }
            let max_ratio_h = ((i64::from(width) * 100) / 142) as i32;
            if height > max_ratio_h && max_ratio_h >= 600.min(max_h) {
                height = max_ratio_h;
            }
            let x = area.x + (area.width - width) / 2;
            let y = area.y + ((area.height - height) * 46) / 100;
            WindowGeometry {
                width,
                height,
                x: x.max(area.x),
                y: y.max(area.y),
            }
        }
    }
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
        let clean = tofu_manager::win32::normalize_path(dir.to_path_buf());
        args.push(format!("--user-data-dir={}", clean.to_string_lossy()));
    }
    #[cfg(target_os = "linux")]
    args.push("--class=Tofu".into());
    args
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

fn discover_chromium_app_browser() -> Option<PathBuf> {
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
    tofu_manager::win32::configure_background_command(&mut cmd);
    let child = cmd.spawn()?;
    if let Some(style) = opts.frame_style {
        tofu_manager::win32::style_app_window_for_pid(
            child.id(),
            opts.icon_path.map(Path::to_path_buf),
            style,
        );
    }
    Ok(child.id())
}

pub fn open_default_browser_url(url: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        if tofu_manager::win32::open_url_native(url).is_ok() {
            return Ok(());
        }
        let mut command = Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        tofu_manager::win32::configure_background_command(&mut command);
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

fn resolved_surface_geometry(
    kind: SurfaceKind,
    opts: &DesktopSurfaceOptions<'_>,
) -> WindowGeometry {
    opts.geometry.unwrap_or_else(|| {
        compute_surface_geometry(kind, tofu_manager::win32::primary_work_area_dip())
    })
}

// ── Unified Native Error Dialog (Windows / macOS / Linux) ───────────────────

#[cfg(not(any(windows, target_os = "macos")))]
fn program_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

/// Show a native OS modal error dialog across Windows, macOS, and Linux.
pub fn show_native_error_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        tofu_manager::win32::show_error_dialog(title, message);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display alert (item 1 of argv) message (item 2 of argv) as critical",
                "-e",
                "end run",
                title,
                message,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if program_on_path("zenity") {
            let _ = Command::new("zenity")
                .args([
                    "--error",
                    "--width=520",
                    &format!("--title={title}"),
                    &format!("--text={message}"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        } else if program_on_path("kdialog") {
            let _ = Command::new("kdialog")
                .args(["--title", title, "--error", message])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

// ── Bilingual Startup Diagnosis ─────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupDiagnosis {
    pub title: String,
    pub explanation: String,
    pub hint: String,
    pub is_port_conflict: bool,
}

pub fn is_port_conflict_message(summary: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    (lower.contains("port ")
        && (lower.contains("owned by")
            || lower.contains("already in use")
            || lower.contains("occupied")
            || lower.contains("busy")
            || lower.contains("conflict")))
        || lower.contains("address already in use")
        || lower.contains("eaddrinuse")
}

pub fn diagnose_startup_error(summary: &str, lang: DesktopLang) -> StartupDiagnosis {
    let lower = summary.to_ascii_lowercase();
    if is_port_conflict_message(summary) {
        return StartupDiagnosis {
            title: if lang.is_zh() {
                "指定端口已被占用".into()
            } else {
                "Selected port is already in use".into()
            },
            explanation: if lang.is_zh() {
                "另一个本地程序正在使用您指定的端口。可以直接让 Tofu 自动切换到空闲端口启动。"
                    .into()
            } else {
                "Another local process is listening on the requested port. Tofu can automatically pick an open loopback port for you.".into()
            },
            hint: if lang.is_zh() {
                "点击下方「自动切换空闲端口启动」即可立即恢复，无需手动查杀进程。".into()
            } else {
                "Click “Auto-Switch Free Port” below to launch immediately without stopping other apps.".into()
            },
            is_port_conflict: true,
        };
    }
    if lower.contains("permission denied") || lower.contains("read-only") {
        return StartupDiagnosis {
            title: if lang.is_zh() {
                "目录权限不足".into()
            } else {
                "Directory permission denied".into()
            },
            explanation: if lang.is_zh() {
                "Tofu 无法在当前安装目录或数据目录中写入运行时文件。".into()
            } else {
                "Tofu could not write runtime files inside its install or data directory.".into()
            },
            hint: if lang.is_zh() {
                "请确认安装目录可写，或将便携版解压至用户目录后重试。".into()
            } else {
                "Ensure the install or user data folder is writable, or extract portable builds into your user directory.".into()
            },
            is_port_conflict: false,
        };
    }
    if lower.contains("storage") || lower.contains("tofudb") || lower.contains("lock") {
        return StartupDiagnosis {
            title: if lang.is_zh() {
                "本地存储初始化受阻".into()
            } else {
                "Local storage could not initialize".into()
            },
            explanation: if lang.is_zh() {
                "另一个进程可能正在使用同一数据目录，或磁盘空间不足。".into()
            } else {
                "Another process may still hold the data directory lock, or disk space may be low."
                    .into()
            },
            hint: if lang.is_zh() {
                "请稍候几秒点击重试，或查看下方日志定位占用进程。".into()
            } else {
                "Wait a few seconds and click Retry, or expand Technical Details below.".into()
            },
            is_port_conflict: false,
        };
    }
    StartupDiagnosis {
        title: if lang.is_zh() {
            "Tofu 启动未能完成".into()
        } else {
            "Tofu could not finish starting".into()
        },
        explanation: if lang.is_zh() {
            "本地服务在启动过程中遇到了意外错误。你可以直接重试，或复制诊断信息以便排查。".into()
        } else {
            "The local service ran into an unexpected error during startup. You can retry directly or copy the diagnostic report.".into()
        },
        hint: if lang.is_zh() {
            "详细错误与日志路径已汇总在下方诊断面板中。".into()
        } else {
            "Full details and log file paths are included in Technical Details below.".into()
        },
        is_port_conflict: false,
    }
}

// ── In-Process Branded Splash & Recovery HTTP Server ────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashStep {
    Preparing = 0,
    Storage = 1,
    Server = 2,
    Opening = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashPhase {
    Starting,
    ReadyTab,
    Error,
}

impl SplashPhase {
    fn as_str(self) -> &'static str {
        match self {
            SplashPhase::Starting => "starting",
            SplashPhase::ReadyTab => "ready",
            SplashPhase::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashAction {
    RetrySame,
    RetryAutoPort,
    Quit,
}

#[derive(Clone, Debug)]
struct SplashState {
    phase: SplashPhase,
    step: SplashStep,
    detail: Option<String>,
    port_notice: Option<String>,
    target_url: Option<String>,
    error_title: Option<String>,
    error_explanation: Option<String>,
    error_hint: Option<String>,
    error_raw: Option<String>,
    can_auto_port: bool,
    logs_dir: Option<String>,
    diagnostics: Option<String>,
    pending_action: Option<SplashAction>,
    handoff_observed: bool,
}

impl Default for SplashState {
    fn default() -> Self {
        Self {
            phase: SplashPhase::Starting,
            step: SplashStep::Preparing,
            detail: None,
            port_notice: None,
            target_url: None,
            error_title: None,
            error_explanation: None,
            error_hint: None,
            error_raw: None,
            can_auto_port: false,
            logs_dir: None,
            diagnostics: None,
            pending_action: None,
            handoff_observed: false,
        }
    }
}

pub struct DesktopSplashServer {
    port: u16,
    lang: DesktopLang,
    version: String,
    #[cfg(test)]
    csrf_token: String,
    shared: Arc<(Mutex<SplashState>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn generate_csrf_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|err| io::Error::other(format!("CSPRNG unavailable for CSRF token: {err}")))?;
    Ok(hex::encode(bytes))
}

impl DesktopSplashServer {
    pub fn start(lang: DesktopLang, version: String) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let csrf_token = generate_csrf_token()?;
        let shared = Arc::new((Mutex::new(SplashState::default()), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let html = Arc::new(render_splash_html(lang, &version, &csrf_token));

        let srv_shared = Arc::clone(&shared);
        let srv_shutdown = Arc::clone(&shutdown);
        let srv_csrf = Arc::new(csrf_token.clone());
        let srv_version = Arc::new(version.clone());
        let handle = std::thread::Builder::new()
            .name("tofu-desktop-splash".into())
            .spawn(move || {
                while !srv_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _addr)) => {
                            // Handle each connection on its own short-lived thread so
                            // idle browser speculative preconnect sockets never stall
                            // live `/status.json` polling.
                            let html = Arc::clone(&html);
                            let csrf = Arc::clone(&srv_csrf);
                            let ver = Arc::clone(&srv_version);
                            let state = Arc::clone(&srv_shared);
                            let _ = std::thread::Builder::new()
                                .name("tofu-splash-conn".into())
                                .spawn(move || {
                                    handle_splash_connection(stream, &html, &csrf, &ver, &state);
                                });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })?;

        Ok(Self {
            port,
            lang,
            version,
            #[cfg(test)]
            csrf_token,
            shared,
            shutdown,
            handle: Some(handle),
        })
    }

    pub fn url(&self, app_window_hint: bool) -> String {
        let mode = if app_window_hint { "app" } else { "tab" };
        format!("http://127.0.0.1:{}/?mode={mode}", self.port)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn lang(&self) -> DesktopLang {
        self.lang
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    #[cfg(test)]
    pub(crate) fn csrf_token(&self) -> &str {
        &self.csrf_token
    }

    pub fn reset_for_retry(&self) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        *guard = SplashState::default();
    }

    pub fn set_step(&self, step: SplashStep) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.phase = SplashPhase::Starting;
        guard.step = step;
        guard.detail = None;
    }

    pub fn set_detail(&self, detail: impl Into<String>) {
        let text = detail.into();
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.detail = (!text.trim().is_empty()).then_some(text);
    }

    pub fn set_port_switched(&self, requested: u16, selected: u16) {
        let notice = if self.lang.is_zh() {
            format!("端口 {requested} 已被占用，已自动切换至 {selected}")
        } else {
            format!("Port {requested} is in use — automatically switched to {selected}")
        };
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.port_notice = Some(notice);
    }

    pub fn mark_ready(&self, target_url: &str) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.step = SplashStep::Opening;
        guard.target_url = Some(target_url.to_owned());
        guard.phase = SplashPhase::ReadyTab;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_error(
        &self,
        raw_summary: &str,
        can_auto_port: bool,
        logs_dir: Option<&Path>,
        diagnostics: String,
    ) {
        let diag = diagnose_startup_error(raw_summary, self.lang);
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.phase = SplashPhase::Error;
        guard.error_title = Some(diag.title);
        guard.error_explanation = Some(diag.explanation);
        guard.error_hint = Some(diag.hint);
        guard.error_raw = Some(raw_summary.to_owned());
        guard.can_auto_port = can_auto_port;
        guard.logs_dir = logs_dir.map(|p| p.display().to_string());
        guard.diagnostics = Some(diagnostics);
        guard.pending_action = None;
    }

    /// Wait for the user to choose Retry / Auto-Switch Port / Quit from the
    /// recovery UI, waking promptly when `stop_flag` turns true.
    pub fn wait_for_recovery_action(&self, stop_flag: &AtomicBool) -> SplashAction {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                return SplashAction::Quit;
            }
            if let Some(action) = guard.pending_action.take() {
                return action;
            }
            let (next, _) = cvar
                .wait_timeout(guard, Duration::from_millis(250))
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Keep serving briefly after `mark_ready` so the splash page finishes
    /// reading `/status.json` and redirecting/closing, then shut down cleanly
    /// on a background thread without blocking launcher startup.
    pub fn retire_after_handoff(mut self) {
        let shared = Arc::clone(&self.shared);
        let shutdown = Arc::clone(&self.shutdown);
        let handle = self.handle.take();
        let _ = std::thread::Builder::new()
            .name("tofu-splash-retire".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(12);
                while Instant::now() < deadline && !shutdown.load(Ordering::SeqCst) {
                    let observed = shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .handoff_observed;
                    if observed {
                        // Give the client a beat to finish the in-place navigation.
                        std::thread::sleep(Duration::from_millis(900));
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
                shutdown.store(true, Ordering::SeqCst);
                if let Some(h) = handle {
                    let _ = h.join();
                }
            });
    }

    pub fn shutdown_now(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DesktopSplashServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn handle_splash_connection(
    mut stream: TcpStream,
    html: &str,
    csrf_token: &str,
    version: &str,
    shared: &Arc<(Mutex<SplashState>, Condvar)>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut reader = BufReader::new(&stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/");

    let mut content_length: usize = 0;
    let mut header_token = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0).min(8192);
                    } else if k.eq_ignore_ascii_case("x-tofu-splash-token") {
                        header_token = v.trim().to_owned();
                    }
                }
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        write_http_response(
            &mut stream,
            "400 Bad Request",
            "application/json; charset=utf-8",
            br#"{"ok":false}"#,
        );
        return;
    }
    drop(reader);

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            );
        }
        ("GET", "/favicon.svg") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "image/svg+xml; charset=utf-8",
                EMBEDDED_FAVICON_SVG.as_bytes(),
            );
        }
        ("GET", "/status.json") => {
            let payload = {
                let mut state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(state.phase, SplashPhase::ReadyTab) {
                    state.handoff_observed = true;
                }
                json!({
                    "phase": state.phase.as_str(),
                    "step": state.step as u8,
                    "detail": state.detail,
                    "version": version,
                    "portNotice": state.port_notice,
                    "targetUrl": state.target_url,
                    "errorTitle": state.error_title,
                    "errorExplanation": state.error_explanation,
                    "errorHint": state.error_hint,
                    "errorRaw": state.error_raw,
                    "canAutoPort": state.can_auto_port,
                    "logsDir": state.logs_dir,
                    "diagnostics": state.diagnostics,
                })
                .to_string()
            };
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                payload.as_bytes(),
            );
        }
        ("POST", "/api/action") => {
            if header_token != csrf_token {
                write_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"error":"invalid token"}"#,
                );
                return;
            }
            let action = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("action").and_then(|a| a.as_str()).map(str::to_owned));
            let parsed = match action.as_deref() {
                Some("retry") => Some(SplashAction::RetrySame),
                Some("auto-port") => Some(SplashAction::RetryAutoPort),
                Some("quit") => Some(SplashAction::Quit),
                _ => None,
            };
            if let Some(cmd) = parsed {
                let mut state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                state.pending_action = Some(cmd);
                shared.1.notify_all();
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    br#"{"ok":true}"#,
                );
            } else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"error":"unknown action"}"#,
                );
            }
        }
        _ => {
            write_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"Not Found",
            );
        }
    }
}

pub(crate) fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

#[path = "desktop_shell_html.rs"]
mod html;
pub use html::render_splash_html;

pub fn format_socket_addr_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

#[cfg(test)]
#[path = "desktop_shell_tests.rs"]
mod tests;
