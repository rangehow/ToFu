//! In-process loopback branded splash & recovery HTTP server.

use super::diagnose::diagnose_startup_error;
use super::render_splash_html;
use crate::EMBEDDED_FAVICON_SVG;
use serde_json::json;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tofu_desktop_shell::DesktopLang;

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
        // When `retire_after_handoff` or `shutdown_now` has already taken the
        // handle, the background retire thread (or `shutdown_now`) owns the
        // `shutdown` flag. Dropping the consumed value here must NOT flip
        // `shutdown` early, or the splash HTTP server shuts down immediately
        // at `mark_ready` before any client can poll `phase: "ready"`.
        if let Some(handle) = self.handle.take() {
            self.shutdown.store(true, Ordering::SeqCst);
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
