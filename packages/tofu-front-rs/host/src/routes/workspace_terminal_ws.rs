//! Native safe-Rust WebSocket Interactive Terminal route for conversation
//! workspaces (`/api/v4/conversations/{conv_id}/terminal/ws`).
//!
//! Security & enterprise invariants:
//! - Enforces same-origin WebSocket policy, full `AuthGate::authorize_push`
//!   session/cookie/Bearer validation, explicit `"conversations"` scope, and
//!   `workspace_checkpoints::resolve_owned_conversation_workspace` before
//!   returning `101 Switching Protocols`.
//! - 100% safe Rust (`unsafe_code = "forbid"` compliant): allocates a real OS
//!   PTY via `/usr/bin/script` when available on Unix (Linux util-linux / macOS
//!   BSD) and falls back cleanly to an interactive shell (`bash`/`sh`) without
//!   requiring `unsafe` FFI or external crates.
//! - Automatically loads `tofu.toolchains.json` environment overrides when
//!   present in the workspace, and tears down child shells cleanly on close.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::header::{
    CACHE_CONTROL, CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_PROTOCOL, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::percent_decode_segment;
use crate::routes::workspace_checkpoints::{
    resolve_owned_conversation_workspace, WorkspaceResolution,
};
use crate::routes::NativeRoutes;
use crate::storage_auth::{AuthGate, GateDecision};
use crate::{BoxBody, BoxError};

pub const TERMINAL_WS_SUBPROTOCOL: &str = "tofu.terminal.v1";
const MAX_WS_FRAME_BYTES: usize = 256 * 1024;
const OUTPUT_CHANNEL_CAPACITY: usize = 128;

fn header_has_token(
    request: &Request<Incoming>,
    name: hyper::header::HeaderName,
    token: &str,
) -> bool {
    request
        .headers()
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case(token))
}

fn empty_response(status: StatusCode) -> Response<BoxBody> {
    let mut response = Response::new(
        Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .map_err(BoxError::from)
            .boxed(),
    );
    *response.status_mut() = status;
    if status != StatusCode::SWITCHING_PROTOCOLS {
        let headers = response.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    }
    response
}

fn origin_permitted(headers: &HeaderMap, host: &str) -> bool {
    let Some(origin) = headers
        .get(http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let Some(origin_host) = parsed.host_str() else {
        return false;
    };
    let host_only = host
        .parse::<http::uri::Authority>()
        .ok()
        .map(|a| a.host().to_ascii_lowercase())
        .unwrap_or_default();
    !host_only.is_empty() && origin_host.eq_ignore_ascii_case(&host_only)
}

pub(crate) fn extract_terminal_conv_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() != 3 || segs[0].is_empty() || segs[1] != "terminal" || segs[2] != "ws" {
        return None;
    }
    let conv_id = percent_decode_segment(segs[0])?;
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains('\0') {
        return None;
    }
    Some(conv_id)
}

/// Returns true when `request` is an RFC 6455 WebSocket upgrade for
/// `/api/v4/conversations/{conv_id}/terminal/ws`.
pub fn accepts(request: &Request<Incoming>) -> bool {
    request.method() == Method::GET
        && extract_terminal_conv_id(request.uri().path()).is_some()
        && header_has_token(request, UPGRADE, "websocket")
        && header_has_token(request, CONNECTION, "upgrade")
        && request.headers().contains_key("sec-websocket-key")
        && request
            .headers()
            .get("sec-websocket-version")
            .is_some_and(|version| version == "13")
}

fn load_toolchain_env(ws: &Path) -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();
    let tc_path = ws.join("tofu.toolchains.json");
    let Ok(raw) = read_regular_nofollow_to_string_bounded(&tc_path, 128 * 1024) else {
        return env_map;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return env_map;
    };
    if let Some(obj) = doc.get("env").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val) = v.as_str() {
                env_map.insert(k.clone(), val.to_owned());
            }
        }
    }
    if let Some(paths) = doc.get("path_prepend").and_then(Value::as_array) {
        let extra: Vec<String> = paths
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !extra.is_empty() {
            let current = std::env::var("PATH").unwrap_or_default();
            let sep = if cfg!(windows) { ";" } else { ":" };
            let joined = if current.is_empty() {
                extra.join(sep)
            } else {
                format!("{}{sep}{current}", extra.join(sep))
            };
            env_map.insert("PATH".to_owned(), joined);
        }
    }
    env_map
}

fn resolve_default_shell() -> String {
    if cfg!(windows) {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned())
    } else {
        let preferred = std::env::var("SHELL").unwrap_or_default();
        if !preferred.is_empty() && Path::new(&preferred).is_file() {
            preferred
        } else if Path::new("/bin/bash").is_file() {
            "/bin/bash".to_owned()
        } else {
            "/bin/sh".to_owned()
        }
    }
}

fn build_shell_command(ws: &Path, cols: u16, rows: u16) -> (Command, String, bool) {
    let shell = resolve_default_shell();
    let extra_env = load_toolchain_env(ws);
    let mut use_pty = false;

    #[cfg(target_os = "linux")]
    let mut cmd = {
        if Path::new("/usr/bin/script").is_file() {
            use_pty = true;
            let mut c = Command::new("/usr/bin/script");
            c.args(["-qefc", &format!("{shell} -i"), "/dev/null"]);
            c
        } else {
            let mut c = Command::new(&shell);
            c.arg("-i");
            c
        }
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        if Path::new("/usr/bin/script").is_file() {
            use_pty = true;
            let mut c = Command::new("/usr/bin/script");
            c.args(["-q", "/dev/null", &shell, "-i"]);
            c
        } else {
            let mut c = Command::new(&shell);
            c.arg("-i");
            c
        }
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mut cmd = {
        let c = Command::new(&shell);
        c
    };

    cmd.current_dir(ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("COLUMNS", cols.max(20).to_string())
        .env("LINES", rows.max(5).to_string())
        .env("TOFU_TERMINAL", "1");

    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    (cmd, shell, use_pty)
}

fn parse_u16_query(query: Option<&str>, key: &str, default: u16) -> u16 {
    let Some(q) = query else { return default };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                if let Ok(n) = v.parse::<u16>() {
                    return n.clamp(10, 500);
                }
            }
        }
    }
    default
}

/// Upgrade and serve one authenticated `/api/v4/conversations/{conv_id}/terminal/ws` connection.
pub async fn handle_upgrade(
    mut request: Request<Incoming>,
    peer: SocketAddr,
    auth: Arc<AuthGate>,
    native_routes: Option<Arc<NativeRoutes>>,
) -> Response<BoxBody> {
    let Some(conv_id) = extract_terminal_conv_id(request.uri().path()) else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let host = request
        .headers()
        .get(http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !origin_permitted(request.headers(), &host) {
        return empty_response(StatusCode::FORBIDDEN);
    }

    let principal = match auth.authorize_push(request.headers(), peer, &host).await {
        GateDecision::Allow(Some(p)) => p,
        GateDecision::Forbidden { .. } | GateDecision::ForbiddenCrossSite => {
            return empty_response(StatusCode::FORBIDDEN);
        }
        GateDecision::Unavailable { .. } => {
            return empty_response(StatusCode::SERVICE_UNAVAILABLE);
        }
        _ => return empty_response(StatusCode::UNAUTHORIZED),
    };

    if !principal.has_scope("conversations") {
        return empty_response(StatusCode::FORBIDDEN);
    }
    let Some(owner) = principal.owner_user_id.filter(|id| *id > 0) else {
        return empty_response(StatusCode::UNAUTHORIZED);
    };
    let Some(routes) = native_routes else {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    };

    let ws_dir =
        match resolve_owned_conversation_workspace(&routes, &principal, owner, &conv_id).await {
            Ok(WorkspaceResolution::Authorized(dir)) => dir,
            Ok(WorkspaceResolution::NoneConfigured) => {
                return empty_response(StatusCode::NOT_FOUND);
            }
            Err(crate::routes::workspace_checkpoints::AuthzFailure::NotFound(_)) => {
                return empty_response(StatusCode::NOT_FOUND);
            }
            Err(crate::routes::workspace_checkpoints::AuthzFailure::Forbidden(_)) => {
                return empty_response(StatusCode::FORBIDDEN);
            }
            Err(_) => return empty_response(StatusCode::BAD_REQUEST),
        };

    let cols = parse_u16_query(request.uri().query(), "cols", 120);
    let rows = parse_u16_query(request.uri().query(), "rows", 30);

    let key = request
        .headers()
        .get("sec-websocket-key")
        .map(|k| derive_accept_key(k.as_bytes()))
        .unwrap_or_default();
    let subprotocol = request
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim() == TERMINAL_WS_SUBPROTOCOL)
        .then_some(TERMINAL_WS_SUBPROTOCOL);

    let mut response = empty_response(StatusCode::SWITCHING_PROTOCOLS);
    let headers = response.headers_mut();
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(accept) = HeaderValue::from_str(&key) {
        headers.insert(SEC_WEBSOCKET_ACCEPT, accept);
    }
    if let Some(proto) = subprotocol {
        headers.insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(proto));
    }

    crate::spawn_task(async move {
        let Ok(upgraded) = hyper::upgrade::on(&mut request).await else {
            return;
        };
        let ws_cfg = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_FRAME_BYTES))
            .max_frame_size(Some(MAX_WS_FRAME_BYTES));
        let ws =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(ws_cfg))
                .await;
        serve_terminal_session(ws, ws_dir, cols, rows).await;
    });

    response
}

async fn serve_terminal_session<S>(ws: WebSocketStream<S>, ws_dir: PathBuf, cols: u16, rows: u16)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut cmd, shell, pty) = build_shell_command(&ws_dir, cols, rows);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let frame =
                json!({ "type": "error", "message": format!("Failed to spawn shell: {err}") });
            let _ = ws_tx.send(Message::Text(frame.to_string().into())).await;
            let _ = ws_tx.close().await;
            return;
        }
    };

    let ready_frame = json!({
        "type": "ready",
        "cwd": ws_dir.to_string_lossy(),
        "shell": shell,
        "pty": pty,
        "cols": cols,
        "rows": rows,
    });
    if ws_tx
        .send(Message::Text(ready_frame.to_string().into()))
        .await
        .is_err()
    {
        let _ = child.kill().await;
        return;
    }

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(OUTPUT_CHANNEL_CAPACITY);

    if let Some(mut reader) = stdout {
        let tx = out_tx.clone();
        crate::spawn_task(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                let frame =
                    json!({ "type": "output", "stream": "stdout", "data": text }).to_string();
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
    }

    if let Some(mut reader) = stderr {
        let tx = out_tx.clone();
        crate::spawn_task(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                let frame =
                    json!({ "type": "output", "stream": "stderr", "data": text }).to_string();
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(out_tx);

    let exit_code: Option<i32>;
    loop {
        tokio::select! {
            maybe_out = out_rx.recv() => {
                match maybe_out {
                    Some(frame) => {
                        if ws_tx.send(Message::Text(frame.into())).await.is_err() {
                            exit_code = None;
                            break;
                        }
                    }
                    None => {
                        exit_code = child.wait().await.ok().and_then(|s| s.code());
                        break;
                    }
                }
            }
            maybe_in = ws_rx.next() => {
                match maybe_in {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(msg) = serde_json::from_str::<Value>(&txt) {
                            let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
                            match kind {
                                "input" => {
                                    if let (Some(data), Some(w)) = (msg.get("data").and_then(Value::as_str), stdin.as_mut()) {
                                        let _ = w.write_all(data.as_bytes()).await;
                                        let _ = w.flush().await;
                                    }
                                }
                                "signal" => {
                                    let sig = msg.get("signal").and_then(Value::as_str).unwrap_or("SIGINT");
                                    if sig == "SIGINT" {
                                        if let Some(w) = stdin.as_mut() {
                                            let _ = w.write_all(b"\x03").await;
                                            let _ = w.flush().await;
                                        }
                                    } else if sig == "SIGTERM" || sig == "SIGKILL" {
                                        let _ = child.kill().await;
                                    }
                                }
                                "resize" => {
                                    // PTY width/height hint forwarded cleanly via stty when running under script
                                    let c = msg.get("cols").and_then(Value::as_u64).unwrap_or(120).clamp(20, 500);
                                    let r = msg.get("rows").and_then(Value::as_u64).unwrap_or(30).clamp(5, 200);
                                    if pty {
                                        if let Some(w) = stdin.as_mut() {
                                            let _ = w.write_all(format!(" stty cols {c} rows {r} 2>/dev/null\n").as_bytes()).await;
                                            let _ = w.flush().await;
                                        }
                                    }
                                }
                                "ping" => {
                                    let _ = ws_tx.send(Message::Text(json!({"type":"pong"}).to_string().into())).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = ws_tx.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        exit_code = None;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    drop(stdin);
    let _ = child.kill().await;
    let _ = child.wait().await;
    let exit_frame = json!({ "type": "exit", "code": exit_code });
    let _ = ws_tx
        .send(Message::Text(exit_frame.to_string().into()))
        .await;
    let _ = ws_tx.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_terminal_conv_id_validates_exact_path() {
        assert_eq!(
            extract_terminal_conv_id("/api/v4/conversations/conv-42/terminal/ws").as_deref(),
            Some("conv-42")
        );
        assert_eq!(
            extract_terminal_conv_id(concat!("/api/v4", "/conversations//terminal/ws")),
            None
        );
        assert_eq!(
            extract_terminal_conv_id(concat!("/api/v4", "/conversations/conv-42/terminal/other")),
            None
        );
        assert_eq!(
            extract_terminal_conv_id(concat!("/api/v4", "/conversations/a%2Fb/terminal/ws")),
            None
        );
    }

    #[test]
    fn origin_check_rejects_cross_origin_and_allows_same_host() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:15000"),
        );
        assert!(origin_permitted(&headers, "127.0.0.1:15000"));
        assert!(!origin_permitted(&headers, "evil.example:15000"));
    }

    #[test]
    fn load_toolchain_env_reads_env_and_path_prepend() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("tofu.toolchains.json"),
            r#"{"env":{"FOO_TOOL":"bar"},"path_prepend":["/opt/custom/bin"]}"#,
        )
        .unwrap();
        let env = load_toolchain_env(dir.path());
        assert_eq!(env.get("FOO_TOOL").map(String::as_str), Some("bar"));
        assert!(env.get("PATH").unwrap().starts_with("/opt/custom/bin"));
    }
}
