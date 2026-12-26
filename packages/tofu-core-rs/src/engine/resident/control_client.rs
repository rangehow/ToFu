//! Resident command-control TCP client and per-method reply budgets.

use super::*;
use serde::Serialize;

#[derive(Serialize)]
struct WireControlRequest<'a> {
    format: &'static str,
    #[serde(rename = "serviceId")]
    service_id: &'a str,
    token: &'a str,
    #[serde(rename = "requestId")]
    request_id: &'a str,
    #[serde(rename = "ownerId")]
    owner_id: u64,
    method: &'a str,
    #[serde(rename = "taskId")]
    task_id: &'a str,
    params: &'a Value,
    #[serde(rename = "deadlineUnixMs")]
    deadline_unix_ms: u64,
}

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

/// One-shot loopback `command_control_v1` client (no automatic replay).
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

    /// Snapshot active (and optionally settled) tasks owned by `owner_id`.
    pub fn list_active_tasks(
        endpoint: &ControlEndpoint,
        owner_id: u64,
        include_settled: bool,
    ) -> Result<Value, ControlClientError> {
        Self::call(
            endpoint,
            "list_active_tasks",
            "",
            owner_id,
            json!({ "includeSettled": include_settled }),
            None,
        )
    }

    /// Remove a settled task owned by `owner_id` from the resident registry.
    pub fn remove_settled_task(
        endpoint: &ControlEndpoint,
        owner_id: u64,
        task_id: &str,
    ) -> Result<Value, ControlClientError> {
        Self::call(
            endpoint,
            "remove_settled_task",
            task_id,
            owner_id,
            json!({}),
            None,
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
        let wire_request = WireControlRequest {
            format: FORMAT,
            service_id: &endpoint.service_id,
            token: &endpoint.token,
            request_id: &request_id,
            owner_id,
            method,
            task_id,
            params: &params,
            deadline_unix_ms: deadline,
        };
        let encoded =
            super::control_server::encode_frame_serializable(&wire_request).map_err(|err| {
                ControlClientError {
                    code: "control_failed".into(),
                    detail: format!("encode failed: {err}"),
                }
            })?;
        let response = Self::send_encoded(endpoint, method, deadline, &encoded, cancel)?;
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
        let method = payload["method"].as_str().unwrap_or("");
        let deadline_unix_ms = payload["deadlineUnixMs"].as_u64().unwrap_or(0);
        let encoded = encode_frame(payload).map_err(|err| ControlClientError {
            code: "control_failed".into(),
            detail: format!("encode failed: {err}"),
        })?;
        Self::send_encoded(endpoint, method, deadline_unix_ms, &encoded, None)
    }

    fn send_encoded(
        endpoint: &ControlEndpoint,
        method: &str,
        deadline_unix_ms: u64,
        encoded: &[u8],
        cancel: Option<&CancelToken>,
    ) -> Result<Value, ControlClientError> {
        let addr: SocketAddr = if endpoint.host == "127.0.0.1" {
            SocketAddr::from(([127, 0, 0, 1], endpoint.port))
        } else {
            format!("{}:{}", endpoint.host, endpoint.port)
                .parse()
                .map_err(|err| ControlClientError {
                    code: "control_unavailable".into(),
                    detail: format!("invalid endpoint address: {err}"),
                })?
        };
        if !addr.ip().is_loopback() {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "command_control_v1 client connects to loopback only".into(),
            });
        }
        if encoded.len().saturating_sub(4) > MAX_CONTROL_FRAME_BYTES {
            let (code, detail) = if method == "browser_poll" {
                (
                    "browser_poll_too_large",
                    "browser poll exceeds the private frame limit",
                )
            } else {
                (
                    "control_refused",
                    "control request frame exceeds the private frame limit",
                )
            };
            return Err(ControlClientError {
                code: code.into(),
                detail: detail.into(),
            });
        }
        let timeout = Duration::from_millis(ACKNOWLEDGEMENT_MS);
        let mut stream =
            TcpStream::connect_timeout(&addr, timeout).map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("connect failed: {err}"),
            })?;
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
            .write_all(encoded)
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
        read_frame(&mut stream).map_err(|err| ControlClientError {
            code: "control_unavailable".into(),
            detail: format!("read response failed: {err}"),
        })
    }
}
