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

const EMBEDDED_FAVICON_SVG: &str = include_str!("../../../static/icons/tofu-favicon.svg");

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
    Workspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenedSurface {
    AppWindow,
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

fn spawn_chromium_app_window(browser: &Path, url: &str, kind: SurfaceKind) -> io::Result<()> {
    let size = match kind {
        SurfaceKind::Splash => "480,580",
        SurfaceKind::Workspace => "1360,880",
    };
    let mut cmd = Command::new(browser);
    cmd.arg(format!("--app={url}"))
        .arg(format!("--window-size={size}"))
        .arg("--new-window")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    tofu_manager::win32::configure_background_command(&mut cmd);
    cmd.spawn().map(|_| ())
}

fn open_default_browser_url(url: &str) -> io::Result<()> {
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

/// Open `url` in the unified Tofu desktop surface: a standalone borderless-bar
/// Chromium app window when available and enabled, else the OS default browser.
pub fn open_desktop_surface(
    url: &str,
    kind: SurfaceKind,
    mode: WindowMode,
) -> io::Result<OpenedSurface> {
    if mode == WindowMode::App {
        if let Some(browser) = discover_chromium_app_browser() {
            if spawn_chromium_app_window(&browser, url, kind).is_ok() {
                return Ok(OpenedSurface::AppWindow);
            }
        }
    }
    open_default_browser_url(url)?;
    Ok(OpenedSurface::BrowserTab)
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
    LaunchedApp,
    Error,
}

impl SplashPhase {
    fn as_str(self) -> &'static str {
        match self {
            SplashPhase::Starting => "starting",
            SplashPhase::ReadyTab => "ready",
            SplashPhase::LaunchedApp => "launched",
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

fn generate_csrf_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes.copy_from_slice(&(now ^ ((std::process::id() as u128) << 64)).to_le_bytes());
    }
    hex::encode(bytes)
}

impl DesktopSplashServer {
    pub fn start(lang: DesktopLang, version: String) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let csrf_token = generate_csrf_token();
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

    pub fn mark_ready(&self, target_url: &str, opened_as_app_window: bool) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.step = SplashStep::Opening;
        guard.target_url = Some(target_url.to_owned());
        guard.phase = if opened_as_app_window {
            SplashPhase::LaunchedApp
        } else {
            SplashPhase::ReadyTab
        };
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
                        // Give the client a beat to finish window.close() or navigation.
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
                if matches!(
                    state.phase,
                    SplashPhase::ReadyTab | SplashPhase::LaunchedApp
                ) {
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

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn render_splash_html(lang: DesktopLang, version: &str, csrf_token: &str) -> String {
    let zh = lang.is_zh();
    let title = if zh {
        "正在启动 Tofu"
    } else {
        "Starting Tofu"
    };
    let subtitle = if zh {
        "正在准备你的本地 AI 工作台…"
    } else {
        "Preparing your local AI workspace…"
    };
    let step_0 = if zh {
        "准备本地运行环境"
    } else {
        "Preparing local runtime"
    };
    let step_1 = if zh {
        "初始化本地存储引擎"
    } else {
        "Initializing storage engine"
    };
    let step_2 = if zh {
        "启动 Tofu 本地服务"
    } else {
        "Starting Tofu local server"
    };
    let step_3 = if zh {
        "打开工作台"
    } else {
        "Opening workspace"
    };
    let ready_msg = if zh {
        "工作台已就绪，正在进入…"
    } else {
        "Workspace ready — opening now…"
    };
    let launched_msg = if zh {
        "Tofu 工作台窗口已打开"
    } else {
        "Tofu workspace window opened"
    };
    let open_now_btn = if zh { "立即打开 Tofu" } else { "Open Tofu" };
    let retry_btn = if zh { "重试启动" } else { "Retry Startup" };
    let auto_port_btn = if zh {
        "自动切换空闲端口启动"
    } else {
        "Auto-Switch Free Port & Start"
    };
    let copy_diag_btn = if zh {
        "复制诊断信息"
    } else {
        "Copy Diagnostics"
    };
    let copied_label = if zh {
        "已复制到剪贴板"
    } else {
        "Copied to clipboard"
    };
    let tech_details_label = if zh {
        "技术详情与日志路径"
    } else {
        "Technical Details & Logs"
    };
    let close_btn = if zh { "关闭" } else { "Close" };
    let footer_hint = if zh {
        "Tofu 在本地安全运行 · 系统托盘可随时打开或退出"
    } else {
        "Running privately on your device · Use the system tray anytime"
    };

    let version_badge = if version.trim().is_empty() {
        String::new()
    } else {
        format!(
            "<span class=\"ver\">v{}</span>",
            html_escape(version.trim())
        )
    };
    let safe_token = html_escape(csrf_token);
    let safe_lang = lang.html_lang();

    format!(
        r##"<!doctype html>
<html lang="{safe_lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<link rel="icon" type="image/svg+xml" href="/favicon.svg">
<style>
:root {{
  --bg-top: #f6f1e6;
  --bg-bottom: #ece2cf;
  --glow: rgba(255, 249, 234, 0.94);
  --card: #fffdf8;
  --card-border: rgba(196, 179, 152, 0.56);
  --card-shadow: 0 28px 72px rgba(45, 31, 20, 0.14), 0 4px 16px rgba(45, 31, 20, 0.06);
  --ink: #1d1822;
  --muted: #6c6273;
  --faint: #988e9f;
  --accent: #d9573b;
  --accent-hi: #e56a4e;
  --accent-soft: rgba(217, 87, 59, 0.12);
  --ok: #26895e;
  --ok-soft: rgba(38, 137, 94, 0.12);
  --warn-bg: #fdf3df;
  --warn-border: rgba(206, 142, 46, 0.35);
  --warn-ink: #8a5110;
  --err-bg: #fff2ef;
  --err-border: rgba(217, 87, 59, 0.32);
  --track: #efe7d8;
  --code-bg: #f4ede0;
  --btn-sec-bg: #f5eee1;
  --btn-sec-hover: #ece2d0;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    --bg-top: #18161d;
    --bg-bottom: #111015;
    --glow: rgba(217, 87, 59, 0.12);
    --card: #211e27;
    --card-border: rgba(255, 241, 220, 0.10);
    --card-shadow: 0 28px 80px rgba(0, 0, 0, 0.52), 0 4px 16px rgba(0, 0, 0, 0.28);
    --ink: #f4eee4;
    --muted: #ada3b6;
    --faint: #7c7386;
    --accent: #e56a4e;
    --accent-hi: #f07b60;
    --accent-soft: rgba(229, 106, 78, 0.18);
    --ok: #46c28c;
    --ok-soft: rgba(70, 194, 140, 0.16);
    --warn-bg: rgba(240, 179, 86, 0.13);
    --warn-border: rgba(240, 179, 86, 0.32);
    --warn-ink: #f4c474;
    --err-bg: rgba(229, 106, 78, 0.12);
    --err-border: rgba(229, 106, 78, 0.34);
    --track: #2e2a36;
    --code-bg: #17151c;
    --btn-sec-bg: #2c2834;
    --btn-sec-hover: #363140;
  }}
}}
* {{ box-sizing: border-box; }}
html, body {{ margin: 0; padding: 0; min-height: 100%; }}
body {{
  min-height: 100vh;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 20px;
  background:
    radial-gradient(860px 540px at 8% -10%, var(--glow), transparent 60%),
    linear-gradient(162deg, var(--bg-top), var(--bg-bottom));
  color: var(--ink);
  font: 14px/1.55 "Plus Jakarta Sans", "PingFang SC", "Microsoft YaHei UI", "Segoe UI", system-ui, -apple-system, sans-serif;
  -webkit-font-smoothing: antialiased;
}}
.shell {{
  width: 100%;
  max-width: 428px;
  background: var(--card);
  border: 1px solid var(--card-border);
  border-radius: 24px;
  padding: 28px 28px 22px;
  box-shadow: var(--card-shadow);
  transition: transform 0.25s ease, opacity 0.25s ease;
}}
.hero {{
  display: flex;
  align-items: center;
  gap: 16px;
  margin-bottom: 20px;
}}
.logo-wrap {{
  position: relative;
  width: 64px;
  height: 64px;
  flex-shrink: 0;
  display: grid;
  place-items: center;
  border-radius: 18px;
  background: linear-gradient(155deg, rgba(254, 247, 232, 0.9), rgba(242, 227, 198, 0.55));
  border: 1px solid var(--card-border);
}}
@media (prefers-color-scheme: dark) {{
  .logo-wrap {{
    background: linear-gradient(155deg, rgba(255, 244, 224, 0.10), rgba(217, 87, 59, 0.12));
  }}
}}
.logo-wrap svg {{
  width: 48px;
  height: 48px;
  animation: floatCube 2.6s ease-in-out infinite;
  filter: drop-shadow(0 6px 10px rgba(28, 24, 32, 0.14));
}}
body.is-error .logo-wrap svg,
body.is-ready .logo-wrap svg {{ animation: none; }}
@keyframes floatCube {{
  0%, 100% {{ transform: translateY(0px); }}
  50% {{ transform: translateY(-4px); }}
}}
@media (prefers-reduced-motion: reduce) {{
  .logo-wrap svg, .bar-fill::after {{ animation: none !important; }}
}}
.brand-row {{
  display: flex;
  align-items: center;
  gap: 8px;
}}
.brand-row h1 {{
  margin: 0;
  font-size: 24px;
  font-weight: 800;
  letter-spacing: -0.03em;
  line-height: 1.15;
}}
.ver {{
  display: inline-flex;
  align-items: center;
  padding: 2px 8px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 700;
  color: var(--muted);
  background: var(--track);
}}
.subtitle {{
  margin: 4px 0 0;
  font-size: 13px;
  color: var(--muted);
}}
.bar {{
  position: relative;
  height: 6px;
  border-radius: 999px;
  background: var(--track);
  overflow: hidden;
  margin-bottom: 18px;
}}
.bar-fill {{
  position: relative;
  height: 100%;
  width: 18%;
  border-radius: 999px;
  background: linear-gradient(90deg, var(--accent), var(--accent-hi));
  transition: width 0.42s cubic-bezier(0.22, 1, 0.36, 1), background 0.25s ease;
  overflow: hidden;
}}
.bar-fill::after {{
  content: "";
  position: absolute;
  inset: 0;
  background: linear-gradient(90deg, transparent, rgba(255,255,255,0.42), transparent);
  transform: translateX(-100%);
  animation: sheen 1.6s ease-in-out infinite;
}}
body.is-ready .bar-fill {{
  width: 100% !important;
  background: var(--ok);
}}
body.is-error .bar-fill {{
  background: var(--accent);
}}
@keyframes sheen {{
  100% {{ transform: translateX(100%); }}
}}
.pill {{
  display: none;
  align-items: center;
  gap: 8px;
  padding: 9px 12px;
  margin-bottom: 16px;
  border-radius: 12px;
  font-size: 12.5px;
  font-weight: 600;
  background: var(--warn-bg);
  border: 1px solid var(--warn-border);
  color: var(--warn-ink);
}}
.pill.visible {{ display: flex; }}
.steps {{
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 10px;
}}
.step {{
  display: flex;
  align-items: center;
  gap: 11px;
  font-size: 13.5px;
  color: var(--faint);
  transition: color 0.2s ease;
}}
.step .dot {{
  width: 20px;
  height: 20px;
  border-radius: 999px;
  border: 1.5px solid var(--card-border);
  display: grid;
  place-items: center;
  flex-shrink: 0;
  font-size: 11px;
  font-weight: 800;
  transition: all 0.22s ease;
}}
.step.active {{
  color: var(--ink);
  font-weight: 600;
}}
.step.active .dot {{
  border-color: var(--accent);
  background: var(--accent-soft);
  color: var(--accent);
  box-shadow: 0 0 0 4px var(--accent-soft);
}}
.step.done {{
  color: var(--muted);
}}
.step.done .dot {{
  border-color: var(--ok);
  background: var(--ok-soft);
  color: var(--ok);
}}
.detail-line {{
  margin: 12px 0 0;
  min-height: 18px;
  font-size: 12px;
  color: var(--muted);
  word-break: break-word;
}}
body.is-ready .detail-line, body.is-error .detail-line {{ display: none; }}
.ready-panel, .error-panel {{
  display: none;
}}
body.is-ready .steps {{ display: none; }}
body.is-ready .ready-panel {{ display: block; }}
body.is-error .steps, body.is-error .bar {{ display: none; }}
body.is-error .error-panel {{ display: block; }}
.ready-box {{
  padding: 16px;
  border-radius: 16px;
  background: var(--ok-soft);
  border: 1px solid rgba(38, 137, 94, 0.24);
  display: flex;
  flex-direction: column;
  gap: 12px;
}}
.ready-box p {{
  margin: 0;
  font-weight: 650;
  color: var(--ok);
}}
.error-card {{
  padding: 16px;
  border-radius: 16px;
  background: var(--err-bg);
  border: 1px solid var(--err-border);
  margin-bottom: 14px;
}}
.error-card h2 {{
  margin: 0 0 6px;
  font-size: 16px;
  font-weight: 750;
  color: var(--accent);
}}
.error-card p {{
  margin: 0;
  font-size: 13px;
  color: var(--ink);
}}
.error-card .hint {{
  margin-top: 8px;
  font-size: 12px;
  color: var(--muted);
}}
.actions {{
  display: flex;
  flex-direction: column;
  gap: 8px;
}}
.actions-row {{
  display: flex;
  gap: 8px;
}}
button, a.btn {{
  appearance: none;
  border: 0;
  border-radius: 12px;
  height: 42px;
  padding: 0 14px;
  font: inherit;
  font-weight: 700;
  font-size: 13.5px;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  text-decoration: none;
  transition: filter 0.15s ease, background 0.15s ease, transform 0.1s ease;
}}
button:active, a.btn:active {{ transform: scale(0.99); }}
.btn-primary {{
  width: 100%;
  background: linear-gradient(180deg, var(--accent-hi), var(--accent));
  color: #fff;
  box-shadow: 0 8px 18px rgba(217, 87, 59, 0.26);
}}
.btn-primary:hover {{ filter: brightness(1.04); }}
.btn-secondary {{
  flex: 1;
  background: var(--btn-sec-bg);
  color: var(--ink);
}}
.btn-secondary:hover {{ background: var(--btn-sec-hover); }}
details {{
  margin-top: 12px;
  border-radius: 12px;
  background: var(--code-bg);
  border: 1px solid var(--card-border);
  padding: 9px 12px;
}}
summary {{
  cursor: pointer;
  font-size: 12px;
  font-weight: 650;
  color: var(--muted);
  user-select: none;
}}
pre {{
  margin: 8px 0 0;
  font: 11.5px/1.45 ui-monospace, "Cascadia Mono", Menlo, Consolas, monospace;
  color: var(--ink);
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 150px;
  overflow: auto;
}}
.footer {{
  margin-top: 20px;
  padding-top: 14px;
  border-top: 1px solid var(--card-border);
  font-size: 11.5px;
  color: var(--faint);
  text-align: center;
}}
</style>
</head>
<body>
<main class="shell">
  <div class="hero">
    <div class="logo-wrap" aria-hidden="true">{EMBEDDED_FAVICON_SVG}</div>
    <div>
      <div class="brand-row">
        <h1>Tofu</h1>
        {version_badge}
      </div>
      <p class="subtitle" id="subtitle">{subtitle}</p>
    </div>
  </div>

  <div class="bar"><div class="bar-fill" id="bar-fill"></div></div>
  <div class="pill" id="port-pill" role="status"></div>

  <ol class="steps" id="steps">
    <li class="step active" data-step="0"><span class="dot">•</span><span>{step_0}</span></li>
    <li class="step" data-step="1"><span class="dot"></span><span>{step_1}</span></li>
    <li class="step" data-step="2"><span class="dot"></span><span>{step_2}</span></li>
    <li class="step" data-step="3"><span class="dot"></span><span>{step_3}</span></li>
  </ol>
  <p class="detail-line" id="detail-line"></p>

  <section class="ready-panel" id="ready-panel">
    <div class="ready-box">
      <p id="ready-msg">{ready_msg}</p>
      <a class="btn btn-primary" id="open-link" href="#">{open_now_btn}</a>
    </div>
  </section>

  <section class="error-panel" id="error-panel">
    <div class="error-card">
      <h2 id="err-title"></h2>
      <p id="err-explanation"></p>
      <p class="hint" id="err-hint"></p>
    </div>
    <div class="actions">
      <button class="btn-primary" id="btn-auto-port" style="display:none" type="button">{auto_port_btn}</button>
      <button class="btn-primary" id="btn-retry" type="button">{retry_btn}</button>
      <div class="actions-row">
        <button class="btn-secondary" id="btn-copy" type="button">{copy_diag_btn}</button>
        <button class="btn-secondary" id="btn-quit" type="button">{close_btn}</button>
      </div>
    </div>
    <details>
      <summary>{tech_details_label}</summary>
      <pre id="err-diag"></pre>
    </details>
  </section>

  <div class="footer">{footer_hint}</div>
</main>
<script>
(function () {{
  const TOKEN = "{safe_token}";
  const READY_MSG = {ready_msg_js};
  const LAUNCHED_MSG = {launched_msg_js};
  const COPY_LABEL = {copy_diag_js};
  const COPIED_LABEL = {copied_js};
  const SUBTITLE_DEFAULT = {subtitle_js};
  const params = new URLSearchParams(window.location.search);
  const mode = params.get("mode") || "tab";
  const pct = [22, 48, 76, 94];
  let lastDiag = "";
  let navigated = false;

  const barFill = document.getElementById("bar-fill");
  const portPill = document.getElementById("port-pill");
  const subtitleEl = document.getElementById("subtitle");
  const detailLine = document.getElementById("detail-line");
  const steps = Array.from(document.querySelectorAll(".step"));
  const readyMsg = document.getElementById("ready-msg");
  const openLink = document.getElementById("open-link");
  const errTitle = document.getElementById("err-title");
  const errExp = document.getElementById("err-explanation");
  const errHint = document.getElementById("err-hint");
  const errDiag = document.getElementById("err-diag");
  const btnAutoPort = document.getElementById("btn-auto-port");
  const btnRetry = document.getElementById("btn-retry");
  const btnCopy = document.getElementById("btn-copy");
  const btnQuit = document.getElementById("btn-quit");

  async function sendAction(action) {{
    btnRetry.disabled = true;
    btnAutoPort.disabled = true;
    try {{
      await fetch("/api/action", {{
        method: "POST",
        headers: {{
          "Content-Type": "application/json",
          "X-Tofu-Splash-Token": TOKEN
        }},
        body: JSON.stringify({{ action }})
      }});
      if (action === "quit") {{
        window.close();
      }}
    }} catch (_) {{}}
    setTimeout(() => {{
      btnRetry.disabled = false;
      btnAutoPort.disabled = false;
    }}, 800);
  }}

  btnRetry.addEventListener("click", () => sendAction("retry"));
  btnAutoPort.addEventListener("click", () => sendAction("auto-port"));
  btnQuit.addEventListener("click", () => sendAction("quit"));
  btnCopy.addEventListener("click", async () => {{
    if (!lastDiag) return;
    try {{
      await navigator.clipboard.writeText(lastDiag);
    }} catch (_) {{
      const ta = document.createElement("textarea");
      ta.value = lastDiag;
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      ta.remove();
    }}
    btnCopy.textContent = COPIED_LABEL;
    setTimeout(() => {{ btnCopy.textContent = COPY_LABEL; }}, 1800);
  }});

  function render(state) {{
    if (state.portNotice) {{
      portPill.textContent = state.portNotice;
      portPill.classList.add("visible");
    }} else {{
      portPill.classList.remove("visible");
    }}

    if (state.phase === "starting") {{
      document.body.classList.remove("is-ready", "is-error");
      subtitleEl.textContent = SUBTITLE_DEFAULT;
      detailLine.textContent = state.detail || "";
      const cur = Math.max(0, Math.min(3, Number(state.step || 0)));
      barFill.style.width = pct[cur] + "%";
      steps.forEach((el, idx) => {{
        el.classList.toggle("done", idx < cur);
        el.classList.toggle("active", idx === cur);
        const dot = el.querySelector(".dot");
        dot.textContent = idx < cur ? "✓" : (idx === cur ? "•" : "");
      }});
      return;
    }}

    if (state.phase === "ready" || state.phase === "launched") {{
      document.body.classList.remove("is-error");
      document.body.classList.add("is-ready");
      if (state.targetUrl) {{
        openLink.href = state.targetUrl;
      }}
      if (state.phase === "launched" && mode === "app") {{
        readyMsg.textContent = LAUNCHED_MSG;
        subtitleEl.textContent = LAUNCHED_MSG;
        if (!navigated) {{
          navigated = true;
          setTimeout(() => {{ window.close(); }}, 450);
        }}
      }} else {{
        readyMsg.textContent = READY_MSG;
        subtitleEl.textContent = READY_MSG;
        if (!navigated && state.targetUrl) {{
          navigated = true;
          setTimeout(() => {{ window.location.replace(state.targetUrl); }}, 180);
        }}
      }}
      return;
    }}

    if (state.phase === "error") {{
      document.body.classList.remove("is-ready");
      document.body.classList.add("is-error");
      errTitle.textContent = state.errorTitle || "";
      errExp.textContent = state.errorExplanation || "";
      errHint.textContent = state.errorHint || "";
      lastDiag = state.diagnostics || state.errorRaw || "";
      errDiag.textContent = lastDiag;
      if (state.canAutoPort) {{
        btnAutoPort.style.display = "inline-flex";
        btnRetry.className = "btn-secondary";
      }} else {{
        btnAutoPort.style.display = "none";
        btnRetry.className = "btn-primary";
      }}
    }}
  }}

  async function poll() {{
    try {{
      const res = await fetch("/status.json", {{ cache: "no-store" }});
      if (res.ok) {{
        const data = await res.json();
        render(data);
        if (data.phase === "ready" || data.phase === "launched") {{
          return;
        }}
      }}
    }} catch (_) {{}}
    setTimeout(poll, 220);
  }}
  poll();
}})();
</script>
</body>
</html>"##,
        ready_msg_js = serde_json::to_string(ready_msg).unwrap_or_else(|_| "\"\"".into()),
        launched_msg_js = serde_json::to_string(launched_msg).unwrap_or_else(|_| "\"\"".into()),
        copy_diag_js = serde_json::to_string(copy_diag_btn).unwrap_or_else(|_| "\"\"".into()),
        copied_js = serde_json::to_string(copied_label).unwrap_or_else(|_| "\"\"".into()),
        subtitle_js = serde_json::to_string(subtitle).unwrap_or_else(|_| "\"\"".into()),
    )
}

pub fn format_socket_addr_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilingual_splash_html_embeds_brand_icon_and_escapes_version() {
        let zh = render_splash_html(DesktopLang::Zh, "0.19.4<script>", "tok123");
        assert!(zh.contains("lang=\"zh-CN\""));
        assert!(zh.contains("正在启动 Tofu"));
        assert!(zh.contains("自动切换空闲端口启动"));
        assert!(zh.contains("<svg "));
        assert!(zh.contains("v0.19.4&lt;script&gt;"));
        assert!(!zh.contains("0.19.4<script>"));

        let en = render_splash_html(DesktopLang::En, "0.19.4", "tok456");
        assert!(en.contains("lang=\"en\""));
        assert!(en.contains("Starting Tofu"));
        assert!(en.contains("Auto-Switch Free Port & Start"));
    }

    #[test]
    fn startup_diagnosis_classifies_port_conflict_and_permission_errors() {
        assert!(is_port_conflict_message(
            "port 15000 owned by pid(s) [4242]"
        ));
        assert!(is_port_conflict_message("Address already in use"));
        assert!(!is_port_conflict_message("storage initialization failed"));

        let zh = diagnose_startup_error("port 15000 owned by pid(s) [99]", DesktopLang::Zh);
        assert!(zh.is_port_conflict);
        assert!(zh.title.contains("端口"));

        let en = diagnose_startup_error("permission denied creating alias", DesktopLang::En);
        assert!(!en.is_port_conflict);
        assert!(en.title.contains("permission"));
    }

    #[test]
    fn splash_server_serves_status_enforces_csrf_and_delivers_recovery_action() {
        let server =
            DesktopSplashServer::start(DesktopLang::En, "0.19.4".into()).expect("start splash");
        server.set_step(SplashStep::Server);
        server.set_port_switched(15000, 15001);

        let status = crate::http_client::get_json("127.0.0.1", server.port(), "/status.json", 2.0)
            .expect("GET /status.json");
        assert_eq!(status.status, 200);
        assert_eq!(status.json["phase"], "starting");
        assert_eq!(status.json["step"], 2);
        assert_eq!(status.json["version"], "0.19.4");
        assert!(status.json["portNotice"]
            .as_str()
            .unwrap_or("")
            .contains("15001"));

        // POST without CSRF token must be rejected with 403.
        let unauth = crate::http_client::post_json(
            "127.0.0.1",
            server.port(),
            "/api/action",
            &json!({"action": "retry"}),
            2.0,
        )
        .expect("POST unauth");
        assert_eq!(unauth.status, 403);

        // Authorized POST wakes recovery waiter with the exact action.
        let token = server.csrf_token().to_owned();
        let port = server.port();
        let sender = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
            let body = r#"{"action":"auto-port"}"#;
            let req = format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nX-Tofu-Splash-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).expect("write");
            let mut resp = String::new();
            let _ = stream.read_to_string(&mut resp);
            assert!(resp.starts_with("HTTP/1.1 200"), "unexpected reply: {resp}");
        });
        let stop = AtomicBool::new(false);
        let action = server.wait_for_recovery_action(&stop);
        assert_eq!(action, SplashAction::RetryAutoPort);
        sender.join().expect("sender joined");
        server.shutdown_now();
    }
}
