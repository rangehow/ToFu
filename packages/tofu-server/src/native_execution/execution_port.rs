use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Condvar;
use std::time::Instant;

use crate::execution_host::ExecutionHostPort;
use http::{Method, StatusCode};
use serde_json::Value;

use crate::execution::{
    ExecutionCapability, ExecutionError, ExecutionOwner, ExecutionPort, ExecutionReceipt,
    ExecutionRequest,
};

use super::*;

impl ExecutionPort for NativeExecution {
    fn capability(&self) -> ExecutionCapability {
        let capability = self.host.capability();
        ExecutionCapability {
            available: capability.available,
            owner: ExecutionOwner::NativeCore,
            reason: capability.reason,
        }
    }

    fn preflight(&self, request: &ExecutionRequest) -> Result<(), ExecutionError> {
        let endpoint = format!("{} {}", request.method, request.path);
        if request.method != Method::POST {
            return Err(ExecutionError::UnsupportedOperation {
                endpoint,
                owner: ExecutionOwner::NativeCore,
                reason: "the native execution owner accepts POST operations only",
            });
        }
        if request.path == "/api/v4/tasks/start"
            || (self.human_gates.is_some() && request.path == "/api/v4/chat/human-response")
            || (self.commands.is_some() && task_segment(&request.path, "/tool_result").is_some())
            || task_segment(&request.path, "/abort").is_some()
            || chat_abort_task_id(&request.path).is_some()
            || swarm_control_target(&request.path).is_some()
            || (self.commands.is_some()
                && (request.path == "/api/v4/chat/stdin-response"
                    || chat_interrupt_task_id(&request.path).is_some()
                    || chat_background_task_id(&request.path).is_some()))
        {
            return Ok(());
        }
        Err(ExecutionError::UnsupportedOperation {
            endpoint,
            owner: ExecutionOwner::NativeCore,
            reason: "only POST task-start, abort, client-tool, command, guidance, \
                     and swarm-control callbacks are routed through the native execution gate",
        })
    }

    fn submit(&self, request: ExecutionRequest) -> Result<ExecutionReceipt, ExecutionError> {
        self.preflight(&request)?;
        let endpoint = format!("{} {}", request.method, request.path);
        let owner_user_id = request
            .owner_user_id
            .filter(|owner| *owner > 0)
            .ok_or_else(|| ExecutionError::NativeRefusal {
                endpoint: endpoint.clone(),
                status: StatusCode::UNAUTHORIZED,
                code: "unauthorized".to_owned(),
                detail: "resident execution requires an authenticated owner".to_owned(),
            })?;
        if request.path == "/api/v4/tasks/start" {
            let body = request
                .body
                .as_ref()
                .ok_or_else(|| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid_request".to_owned(),
                    detail: "start requires a JSON body".to_owned(),
                })?;
            let (_, start) = self
                .build_start_request(owner_user_id, body)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            let receipt = self
                .start_and_notify(owner_user_id, body, start)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: receipt.task_id,
                accepted: receipt.accepted,
            });
        }
        if request.path == "/api/v4/chat/stdin-response" {
            let (id, line) = request
                .body
                .as_ref()
                .and_then(Value::as_object)
                .filter(|p| {
                    p.keys()
                        .all(|key| matches!(key.as_str(), "stdinId" | "input" | "eof"))
                })
                .and_then(|p| {
                    let id = p.get("stdinId")?.as_str()?.trim();
                    let input = match p.get("input") {
                        None | Some(Value::Null) => "",
                        Some(value) => value.as_str()?,
                    };
                    let eof = match p.get("eof") {
                        None | Some(Value::Null) => false,
                        Some(value) => value.as_bool()?,
                    };
                    Some((id, (!eof).then_some(input)))
                })
                .ok_or_else(|| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid_request".into(),
                    detail: "Invalid command input".into(),
                })?;
            self.send_stdin(owner_user_id, id, line)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint,
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: id.to_owned(),
                accepted: true,
            });
        }
        if request.path == "/api/v4/chat/human-response" {
            let params = request
                .body
                .as_ref()
                .and_then(Value::as_object)
                .filter(|params| params.len() == 2)
                .and_then(|params| {
                    Some((
                        params.get("guidanceId")?.as_str()?,
                        params.get("response")?.as_str()?,
                    ))
                })
                .ok_or_else(|| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid_request".to_owned(),
                    detail: "human-response requires guidanceId and response.".to_owned(),
                })?;
            self.answer_guidance(owner_user_id, params.0.trim(), params.1)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint,
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: params.0.trim().to_owned(),
                accepted: true,
            });
        }
        if let Some((swarm, agent)) = swarm_control_target(&request.path) {
            self.send_swarm_control(owner_user_id, swarm, agent)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint,
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: swarm.to_owned(),
                accepted: true,
            });
        }
        if let Some(task_id) = task_segment(&request.path, "/tool_result") {
            self.deliver_client_tool(
                owner_user_id,
                &task_id,
                request.body.as_ref().unwrap_or(&Value::Null),
            )
            .map_err(|failure| ExecutionError::NativeRefusal {
                endpoint,
                status: failure.status,
                code: failure.code,
                detail: failure.detail,
            })?;
            return Ok(ExecutionReceipt {
                task_id,
                accepted: true,
            });
        }
        if let Some(task_id) = chat_background_task_id(&request.path) {
            let params = request
                .body
                .as_ref()
                .and_then(Value::as_object)
                .filter(|params| params.len() == 2)
                .and_then(|params| {
                    let round = params
                        .get("roundNum")?
                        .as_u64()
                        .and_then(|round| u32::try_from(round).ok())
                        .filter(|round| *round > 0)?;
                    let call = params.get("toolCallId")?.as_str()?.trim();
                    (!call.is_empty() && call.chars().count() <= 256).then_some((round, call))
                })
                .ok_or_else(|| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: StatusCode::BAD_REQUEST,
                    code: "invalid_request".to_owned(),
                    detail: "background-command requires a positive roundNum and a toolCallId"
                        .to_owned(),
                })?;
            let data = self
                .background_command(owner_user_id, task_id, params.0, params.1)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: task_id.to_owned(),
                accepted: data["backgrounded"] == true,
            });
        }
        if let Some(task_id) = chat_interrupt_task_id(&request.path) {
            let data = self
                .interrupt_command(owner_user_id, task_id)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: task_id.to_owned(),
                accepted: data["interrupted"] == true,
            });
        }
        if let Some(task_id) =
            task_segment(&request.path, "/abort").or_else(|| chat_abort_task_id(&request.path))
        {
            let owner_i64 =
                i64::try_from(owner_user_id).map_err(|_| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: StatusCode::UNAUTHORIZED,
                    code: "unauthorized".to_owned(),
                    detail: "invalid owner user id".to_owned(),
                })?;
            let receipt = self
                .abort_task_impl(owner_i64, &task_id)
                .map_err(|failure| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: failure.status,
                    code: failure.code,
                    detail: failure.detail,
                })?;
            return Ok(ExecutionReceipt {
                task_id: receipt["taskId"].as_str().unwrap_or(&task_id).to_owned(),
                accepted: receipt["aborted"].as_bool().unwrap_or(false),
            });
        }
        Err(ExecutionError::UnsupportedOperation {
            endpoint,
            owner: ExecutionOwner::NativeCore,
            reason: "operation is not implemented by the native execution owner",
        })
    }

    fn begin_shutdown(&self) {
        self.host.cancel_active("server_shutdown");
        if let Some(factory) = &self.oauth_factory {
            factory.cancel_compaction("server_shutdown");
        }
    }

    fn shutdown(&self) {
        let deadline = self.host.shutdown_deadline();
        if !self.shutdown_until(deadline) {
            crate::server::record_execution_shutdown_incomplete();
        }
    }
}

struct BgShutdownWaiter {
    handle: std::thread::JoinHandle<()>,
    done: Arc<(Mutex<bool>, Condvar)>,
    started: Instant,
}

impl BgShutdownWaiter {
    fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> Option<Self> {
        let started = Instant::now();
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_done = Arc::clone(&done);
        let spawned = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(work));
                let (lock, cvar) = &*worker_done;
                let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                *finished = true;
                cvar.notify_all();
            });
        match spawned {
            Ok(handle) => Some(Self {
                handle,
                done,
                started,
            }),
            Err(_) => {
                eprintln!(
                    "[tofu-exec-host] failed to spawn {name} helper thread; \
                     skipping unbounded wait"
                );
                None
            }
        }
    }

    fn wait_until(self, label: &str, deadline: Instant) -> bool {
        let (lock, cvar) = &*self.done;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            let now = Instant::now();
            if now >= deadline {
                let thread_id = self.handle.thread().id();
                if self.started >= deadline {
                    eprintln!(
                        "[tofu-exec-host] shutdown deadline already elapsed before {label} \
                         completed; detaching helper thread thread_id={thread_id:?}"
                    );
                } else {
                    eprintln!(
                        "[tofu-exec-host] detaching wedged {label} thread past \
                         deadline thread_id={thread_id:?}"
                    );
                }
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, _) = cvar
                .wait_timeout(finished, remaining)
                .unwrap_or_else(|e| e.into_inner());
            finished = guard;
        }
        drop(finished);
        let _ = self.handle.join();
        true
    }
}

impl NativeExecution {
    /// Cancel active tasks, drain worker threads, compaction workers, and
    /// background commands CONCURRENTLY until `deadline`, detaching anything
    /// still running past `deadline`. One wedged worker thread can never starve
    /// background-command SIGTERM/SIGKILL or compaction pool shutdown.
    pub fn shutdown_until(&self, deadline: Instant) -> bool {
        if let Some(factory) = &self.oauth_factory {
            factory.cancel_compaction("server_shutdown");
        }
        let bg_waiter = self.commands.as_ref().map(|commands| {
            let commands = Arc::clone(commands);
            BgShutdownWaiter::spawn("tofu-exec-bg-shutdown", move || {
                commands.shutdown_background_commands();
            })
        });
        let compaction_waiter = self.oauth_factory.as_ref().map(|factory| {
            let factory = Arc::clone(factory);
            BgShutdownWaiter::spawn("tofu-exec-compaction-shutdown", move || {
                factory.shutdown_compaction();
            })
        });
        let summary = self.host.shutdown_until("server_shutdown", deadline);
        let mut clean = summary.detached == 0;
        if let Some(waiter) = bg_waiter {
            match waiter {
                Some(w) => {
                    if !w.wait_until("background-command shutdown", deadline) {
                        clean = false;
                    }
                }
                None => clean = false,
            }
        }
        if let Some(waiter) = compaction_waiter {
            match waiter {
                Some(w) => {
                    if !w.wait_until("compaction worker shutdown", deadline) {
                        clean = false;
                    }
                }
                None => clean = false,
            }
        }
        clean
    }
}

pub(super) fn swarm_control_target(path: &str) -> Option<(&str, Option<&str>)> {
    if let Some(id) = path
        .strip_prefix("/api/v4/swarm/abort/")
        .or_else(|| path.strip_prefix("/api/v4/agents/swarm/abort/"))
    {
        return (!id.is_empty() && !id.contains('/')).then_some((id, None));
    }
    let tail = path.strip_prefix("/api/v4/swarm/runs/")?;
    let (swarm, agent) = tail.strip_suffix("/stop")?.split_once("/agents/")?;
    [swarm, agent]
        .into_iter()
        .all(|id| !id.is_empty() && !id.contains('/'))
        .then_some((swarm, Some(agent)))
}

pub(super) fn task_segment(path: &str, suffix: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/tasks/")?;
    let task_id = rest.strip_suffix(suffix)?;
    if task_id.is_empty() || task_id.contains('/') || task_id == "start" {
        return None;
    }
    Some(task_id.to_owned())
}

pub(super) fn chat_background_task_id(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/v4/chat/background-command/")?;
    (!raw.is_empty() && !raw.contains('/')).then_some(raw)
}

pub(super) fn chat_interrupt_task_id(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/v4/chat/interrupt-command/")?;
    (!raw.is_empty() && !raw.contains('/')).then_some(raw)
}

pub(super) fn chat_abort_task_id(path: &str) -> Option<String> {
    let task_id = path.strip_prefix("/api/v4/chat/abort/")?;
    if task_id.is_empty() || task_id.contains('/') {
        return None;
    }
    Some(task_id.to_owned())
}
