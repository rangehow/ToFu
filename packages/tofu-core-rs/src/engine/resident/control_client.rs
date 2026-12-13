//! Resident command-control TCP client and per-method reply budgets.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlClientError {
    pub code: String,
    pub detail: String,
}

impl fmt::Display for ControlClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ControlClientError {}

pub(super) fn reply_work_budget(method: &str) -> Duration {
    match method {
        "browser_poll" | "browser_cookie_presence" => tofu_browser::bridge::POLL_WAIT,
        "mcp_connect_configured"
        | "mcp_disconnect_configured"
        | "mcp_replace_tool_filter"
        | "mcp_remove_configured" => {
            static MCP_BUDGET: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
            *MCP_BUDGET.get_or_init(|| {
                let contract: Value = serde_json::from_str(include_str!(
                    "../../../../../contracts/command_control_v1.json"
                ))
                .expect("valid command control contract");
                Duration::from_millis(
                    contract["mcpConnectWorkMilliseconds"]
                        .as_u64()
                        .expect("MCP connect confirmation budget"),
                )
            })
        }
        "channel_github_account_probe" => {
            static GITHUB_BUDGET: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
            *GITHUB_BUDGET.get_or_init(|| {
                let schema: Value = serde_json::from_str(include_str!(
                    "../../../../../contracts/channels_v1.schema.json"
                ))
                .expect("valid channel contract");
                Duration::from_millis(
                    schema["x-github"]["accountProbeRequestTimeoutMs"]
                        .as_u64()
                        .expect("GitHub account probe timeout"),
                ) * 2
            })
        }
        _ => Duration::ZERO,
    }
}

/// Read deadline for a control reply. `u64::MAX` means the caller supplied no
/// deadline: a synchronous paper build then waits for actual owned completion,
/// while every other method keeps the acknowledgement + work budget. A caller
/// deadline is honored exactly, with no upper clamp.
pub(super) fn reply_read_timeout(method: &str, deadline_unix_ms: u64) -> Option<Duration> {
    if deadline_unix_ms == u64::MAX {
        return if method == "paper_build" {
            None
        } else {
            Some(Duration::from_millis(
                ACKNOWLEDGEMENT_MS + reply_work_budget(method).as_millis() as u64,
            ))
        };
    }
    Some(Duration::from_millis(
        deadline_unix_ms.saturating_sub(now_unix_ms()).max(1),
    ))
}

type PoolKey = (String, String, u16);

fn control_pool() -> &'static Mutex<HashMap<PoolKey, Vec<TcpStream>>> {
    static POOL: std::sync::OnceLock<Mutex<HashMap<PoolKey, Vec<TcpStream>>>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Non-blocking liveness probe before reusing a pooled keep-alive socket.
/// Returns `true` ONLY when the peer has neither closed the connection (EOF)
/// nor left unread stray bytes, preserving strict at-most-once RPC semantics.
fn pooled_stream_is_alive(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    let alive = matches!(
        stream.peek(&mut byte),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock
    );
    if stream.set_nonblocking(false).is_err() {
        return false;
    }
    alive
}

fn take_pooled_stream(endpoint: &ControlEndpoint) -> Option<TcpStream> {
    let key = (
        endpoint.service_id.clone(),
        endpoint.host.clone(),
        endpoint.port,
    );
    let mut pool = control_pool().lock().unwrap_or_else(|e| e.into_inner());
    // Evict stale generations sharing the same (host, port) after an engine restart.
    pool.retain(|(sid, host, port), _| {
        !(host == &endpoint.host && *port == endpoint.port && sid != &endpoint.service_id)
    });
    let bucket = pool.get_mut(&key)?;
    while let Some(stream) = bucket.pop() {
        if pooled_stream_is_alive(&stream) {
            return Some(stream);
        }
    }
    None
}

fn return_pooled_stream(endpoint: &ControlEndpoint, stream: TcpStream) {
    let key = (
        endpoint.service_id.clone(),
        endpoint.host.clone(),
        endpoint.port,
    );
    let mut pool = control_pool().lock().unwrap_or_else(|e| e.into_inner());
    pool.entry(key).or_default().push(stream);
}

/// Loopback `command_control_v1` client with keep-alive socket reuse and strict
/// at-most-once delivery (no automatic replay after dispatch).
pub struct CommandControlClient;

impl CommandControlClient {
    pub fn call(
        endpoint: &ControlEndpoint,
        method: &str,
        task_id: &str,
        owner_id: u64,
        params: Value,
        deadline_unix_ms: Option<u64>,
    ) -> Result<Value, ControlClientError> {
        Self::call_inner(
            endpoint,
            method,
            task_id,
            owner_id,
            params,
            deadline_unix_ms,
            None,
        )
    }

    pub fn call_paper_build(
        endpoint: &ControlEndpoint,
        owner_id: u64,
        params: Value,
        cancel: &CancelToken,
    ) -> Result<Value, ControlClientError> {
        Self::call_inner(
            endpoint,
            "paper_build",
            "",
            owner_id,
            params,
            None,
            Some(cancel),
        )
    }

    fn call_inner(
        endpoint: &ControlEndpoint,
        method: &str,
        task_id: &str,
        owner_id: u64,
        params: Value,
        deadline_unix_ms: Option<u64>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, ControlClientError> {
        if endpoint.format != FORMAT || endpoint.host != "127.0.0.1" || endpoint.port == 0 {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "invalid loopback command_control_v1 endpoint".into(),
            });
        }
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let request_id = format!(
            "req-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let budget_ms = ACKNOWLEDGEMENT_MS + reply_work_budget(method).as_millis() as u64;
        let deadline = deadline_unix_ms.unwrap_or_else(|| {
            // A paper build is synchronous work, not an acknowledgement: the
            // compiler contract says to wait for actual owned completion and
            // install no private deadline. `u64::MAX` encodes "no deadline";
            // an explicit caller deadline is still carried and honored.
            if method == "paper_build" {
                u64::MAX
            } else {
                now_unix_ms() + budget_ms
            }
        });
        let payload = json!({
            "format": FORMAT,
            "serviceId": endpoint.service_id,
            "token": endpoint.token,
            "requestId": request_id,
            "ownerId": owner_id,
            "method": method,
            "taskId": task_id,
            "params": params,
            "deadlineUnixMs": deadline,
        });
        let allow_pool = cancel.is_none() && method != "paper_build";
        let response = Self::send_json(endpoint, &payload, cancel, allow_pool)?;
        let obj = response.as_object().ok_or_else(|| ControlClientError {
            code: "control_unavailable".into(),
            detail: "response is not a JSON object".into(),
        })?;
        if obj.len() != RESPONSE_FIELDS.len()
            || !RESPONSE_FIELDS.iter().all(|k| obj.contains_key(*k))
            || obj.get("format").and_then(Value::as_str) != Some(FORMAT)
            || obj.get("requestId").and_then(Value::as_str) != Some(request_id.as_str())
        {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "malformed command_control_v1 response envelope".into(),
            });
        }
        if let Some(error) = obj.get("error").and_then(Value::as_str) {
            return Err(ControlClientError {
                code: error.to_owned(),
                detail: format!("control server returned error {error}"),
            });
        }
        Ok(obj.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn send_raw_json(
        endpoint: &ControlEndpoint,
        payload: &Value,
    ) -> Result<Value, ControlClientError> {
        Self::send_json(endpoint, payload, None, false)
    }

    fn send_json(
        endpoint: &ControlEndpoint,
        payload: &Value,
        cancel: Option<&CancelToken>,
        allow_pool: bool,
    ) -> Result<Value, ControlClientError> {
        let addr: SocketAddr = format!("{}:{}", endpoint.host, endpoint.port)
            .parse()
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("invalid endpoint address: {err}"),
            })?;
        if !addr.ip().is_loopback() {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "command_control_v1 client connects to loopback only".into(),
            });
        }
        let timeout = Duration::from_millis(ACKNOWLEDGEMENT_MS);
        let method = payload["method"].as_str().unwrap_or("");
        let deadline_unix_ms = payload["deadlineUnixMs"].as_u64().unwrap_or(0);
        let encoded = encode_frame(payload).map_err(|err| ControlClientError {
            code: "control_failed".into(),
            detail: format!("encode failed: {err}"),
        })?;
        if payload["method"] == "browser_poll"
            && encoded.len().saturating_sub(4) > MAX_CONTROL_FRAME_BYTES
        {
            return Err(ControlClientError {
                code: "browser_poll_too_large".into(),
                detail: "browser poll exceeds the private frame limit".into(),
            });
        }
        let mut stream = if allow_pool {
            if let Some(pooled) = take_pooled_stream(endpoint) {
                pooled
            } else {
                TcpStream::connect_timeout(&addr, timeout).map_err(|err| ControlClientError {
                    code: "control_unavailable".into(),
                    detail: format!("connect failed: {err}"),
                })?
            }
        } else {
            TcpStream::connect_timeout(&addr, timeout).map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("connect failed: {err}"),
            })?
        };
        stream
            .set_read_timeout(reply_read_timeout(method, deadline_unix_ms))
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("set read timeout failed: {err}"),
            })?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("set write timeout failed: {err}"),
            })?;
        // Best-effort TCP_NODELAY latency hint for small loopback control frames.
        let _ = stream.set_nodelay(true);
        stream
            .write_all(&encoded)
            .and_then(|()| stream.flush())
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("write failed: {err}"),
            })?;
        let _release = if let Some(cancel) = cancel {
            let peer = stream.try_clone().map_err(|error| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("could not own the viewer control socket: {error}"),
            })?;
            Some(cancel.on_cancel(move || {
                // Best-effort half-close on cancellation; leave the response half open
                // for the resident's settlement (peer/socket may already be closed).
                let _ = peer.shutdown(Shutdown::Write);
            }))
        } else {
            None
        };
        let response = read_frame(&mut stream).map_err(|err| ControlClientError {
            code: "control_unavailable".into(),
            detail: format!("read response failed: {err}"),
        })?;
        // Only return the socket to the pool when the server explicitly
        // advertised keep-alive on this response frame and no error occurred.
        if allow_pool
            && response.get("error").is_none_or(Value::is_null)
            && response.get("keepAlive").and_then(Value::as_bool) == Some(true)
        {
            return_pooled_stream(endpoint, stream);
        }
        Ok(response)
    }
}
