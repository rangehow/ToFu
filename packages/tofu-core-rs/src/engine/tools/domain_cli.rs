//! Direct in-process dispatcher for pure-Rust domain tools.
//!
//! All domain tools routed from [`super::registry`] execute directly in-process
//! against typed Rust functions in the linked domain crates (`tofu-project`,
//! `tofu-channels-router`, etc.) with zero subprocess spawning and zero JSON-lines
//! RPC daemon bridges.

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::engine::cancel::CancelToken;
use crate::engine::types::ToolRun;

/// Default per-request ceiling retained for caller API compatibility.
pub const DEFAULT_DOMAIN_CLI_TIMEOUT: Duration = Duration::from_secs(60);

/// Pure-Rust domain targets addressable by [`DomainCliPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DomainKind {
    Project,
    Browser,
    ChannelsRouter,
    KnowledgeStudio,
    MediaStudio,
    Paper,
    Research,
    Orchestration,
}

impl DomainKind {
    /// Linked crate name for diagnostics and version/ping metadata.
    pub fn crate_name(self) -> &'static str {
        match self {
            Self::Project => "tofu-project",
            Self::Browser => "tofu-browser",
            Self::ChannelsRouter => "tofu-channels-router",
            Self::KnowledgeStudio => "tofu-knowledge-studio",
            Self::MediaStudio => "tofu-media-studio",
            Self::Paper => "tofu-paper",
            Self::Research => "tofu-research",
            Self::Orchestration => "tofu-orchestration",
        }
    }

    /// Diagnostic domain label.
    pub fn binary_name(self) -> &'static str {
        self.crate_name()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainCliError {
    UnknownOp { domain: DomainKind, op: String },
    Remote { error_type: String, message: String },
    Cancelled,
}

impl std::fmt::Display for DomainCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownOp { domain, op } => {
                write!(f, "unknown tool operation {}::{op}", domain.crate_name())
            }
            Self::Remote {
                error_type,
                message,
            } => write!(f, "{error_type}: {message}"),
            Self::Cancelled => write!(f, "domain tool request cancelled"),
        }
    }
}

impl std::error::Error for DomainCliError {}

fn remote_error_from_map(map: Map<String, Value>) -> DomainCliError {
    let error_type = map
        .get("error_type")
        .or_else(|| map.get("error_kind"))
        .or_else(|| map.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("DomainError")
        .to_owned();
    let message = map
        .get("error")
        .or_else(|| map.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("domain tool operation failed")
        .to_owned();
    DomainCliError::Remote {
        error_type,
        message,
    }
}

fn dispatch_in_process(
    domain: DomainKind,
    op: &str,
    payload: &Value,
) -> Result<Value, DomainCliError> {
    if matches!(op, "version" | "ping") {
        return Ok(json!({
            "ok": true,
            "crate": domain.crate_name(),
            "engine": "pure-rust",
        }));
    }

    match domain {
        DomainKind::Project => {
            let res = match op {
                "pd_dag_compile_and_pump" => tofu_project::dag_rpc::compile_and_pump(payload),
                "pd_dag_mark_running" => tofu_project::dag_rpc::mark_running(payload),
                "pd_dag_step_heartbeat" => tofu_project::dag_rpc::step_heartbeat(payload),
                "pd_dag_on_code_complete" => tofu_project::dag_rpc::on_code_complete(payload),
                "pd_dag_on_verified" => tofu_project::dag_rpc::on_verified(payload),
                "pd_dag_park_redline" => tofu_project::dag_rpc::park_redline(payload),
                "pd_dag_resolve_redline" => tofu_project::dag_rpc::resolve_redline(payload),
                "pd_dag_cancel_directive" => tofu_project::dag_rpc::cancel_directive(payload),
                "pd_dag_watchdog_sweep" => tofu_project::dag_rpc::watchdog_sweep(payload),
                "pd_dag_board_snapshot" => tofu_project::dag_rpc::board_snapshot(payload),
                _ => {
                    return Err(DomainCliError::UnknownOp {
                        domain,
                        op: op.to_owned(),
                    })
                }
            };
            res.map_err(|err| remote_error_from_map(err.to_response_map()))
        }
        DomainKind::ChannelsRouter => {
            let res = match op {
                "router.decision.evaluate" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_decision(
                        "evaluate", payload,
                    )
                }
                "router.decision.resolve" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_decision(
                        "resolve", payload,
                    )
                }
                "router.decision.sweep" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_decision("sweep", payload)
                }
                "router.directive.emit" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_directive("emit", payload)
                }
                "router.directive.revoke" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_directive(
                        "revoke", payload,
                    )
                }
                "router.memo.rework" => {
                    tofu_channels_router::router::autonomy_rpc::dispatch_memo("rework", payload)
                }
                _ => {
                    return Err(DomainCliError::UnknownOp {
                        domain,
                        op: op.to_owned(),
                    })
                }
            };
            res.map_err(|err| DomainCliError::Remote {
                error_type: err.error_type,
                message: err.message,
            })
        }
        DomainKind::MediaStudio => {
            if op == "motion_plan" || op == "motion_video_storyboard_check" {
                let scenes_val = payload.get("scenes").unwrap_or(payload);
                let findings = tofu_media_studio::motion::gates::check_storyboard(
                    scenes_val,
                    [0.5, 18.0],
                    0.25,
                );
                Ok(serde_json::json!({
                    "ok": findings.is_empty(),
                    "findings": findings,
                }))
            } else if op == "motion_render" || op == "slides_render" {
                tofu_media_studio::motion::cinema::dispatch_cinema_op(
                    "cinema_render_cutlist",
                    payload,
                )
                .map_err(|message| DomainCliError::Remote {
                    error_type: "MediaStudioError".to_owned(),
                    message,
                })
            } else {
                tofu_media_studio::motion::cinema::dispatch_cinema_op(op, payload).map_err(
                    |message| DomainCliError::Remote {
                        error_type: "MediaStudioError".to_owned(),
                        message,
                    },
                )
            }
        }
        DomainKind::Browser
        | DomainKind::KnowledgeStudio
        | DomainKind::Paper
        | DomainKind::Research
        | DomainKind::Orchestration => Err(DomainCliError::UnknownOp {
            domain,
            op: op.to_owned(),
        }),
    }
}

/// Thread-safe in-process dispatcher for linked pure-Rust domain tools.
pub struct DomainCliPool {
    closed: AtomicBool,
}

impl DomainCliPool {
    /// Create a new in-process domain tool dispatcher.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
        })
    }

    /// Create a default in-process domain tool dispatcher.
    pub fn discover_default(_data_root: Option<&Path>) -> Arc<Self> {
        Self::new()
    }

    /// Invoke `op` with `payload` for `domain` directly in-process.
    pub fn call(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return Err(DomainCliError::Cancelled);
        }
        dispatch_in_process(domain, op, payload)
    }

    /// Invoke `op` directly in-process, honoring cancellation.
    pub fn call_with_timeout(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        _timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        self.call(domain, op, payload, cancel)
    }

    /// Invoke a domain tool operation and format its output as a [`ToolRun`].
    pub fn run_tool(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        match self.call(domain, op, payload, cancel) {
            Ok(result) => {
                let output = match result {
                    Value::String(s) => s,
                    other => {
                        serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string())
                    }
                };
                ToolRun::Finished {
                    output,
                    is_error: false,
                }
            }
            Err(DomainCliError::Cancelled) => ToolRun::Cancelled { entered: false },
            Err(err) => ToolRun::Finished {
                output: format!("Error invoking {}::{op}: {err}", domain.crate_name()),
                is_error: true,
            },
        }
    }

    /// Mark the dispatcher closed so subsequent calls fail with [`DomainCliError::Cancelled`].
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl Drop for DomainCliPool {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_domains_execute_directly_in_process_and_report_unknown_ops() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();

        for domain in [
            DomainKind::Project,
            DomainKind::Browser,
            DomainKind::ChannelsRouter,
            DomainKind::KnowledgeStudio,
            DomainKind::MediaStudio,
            DomainKind::Paper,
            DomainKind::Research,
            DomainKind::Orchestration,
        ] {
            let res = pool
                .call(domain, "version", &json!({}), &cancel)
                .unwrap_or_else(|err| panic!("{domain:?}::version failed: {err}"));
            assert_eq!(res["crate"], domain.crate_name());
        }

        // Real in-process DAG board snapshot call into `tofu_project::dag_rpc`.
        let board = pool
            .call(
                DomainKind::Project,
                "pd_dag_board_snapshot",
                &json!({"dag_revision": 1, "nodes": {}}),
                &cancel,
            )
            .unwrap();
        assert_eq!(board["dagRevision"], json!(1));
        assert!(board["contextSha256"].is_string());

        // Real in-process autonomy directive call into `tofu_channels_router`.
        let err = pool
            .call(
                DomainKind::ChannelsRouter,
                "router.directive.emit",
                &json!({}),
                &cancel,
            )
            .unwrap_err();
        assert!(matches!(err, DomainCliError::Remote { .. }), "{err:?}");

        // Non-existent op surfaces as typed `UnknownOp`.
        let err = pool
            .call(
                DomainKind::Project,
                "__definitely_unknown_op__",
                &json!({}),
                &cancel,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                DomainCliError::UnknownOp {
                    domain: DomainKind::Project,
                    ..
                }
            ),
            "expected UnknownOp, got {err:?}"
        );

        pool.close();
    }

    #[test]
    fn dispatcher_honors_cancel_and_close() {
        let pool = DomainCliPool::new();
        let cancel = CancelToken::new();

        let cancelled = CancelToken::new();
        cancelled.cancel("test_stop");
        assert_eq!(
            pool.call(DomainKind::Project, "version", &json!({}), &cancelled)
                .unwrap_err(),
            DomainCliError::Cancelled
        );

        pool.close();
        assert_eq!(
            pool.call(DomainKind::Project, "version", &json!({}), &cancel)
                .unwrap_err(),
            DomainCliError::Cancelled
        );
    }
}
