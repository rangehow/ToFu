//! `tofu-server`'s concrete resident-execution port.
//!
//! One [`NativeExecutionHost`] is shared by both boundaries:
//! - [`ExecutionPort`], which answers the composition gate and the internal
//!   submit path;
//! - [`TaskExecutionPort`], which serves `POST /api/v4/tasks/start` and
//!   `POST /api/v4/tasks/{id}/abort`.
//!
//! Supported start bodies use `kind: "native-turn"` (with explicit resolved
//! Turn identity/input) as well as standalone deliverable kinds
//! (`"longform-report"`, `"slides-deck"`, `"research"`, and
//! `"research-action"`). Unknown or retired task kinds are refused with a typed
//! `execution_operation_unsupported`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::execution_host::engine::{
    ActiveTurnRegistry, CommandControlClient, ControlEndpoint, PendingHumanGateRegistry,
};
use crate::execution_host::{
    deliver_swarm_autocontinue_started, deliver_swarm_complete, deliver_swarm_started,
    AbortRequest, ExecutionHostPort, HostError, Message, NativeExecutionHost, ReasoningBlock, Role,
    StartReceipt, StartRequest, TaskIdentity, TaskRemoval, ToolCall,
};
use http::{Method, StatusCode};
use serde_json::{json, Map, Value};
use sha2::Digest as _;
use tofu_core_rs::engine::provider_routing::ModelRoutingStore;
use tofu_core_rs::engine::provider_wire::StreamingTransportPort;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::execution::McpToolInventory;
use tofu_front_host::routes::execution::{
    CompactionBilling, DurableJobAvailability, DurableOrchestrationRole, LiveGuidanceCommand,
    LocalPaperBuildExecutionRequest, PaperBuildControl, PaperBuildExecutionRequest,
    TaskExecutionFailure, TaskExecutionPort, MAX_HUMAN_GATE_REQUEST_ID_LENGTH,
    MAX_HUMAN_GATE_RESPONSE_LENGTH,
};
use tofu_paper::paper_build::{retain_paper_build, PaperBuildStore};

use tofu_mcp::network::native::NativeNetworkBinding;

use crate::execution::{
    ExecutionCapability, ExecutionError, ExecutionOwner, ExecutionPort, ExecutionReceipt,
    ExecutionRequest,
};

/// Native owner shared by the composition gate and the task routes.
pub struct NativeExecution {
    host: Arc<NativeExecutionHost>,
    commands: Option<Arc<ActiveTurnRegistry>>,
    human_gates: Option<Arc<PendingHumanGateRegistry>>,
    push_hub: Option<Arc<PushHub>>,
    resident_control: Option<PathBuf>,
    compaction_storage: Option<(Arc<tofu_storage_client::StorageV2Client>, PathBuf)>,
    compaction_network: Mutex<Option<Arc<NativeNetworkBinding>>>,
}

struct StoragePaperStore<'a> {
    client: &'a tofu_storage_client::StorageV2Client,
    control: &'a PaperBuildControl,
}

impl PaperBuildStore for StoragePaperStore<'_> {
    fn command(&self, operation: &str, payload: &Value) -> Result<Value, String> {
        let command = |payload: &Value| {
            self.client
                .command(operation, payload.as_object(), None, None)
                .map_err(|error| format!("{error:?}"))
        };
        if operation == "paper.document.finish" {
            let mut payload = payload.clone();
            payload[tofu_contracts::paper_build_viewer::TASK_ID_FIELD] =
                json!(self.control.task_id);
            self.control
                .finish(|| -> Result<Option<Value>, String> {
                    let outcome = command(&payload)?;
                    Ok((outcome["viewer_cancelled"] != true).then_some(outcome))
                })?
                .ok_or_else(|| "Paper build cancelled".into())
        } else if self.control.cancelled() {
            Err("Paper build cancelled".into())
        } else {
            command(payload)
        }
    }
}

impl NativeExecution {
    pub fn new(host: Arc<NativeExecutionHost>) -> Self {
        Self {
            host,
            commands: None,
            human_gates: None,
            push_hub: None,
            resident_control: None,
            compaction_storage: None,
            compaction_network: Mutex::new(None),
        }
    }

    pub(crate) fn with_command_registry(mut self, commands: Arc<ActiveTurnRegistry>) -> Self {
        self.commands = Some(commands);
        self
    }

    pub(crate) fn with_human_gates(mut self, human_gates: Arc<PendingHumanGateRegistry>) -> Self {
        self.human_gates = Some(human_gates);
        self
    }

    pub(crate) fn with_push_hub(mut self, push_hub: Arc<PushHub>) -> Self {
        self.push_hub = Some(push_hub);
        self
    }

    pub(crate) fn with_compaction_storage(
        mut self,
        storage: Option<Arc<tofu_storage_client::StorageV2Client>>,
        config_dir: PathBuf,
    ) -> Self {
        self.compaction_storage = storage.map(|storage| (storage, config_dir));
        self
    }

    pub(crate) fn compaction_transport(&self) -> Option<Arc<dyn StreamingTransportPort>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(Arc::new(
            self.outbound_network()?.provider_transport(runtime, None),
        ))
    }

    fn outbound_network(&self) -> Option<Arc<NativeNetworkBinding>> {
        let (storage, config_dir) = self.compaction_storage.as_ref()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let mut binding = self.compaction_network.lock().ok()?;
        if binding.is_none() {
            *binding = NativeNetworkBinding::for_process(
                storage.owner_id(),
                config_dir.clone(),
                runtime.clone(),
                None,
            )
            .ok();
        }
        binding.clone()
    }

    async fn post_codex_authorization(
        &self,
        owner: i64,
        endpoint: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Value), StatusCode> {
        use tofu_front_host::routes::execution::MAX_AUXILIARY_RESPONSE_BYTES;

        let (storage, _) = self
            .compaction_storage
            .as_ref()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        if u64::try_from(owner).ok() != Some(storage.owner_id()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let client = self
            .outbound_network()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
            .exact_client(Some("subscription".into()));
        // The Codex authorization endpoints use the existing 30-second request deadline.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut response = client
                .send(endpoint, |client| {
                    client
                        .post(endpoint)
                        .header("Content-Type", content_type)
                        .header("Accept", "application/json")
                        .body(body.clone())
                })
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            let status = response.status();
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?
            {
                if bytes.len().saturating_add(chunk.len()) > MAX_AUXILIARY_RESPONSE_BYTES {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                bytes.extend_from_slice(&chunk);
            }
            let payload = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            Ok((status, payload))
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
    }

    pub(crate) fn with_resident_control(mut self, path: PathBuf) -> Self {
        self.resident_control = Some(path);
        self
    }

    fn mcp_storage_scope(&self, principal: &AuthContext) -> Option<(u64, Option<u64>)> {
        let owner = u64::try_from(principal.owner_user_id?)
            .ok()
            .filter(|owner| *owner > 0)?;
        let (storage, _) = self.compaction_storage.as_ref()?;
        if owner != storage.owner_id() {
            return None;
        }
        let tenant = storage.tenant_id();
        if !Self::control_tenant_matches(principal, tenant) {
            return None;
        }
        Some((owner, tenant))
    }

    fn control_tenant_matches(principal: &AuthContext, storage_tenant: Option<u64>) -> bool {
        (principal.via_open_mode && principal.tenant_id.is_none())
            || principal.tenant_id == storage_tenant.map(|tenant| tenant.to_string())
    }

    fn mcp_control(&self, principal: &AuthContext) -> Option<(ControlEndpoint, u64, Option<u64>)> {
        let (owner, tenant) = self.mcp_storage_scope(principal)?;
        let endpoint =
            ControlEndpoint::from_current_service_state(self.resident_control.as_ref()?).ok()?;
        Some((endpoint, owner, tenant))
    }

    fn remote_control(
        &self,
        method: &str,
        owner: u64,
        task_id: &str,
        params: Value,
        result_flag: &str,
    ) -> Result<Option<Value>, TaskExecutionFailure> {
        let Some(path) = &self.resident_control else {
            return Ok(None);
        };
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The resident execution owner did not confirm the request.",
            )
        };
        let scoped_guidance = method == "guidance_answer" && params.get("liveCommand").is_some();
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        let result = CommandControlClient::call(&endpoint, method, task_id, owner, params, None)
            .map_err(|error| {
                if method == "guidance_answer" {
                    Self::guidance_storage_failure(&error.code, &error.detail)
                } else {
                    unavailable()
                }
            })?;
        if result.is_null() {
            return Ok(None);
        }
        let valid = match (result_flag, result[result_flag].as_bool()) {
            ("resolved", Some(true)) if scoped_guidance => {
                result.as_object().is_some_and(|row| row.len() == 2)
                    && result["acceptance"]
                        .as_object()
                        .is_some_and(|receipt| receipt.len() == 2)
                    && result["acceptance"]["conversationRevision"].is_u64()
                    && result["acceptance"]["idempotentReplay"].is_boolean()
            }
            ("resolved", Some(true)) => result.as_object().is_some_and(|row| row.len() == 1),
            ("aborted", Some(true)) => result.as_object().is_some_and(|row| row.len() == 1),
            ("known", Some(true)) if method == "swarm_status" => Self::valid_swarm_status(&result),
            ("stopped", Some(true)) => result["status"] == "stopped",
            ("stopped", Some(false)) => {
                result["reason"] == "not_running"
                    && result["status"]
                        .as_str()
                        .is_some_and(|status| !status.is_empty())
            }
            ("interrupted", Some(true)) => result["pid"].as_u64().is_some_and(|pid| pid > 0),
            ("backgrounded", Some(true)) => result["commandId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            ("interrupted" | "backgrounded", Some(false)) => result["reason"].is_string(),
            _ => false,
        };
        if valid {
            Ok(Some(result))
        } else {
            Err(unavailable())
        }
    }

    fn deliver_client_tool(
        &self,
        owner: u64,
        task: &str,
        body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let params = ActiveTurnRegistry::client_tool_callback_params(task, body).ok_or_else(|| {
            TaskExecutionFailure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid client tool result",
                "Expected call_id, content, and optional boolean is_error within the callback limits.",
            )
        })?;
        let call_id = params["call_id"]
            .as_str()
            .expect("validated call ID")
            .to_owned();
        let local = self
            .commands
            .as_ref()
            .is_some_and(|registry| registry.resolve_client_tool(owner, task, &params));
        // Scoped standalone headless tasks start in this API host. A missed
        // callback is a replay or belongs to another task, never the resident.
        let local_headless =
            tofu_core_rs::engine::storage_v2::is_scoped_headless_tool_task_id(task);
        if !local
            && (local_headless
                || self
                    .remote_control(
                        "client_tool_result",
                        owner,
                        task,
                        Value::Object(params),
                        "resolved",
                    )?
                    .is_none())
        {
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "task_not_found",
                "Pending client tool not found",
                "No live client tool call with this ID belongs to this task.",
            ));
        }
        Ok(json!({"taskId": task, "callId": call_id, "resolved": true}))
    }

    fn guidance_storage_failure(code: &str, detail: &str) -> TaskExecutionFailure {
        let status = match code {
            "database_not_found" => StatusCode::NOT_FOUND,
            "database_invalid_payload" => StatusCode::BAD_REQUEST,
            "database_conflict" | "turn_projection_stale" => StatusCode::CONFLICT,
            "database_forbidden" => StatusCode::FORBIDDEN,
            "control_unavailable" | "control_refused" => {
                return TaskExecutionFailure::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "execution_host_unavailable",
                    "Execution host unavailable",
                    "The resident execution owner did not confirm the guidance response.",
                )
            }
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        TaskExecutionFailure::new(status, code, "Guidance response rejected", detail)
    }

    fn answer_guidance(
        &self,
        owner: u64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.deliver_guidance(owner, guidance_id, response, None)
    }

    fn deliver_guidance(
        &self,
        owner: u64,
        guidance_id: &str,
        response: &str,
        command: Option<&LiveGuidanceCommand>,
    ) -> Result<Value, TaskExecutionFailure> {
        if guidance_id.trim().is_empty()
            || guidance_id.chars().count() > MAX_HUMAN_GATE_REQUEST_ID_LENGTH
            || response.trim().is_empty()
            || response.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH
        {
            return Err(TaskExecutionFailure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid guidance response",
                "A valid guidanceId and non-empty response are required.",
            ));
        }
        let gates = self.human_gates.as_ref().ok_or_else(|| {
            Self::unsupported("human-response", "no human guidance registry is composed")
        })?;
        let missing = || {
            TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Not found",
                "Guidance request not found or expired",
            )
        };
        let local = match command {
            Some(command) => gates.answer_attended(owner, guidance_id, response, command),
            None => gates.answer_owned(owner, guidance_id, response),
        };
        let receipt = match local {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                let mut params = json!({"response":response});
                if let Some(command) = command {
                    params["liveCommand"] = json!(command);
                }
                self.remote_control("guidance_answer", owner, guidance_id, params, "resolved")?
                    .ok_or_else(missing)?
            }
            Err(error) if error.code == "database_not_found" => return Err(missing()),
            Err(error) => return Err(Self::guidance_storage_failure(&error.code, &error.message)),
        };
        Ok(if command.is_some() {
            receipt["acceptance"].clone()
        } else {
            json!({"guidanceId": guidance_id})
        })
    }

    pub fn host(&self) -> &Arc<NativeExecutionHost> {
        &self.host
    }

    fn send_stdin(
        &self,
        owner: u64,
        stdin_id: &str,
        line: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        if stdin_id.is_empty()
            || stdin_id.chars().count() > MAX_HUMAN_GATE_REQUEST_ID_LENGTH
            || line.is_some_and(|line| line.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH)
        {
            return Err(invalid(
                "stdinId/input",
                "empty stdinId or an oversized field",
            ));
        }
        let commands = self.commands.as_ref().ok_or_else(|| {
            Self::unsupported("stdin-response", "no command registry is composed")
        })?;
        if !commands.respond_to_command_stdin(owner, stdin_id, line)
            && self
                .remote_control(
                    "stdin_response",
                    owner,
                    stdin_id,
                    json!({"input": line}),
                    "resolved",
                )?
                .is_none()
        {
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Not found",
                "Stdin request not found or expired",
            ));
        }
        Ok(json!({"stdinId": stdin_id}))
    }

    fn interrupt_command(
        &self,
        owner_user_id: u64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let commands = self.commands.as_ref().ok_or_else(|| {
            Self::unsupported("interrupt-command", "no command registry is composed")
        })?;
        if let Some(local) =
            commands.interrupt_owned(owner_user_id, task_id, "user_command_interrupt")
        {
            return Ok(local);
        }
        self.remote_control(
            "interrupt",
            owner_user_id,
            task_id,
            json!({}),
            "interrupted",
        )?
        .or_else(|| {
            // A known task can be admitted or settled with no live command.
            self.host.status(owner_user_id, task_id).ok().map(|task| {
                let reason = if task.status == "running" {
                    "no_active_command"
                } else {
                    "task_not_running"
                };
                json!({"interrupted": false, "reason": reason})
            })
        })
        .ok_or_else(|| TaskExecutionFailure::not_found(task_id))
    }

    fn background_command(
        &self,
        owner: u64,
        task_id: &str,
        round: u32,
        call: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let registry = self.commands.as_ref().ok_or_else(|| {
            Self::unsupported("background-command", "no command registry is composed")
        })?;
        if let Some(local) = registry.background_command(owner, task_id, round, call) {
            return Ok(local);
        }
        self.remote_control(
            "background",
            owner,
            task_id,
            json!({"round_num": round, "tool_call_id": call}),
            "backgrounded",
        )?
        .or_else(|| {
            self.host.status(owner, task_id).ok().map(|task| {
                let reason = if task.status == "running" {
                    "no_active_command"
                } else {
                    "task_not_running"
                };
                json!({"backgrounded": false, "reason": reason})
            })
        })
        .ok_or_else(|| TaskExecutionFailure::not_found(task_id))
    }

    fn failure(error: HostError) -> TaskExecutionFailure {
        TaskExecutionFailure::from_status(
            error.status_code(),
            error.code(),
            error.title(),
            error.detail(),
        )
    }

    fn unsupported(operation: &str, detail: &str) -> TaskExecutionFailure {
        TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            format!("`{operation}` is not implemented by the native execution owner: {detail}"),
        )
    }
}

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
            let receipt = self
                .host
                .abort(AbortRequest {
                    owner_user_id,
                    task_id,
                    reason: "user_abort".to_owned(),
                })
                .map_err(|error| ExecutionError::NativeRefusal {
                    endpoint: endpoint.clone(),
                    status: StatusCode::from_u16(error.status_code())
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    code: error.code().to_owned(),
                    detail: error.detail(),
                })?;
            return Ok(ExecutionReceipt {
                task_id: receipt.task_id,
                accepted: receipt.accepted,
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
    }

    fn shutdown(&self) {
        self.host.shutdown("server_shutdown");
        if let Some(commands) = &self.commands {
            commands.shutdown_background_commands();
        }
    }
}

impl NativeExecution {
    fn valid_swarm_status(result: &Value) -> bool {
        let nonempty = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
        if !nonempty(&result["swarm_id"])
            || !nonempty(&result["swarm_run_id"])
            || !result["active"].is_boolean()
            || !result["terminated"].is_boolean()
            || !result["awaitingContinue"].is_boolean()
            || (result["active"] == true && result["terminated"] == true)
        {
            return false;
        }
        let Some(agents) = result["agents"].as_array() else {
            return false;
        };
        let mut ids = std::collections::HashSet::new();
        agents.iter().all(|agent| {
            agent["agent_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && ids.insert(id))
                && agent["role"].is_string()
                && nonempty(&agent["status"])
                && agent["aborted"].is_boolean()
        })
    }

    fn send_swarm_control(
        &self,
        owner: u64,
        swarm: &str,
        agent: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        if self.resident_control.is_none() {
            return Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The swarm execution owner is unavailable.",
            ));
        }
        let mut params = json!({});
        if let Some((storage, _)) = &self.compaction_storage {
            params["tenantId"] = json!(storage.tenant_id());
        }
        match agent {
            None => {
                if self
                    .remote_control("swarm_abort", owner, swarm, params, "aborted")?
                    .is_none()
                {
                    return Err(TaskExecutionFailure::new(
                        StatusCode::NOT_FOUND,
                        "not_found",
                        "Swarm not found",
                        "Swarm not found",
                    ));
                }
                if let Some(hub) = &self.push_hub {
                    deliver_swarm_complete(hub, owner, swarm, Some(swarm), Some("aborted"));
                }
                Ok(json!({"message": "Swarm abort requested"}))
            }
            Some(agent) => {
                params["agent_id"] = json!(agent);
                let result = self
                    .remote_control("swarm_agent_stop", owner, swarm, params, "stopped")?
                    .ok_or_else(|| {
                        TaskExecutionFailure::new(
                            StatusCode::NOT_FOUND,
                            "swarm_agent_not_found",
                            "Swarm agent not found",
                            "No live swarm agent with this run and agent ID",
                        )
                    })?;
                if result["stopped"] == false {
                    return Err(TaskExecutionFailure::new(
                        StatusCode::CONFLICT,
                        "swarm_agent_not_running",
                        "Swarm agent not running",
                        format!(
                            "Agent {agent:?} has no live invocation to stop (status: {})",
                            result["status"].as_str().unwrap_or("")
                        ),
                    ));
                }
                Ok(json!({"stopped":true, "swarmId":swarm, "agentId":agent}))
            }
        }
    }
}

impl NativeExecution {
    fn supports_orchestration_jobs(
        &self,
        owner: i64,
        expected: &str,
        capability: Option<&str>,
    ) -> bool {
        self.orchestration_job_availability(
            owner,
            expected,
            capability,
            DurableJobAvailability::ProbeUnavailable,
        ) == DurableJobAvailability::Available
    }

    fn sidecar_health_capability(&self, field: &'static str) -> Option<&'static str> {
        self.compaction_storage
            .as_ref()
            .filter(|(client, _)| client.capabilities().requires_health_capability_probe())
            .map(|_| field)
    }

    fn orchestration_job_availability(
        &self,
        owner: i64,
        expected: &str,
        capability: Option<&str>,
        gone: DurableJobAvailability,
    ) -> DurableJobAvailability {
        use DurableJobAvailability::{Available, ProbeUnavailable, Unsupported};
        let (Some((client, _)), Some(path), Ok(owner)) = (
            &self.compaction_storage,
            &self.resident_control,
            u64::try_from(owner),
        ) else {
            return Unsupported;
        };
        if client.owner_id() != owner {
            return Unsupported;
        }
        let caps = client.capabilities();
        if !caps.supports_native_execution {
            return Unsupported;
        }
        let capability = if caps.requires_health_capability_probe() {
            capability.or(Some("ownerScopedOrchestrationRoleExecution"))
        } else {
            capability
        };
        let endpoint = match ControlEndpoint::probe_current_service_state(path) {
            Ok(Some(endpoint)) => endpoint,
            Ok(None) => return gone,
            Err(_) => return ProbeUnavailable,
        };
        if let Some(capability) = capability {
            let health = client.health(None);
            if health[capability] != 1 {
                return if health["ready"] == true {
                    Unsupported
                } else {
                    ProbeUnavailable
                };
            }
        }
        let Ok(report) =
            CommandControlClient::call(&endpoint, "health", "", owner, json!({}), None)
        else {
            return ProbeUnavailable;
        };
        if report["state"] != "ready" {
            return ProbeUnavailable;
        }
        let (host, port) = client.endpoint();
        let jobs = &report["durableJobs"];
        if jobs["storageEndpoint"] == json!([host, port])
            && jobs["storageTenantId"] == json!(client.tenant_id())
            && jobs["kinds"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == expected))
        {
            Available
        } else {
            Unsupported
        }
    }
}

impl NativeExecution {
    /// Startup handshake: this server build can execute Antigravity and
    /// OpenCode CLI turns, but only a resident engine advertising the
    /// matching capabilities can run them. Warn once at boot (instead of
    /// failing silently per feature later) when the paired engine predates
    /// this build; native turns are unaffected, so startup still proceeds.
    pub(crate) fn log_capability_handshake(&self) {
        if self.resident_control.is_none() || self.compaction_storage.is_none() {
            return;
        }
        for capability in [
            tofu_oauth::antigravity::RESIDENT_CAPABILITY,
            tofu_oauth::opencode::RESIDENT_CAPABILITY,
        ] {
            if !self.resident_turn_ready(capability) {
                eprintln!(
                    "tofu-server: runtime handshake: resident engine does not advertise {capability}; \
                     CLI turns are unavailable until the runtime generation is updated"
                );
            }
        }
    }

    fn resident_turn_ready(&self, capability: &str) -> bool {
        let (Some(path), Some((storage, _))) = (&self.resident_control, &self.compaction_storage)
        else {
            return false;
        };
        let Some(endpoint) = ControlEndpoint::current_service_with_capability(path, capability)
        else {
            return false;
        };
        let Ok(health) = CommandControlClient::call(
            &endpoint,
            "health",
            "",
            storage.owner_id(),
            json!({}),
            None,
        ) else {
            return false;
        };
        let (host, port) = storage.endpoint();
        health["state"] == "ready"
            && health["durableJobs"]["storageEndpoint"] == json!([host, port])
            && health["durableJobs"]["storageTenantId"] == json!(storage.tenant_id())
    }
}

impl TaskExecutionPort for NativeExecution {
    fn antigravity_turn_ready(&self) -> bool {
        self.resident_turn_ready(tofu_oauth::antigravity::RESIDENT_CAPABILITY)
    }

    fn opencode_turn_ready(&self) -> bool {
        self.resident_turn_ready(tofu_oauth::opencode::RESIDENT_CAPABILITY)
    }

    fn run_local_paper_build(
        &self,
        request: &LocalPaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "paper_runtime_unavailable",
                "Paper build runtime unavailable",
                "The local paper compiler is unavailable.",
            )
        };
        let cancelled = || {
            TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "paper_build_cancelled",
                "Paper build cancelled",
                "The paper build no longer has an active viewer.",
            )
        };
        if control.cancelled() {
            return Err(cancelled());
        }
        let (storage, _) = self.compaction_storage.as_ref().ok_or_else(unavailable)?;
        if request.owner_user_id <= 0 || storage.owner_id() != request.owner_user_id as u64 {
            return Err(TaskExecutionFailure::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Permission denied",
                "The paper build belongs to another owner.",
            ));
        }
        let client = storage.as_ref();
        let source = json!({
            "source": "local",
            "project_root": request.project_root.clone(),
            "path": request.main_file.clone(),
            "main_file": request.main_file.clone(),
            "label": if request.label.is_empty() { "Local paper" } else { &request.label },
        });
        let registered = client
            .command(
                "paper.document.register",
                Some(
                    &json!({"user_id": request.owner_user_id, "source": source})
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
                None,
                None,
            )
            .map_err(|error| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "paper_build_unavailable",
                    "Paper build unavailable",
                    format!("register: {error:?}"),
                )
            })?;
        let document_id = registered["document_id"]
            .as_str()
            .ok_or_else(unavailable)?
            .to_owned();
        let request_key = format!(
            "{:x}",
            sha2::Sha256::digest(
                format!(
                    "{}:{}:{}",
                    request.conversation_id, document_id, control.task_id
                )
                .as_bytes()
            )
        );
        let requested = client
            .command(
                "paper.document.request",
                Some(
                    &json!({
                        "user_id": request.owner_user_id,
                        "document_id": document_id,
                        "conversation_id": request.conversation_id,
                        "request_key": request_key,
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
                None,
                None,
            )
            .map_err(|error| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "paper_build_unavailable",
                    "Paper build unavailable",
                    format!("request: {error:?}"),
                )
            })?;
        let generation = requested["generation"].as_u64().ok_or_else(unavailable)?;
        let abandon = || {
            let payload = json!({
                "user_id": request.owner_user_id,
                "document_id": document_id,
                "generation": generation,
            });
            let _ = client.command("paper.document.abandon", payload.as_object(), None, None);
        };
        let build_id = uuid::Uuid::new_v4().simple().to_string();
        let engine = if request.engine.trim().is_empty() {
            "auto"
        } else {
            request.engine.as_str()
        };
        let result = match tofu_paper::build_runner::build_project_explicit(
            std::path::Path::new(&request.project_root),
            &request.main_file,
            request.owner_user_id,
            &document_id,
            &build_id,
            engine,
            &|| control.cancelled(),
        ) {
            Ok(result) => result,
            Err(error) => {
                abandon();
                if error.code() == Some("cancelled") {
                    return Err(cancelled());
                }
                return Err(TaskExecutionFailure::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "paper_build_failed",
                    "Paper build failed",
                    error.python_text(),
                ));
            }
        };
        let mut receipt = result.receipt;
        receipt["target"] = json!("host");
        let store = StoragePaperStore { client, control };
        let retained = match retain_paper_build(
            &store,
            request.owner_user_id as u64,
            &document_id,
            generation,
            &receipt,
            &result.artifacts,
        ) {
            Ok(retained) => retained,
            Err(error) => {
                abandon();
                if control.cancelled() {
                    return Err(cancelled());
                }
                return Err(TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "paper_build_unavailable",
                    "Paper build unavailable",
                    error.message.clone(),
                ));
            }
        };
        Ok(json!({
            "receipt": receipt,
            "document_id": document_id,
            "generation": generation,
            "published": retained["published"].as_bool().unwrap_or(false),
            "artifacts": result.artifacts.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
        }))
    }

    fn run_paper_build(
        &self,
        request: &PaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "paper_runtime_unavailable",
                "Paper build runtime unavailable",
                "The resident paper build owner is unavailable.",
            )
        };
        let (storage, _) = self.compaction_storage.as_ref().ok_or_else(unavailable)?;
        if request.owner_user_id <= 0 || storage.owner_id() != request.owner_user_id as u64 {
            return Err(TaskExecutionFailure::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Permission denied",
                "The paper build belongs to another owner.",
            ));
        }
        let path = self.resident_control.as_ref().ok_or_else(unavailable)?;
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        let cancel = tofu_core_rs::engine::cancel::CancelToken::new();
        let result = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    if control.wait_for_cancellation() {
                        cancel.cancel("paper viewer lease ended");
                    }
                })
                .map_err(|_| unavailable())?;
            let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                CommandControlClient::call_paper_build(
                    &endpoint,
                    storage.owner_id(),
                    json!({
                        "project_id": request.project_id,
                        "viewer_task_id": control.task_id,
                        "mcp_server": request.mcp_server,
                        "main_file": request.main_file,
                        "conversation_id": request.conversation_id,
                    }),
                    &cancel,
                )
            }));
            control.close_wait();
            response.map_err(|_| unavailable())
        })?;
        result.map_err(|error| {
            if error.code == tofu_contracts::paper_build_viewer::CANCELLED_CODE {
                return TaskExecutionFailure::new(
                    StatusCode::CONFLICT,
                    tofu_contracts::paper_build_viewer::CANCELLED_CODE,
                    "Paper build cancelled",
                    "The browser no longer holds an active paper build subscription.",
                );
            }
            TaskExecutionFailure::new(
                StatusCode::BAD_GATEWAY,
                "paper_build_unavailable",
                "Paper build unavailable",
                format!("The resident paper build failed: {error:?}"),
            )
        })
    }

    fn admit_direct_chat(
        &self,
        request: tofu_front_host::routes::execution::DirectChatAdmission,
    ) -> Result<
        Box<dyn tofu_front_host::routes::execution::DirectChatSettlement>,
        TaskExecutionFailure,
    > {
        crate::direct_chat_billing::admit(
            self.compaction_storage
                .as_ref()
                .map(|(storage, _)| Arc::clone(storage)),
            request,
        )
    }

    fn check_paid_timer(
        &self,
        request: tofu_front_host::routes::execution::PaidTimerCheckRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "timer_readiness_unavailable",
                "Timer readiness unavailable",
                "The owned model transport is unavailable.",
            )
        };
        let (storage, config_dir) = self.compaction_storage.as_ref().ok_or_else(unavailable)?;
        let transport = self.compaction_transport().ok_or_else(unavailable)?;
        if request.billing.wallet.is_empty() {
            return check_unbilled_personal_timer(storage, config_dir, request, transport);
        }
        crate::timer_model_check::check(storage, config_dir, request, transport)
    }

    fn refresh_codex_token(
        &self,
        owner: i64,
        form: Vec<u8>,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        use tofu_oauth::providers::CODEX_TOKEN_URL;

        Box::pin(self.post_codex_authorization(
            owner,
            CODEX_TOKEN_URL,
            "application/x-www-form-urlencoded",
            form,
        ))
    }

    fn codex_device_request(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::CodexDeviceRequest,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        use tofu_front_host::routes::execution::CodexDeviceRequest;
        use tofu_oauth::providers::{
            CODEX_CLIENT_ID, CODEX_DEVICE_TOKEN_URL, CODEX_DEVICE_USERCODE_URL, CODEX_TOKEN_URL,
        };

        let (endpoint, content_type, body) = match request {
            CodexDeviceRequest::Start => (
                CODEX_DEVICE_USERCODE_URL,
                "application/json",
                json!({"client_id":CODEX_CLIENT_ID})
                    .to_string()
                    .into_bytes(),
            ),
            CodexDeviceRequest::Poll {
                device_auth_id,
                user_code,
            } => (
                CODEX_DEVICE_TOKEN_URL,
                "application/json",
                json!({"device_auth_id":device_auth_id,"user_code":user_code})
                    .to_string()
                    .into_bytes(),
            ),
            CodexDeviceRequest::Exchange { form } => {
                (CODEX_TOKEN_URL, "application/x-www-form-urlencoded", form)
            }
        };
        Box::pin(self.post_codex_authorization(owner, endpoint, content_type, body))
    }

    fn oauth_token_exchange(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::OAuthTokenExchangeRequest,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        use tofu_front_host::routes::execution::OAuthTokenExchangeRequest;
        use tofu_oauth::providers::{CLAUDE_TOKEN_URL, CODEX_TOKEN_URL};

        let (endpoint, content_type, body) = match request {
            OAuthTokenExchangeRequest::CodexForm { form } => {
                (CODEX_TOKEN_URL, "application/x-www-form-urlencoded", form)
            }
            OAuthTokenExchangeRequest::ClaudeJson { body } => {
                (CLAUDE_TOKEN_URL, "application/json", body)
            }
        };
        Box::pin(self.post_codex_authorization(owner, endpoint, content_type, body))
    }

    fn send_codex_text(
        &self,
        request: tofu_front_host::routes::execution::CodexTextRequest,
    ) -> tofu_front_host::routes::execution::CodexTextFuture<'_> {
        use tofu_front_host::routes::execution::{
            AUXILIARY_TIMEOUT_SECS, MAX_AUXILIARY_RESPONSE_BYTES,
        };
        use tofu_mcp::network::NetworkError;

        Box::pin(async move {
            let (storage, _) = self
                .compaction_storage
                .as_ref()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            if u64::try_from(request.owner).ok() != Some(storage.owner_id()) {
                return Err(StatusCode::FORBIDDEN);
            }
            let client = self
                .outbound_network()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
                .exact_client(Some("subscription".into()));
            tokio::time::timeout(
                std::time::Duration::from_secs(AUXILIARY_TIMEOUT_SECS),
                async {
                    let mut response = client
                        .send_authorized(
                            &request.endpoint,
                            || async {
                                (request.authorize)().await.ok_or_else(|| {
                                    NetworkError::Authority(
                                        "Codex account authorization changed".into(),
                                    )
                                })
                            },
                            |client, headers| {
                                client
                                    .post(&request.endpoint)
                                    .headers(headers)
                                    .body(request.payload.clone())
                            },
                        )
                        .await
                        .map_err(|error| match error {
                            NetworkError::Authority(_) => StatusCode::SERVICE_UNAVAILABLE,
                            _ => StatusCode::BAD_GATEWAY,
                        })?;
                    match response.status().as_u16() {
                        200..=299 => {}
                        401 => return Err(StatusCode::UNAUTHORIZED),
                        402 => return Err(StatusCode::PAYMENT_REQUIRED),
                        429 => return Err(StatusCode::TOO_MANY_REQUESTS),
                        _ => return Err(StatusCode::BAD_GATEWAY),
                    }
                    let mut bytes = Vec::new();
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|_| StatusCode::BAD_GATEWAY)?
                    {
                        if bytes.len().saturating_add(chunk.len()) > MAX_AUXILIARY_RESPONSE_BYTES {
                            return Err(StatusCode::BAD_GATEWAY);
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(bytes)
                },
            )
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        })
    }

    fn orchestration_worker_availability(
        &self,
        owner: i64,
        role: DurableOrchestrationRole,
    ) -> DurableJobAvailability {
        let capability = match role {
            DurableOrchestrationRole::Single => None,
            DurableOrchestrationRole::LinearChain => Some("ownerScopedOrchestrationRoleChain"),
            DurableOrchestrationRole::FirstEdgeBranch => {
                Some("ownerScopedOrchestrationFirstEdgeBranch")
            }
            DurableOrchestrationRole::Checklist => Some("ownerScopedOrchestrationChecklistRole"),
            DurableOrchestrationRole::FirstEdgeChecklist => {
                Some("ownerScopedOrchestrationFirstEdgeChecklist")
            }
        };
        self.orchestration_job_availability(
            owner,
            role.worker_kind(),
            capability,
            DurableJobAvailability::ProbeUnavailable,
        )
    }

    fn draft_research_protocol(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::ResearchDraftRequest,
    ) -> Result<String, TaskExecutionFailure> {
        crate::research_protocol_draft::execute(
            self.compaction_storage.as_ref(),
            owner,
            request,
            self.compaction_transport(),
        )
    }

    fn mcp_catalog_snapshot(&self, principal: &AuthContext) -> Option<Vec<Value>> {
        let (endpoint, owner, tenant) = self.mcp_control(principal)?;
        let value = CommandControlClient::call(
            &endpoint,
            "mcp_catalog_snapshot",
            "",
            owner,
            json!({"tenantId": tenant}),
            None,
        )
        .ok()?;
        match value {
            Value::Array(rows) if rows.iter().all(Value::is_object) => Some(rows),
            _ => None,
        }
    }

    fn mcp_tool_inventory(&self, principal: &AuthContext) -> Option<McpToolInventory> {
        let (endpoint, owner, tenant) = self.mcp_control(principal)?;
        let value = CommandControlClient::call(
            &endpoint,
            "mcp_catalog_snapshot",
            "",
            owner,
            json!({"tenantId": tenant, "view": "management"}),
            None,
        )
        .ok()?;
        serde_json::from_value(value).ok()
    }

    fn mcp_settings_snapshot(
        &self,
        principal: &AuthContext,
    ) -> Result<Option<tofu_front_host::routes::execution::McpSettingsSnapshot>, TaskExecutionFailure>
    {
        let (owner, tenant) = self.mcp_storage_scope(principal).ok_or_else(|| {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The Settings request does not match the selected MCP owner and tenant.",
            )
        })?;
        let Some(endpoint) = self
            .resident_control
            .as_ref()
            .and_then(|path| ControlEndpoint::from_current_service_state(path).ok())
        else {
            return Ok(None);
        };
        let value = CommandControlClient::call(
            &endpoint,
            "mcp_catalog_snapshot",
            "",
            owner,
            json!({"tenantId": tenant, "view": "settings"}),
            None,
        )
        .ok();
        Ok(value.and_then(|value| serde_json::from_value(value).ok()))
    }

    fn connect_configured_mcp(
        &self,
        principal: &AuthContext,
        server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        #[derive(serde::Deserialize)]
        struct ConnectionReceipt {
            tools: Vec<String>,
            reused: bool,
        }
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm a connection.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let params = match server {
            Some(server) => json!({"tenantId": tenant, "server": server}),
            None => json!({"tenantId": tenant}),
        };
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_connect_configured",
            "",
            owner,
            params,
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(error) = result["error"].as_str() {
            let (status, detail) = match error {
                "mcp_server_not_found" => (
                    StatusCode::NOT_FOUND,
                    "The server is absent from the owner's MCP settings.",
                ),
                "mcp_server_disabled" => {
                    (StatusCode::CONFLICT, "The saved MCP server is disabled.")
                }
                "mcp_connect_config_changed" => (
                    StatusCode::CONFLICT,
                    "The live server uses a different configuration.",
                ),
                "mcp_config_unavailable" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The saved MCP configuration is unavailable.",
                ),
                "mcp_connect_failed" => (
                    StatusCode::BAD_GATEWAY,
                    "The MCP connector could not establish a session.",
                ),
                _ => return Err(unavailable()),
            };
            return Err(TaskExecutionFailure::new(
                status,
                error,
                "MCP connection unavailable",
                detail,
            ));
        }
        if let Some(server) = server {
            let receipt: ConnectionReceipt =
                serde_json::from_value(result).map_err(|_| unavailable())?;
            return Ok(json!({
                "server": server, "tools_count": receipt.tools.len(), "tool_names": receipt.tools,
                "execution": {"state": "connected", "reused": receipt.reused},
            }));
        }
        let connections: std::collections::BTreeMap<String, ConnectionReceipt> =
            serde_json::from_value(result["connections"].clone()).map_err(|_| unavailable())?;
        let total_tools: usize = connections
            .values()
            .map(|receipt| receipt.tools.len())
            .sum();
        let mut servers = serde_json::Map::new();
        let mut execution = serde_json::Map::new();
        for (name, receipt) in connections {
            execution.insert(
                name.clone(),
                json!({"state":"connected","reused":receipt.reused}),
            );
            servers.insert(name, json!({"tools":receipt.tools}));
        }
        Ok(json!({"servers":servers,"total_tools":total_tools,"execution":execution}))
    }

    fn disconnect_configured_mcp(
        &self,
        principal: &AuthContext,
        server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm disconnection.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let params = match server {
            Some(server) => json!({"tenantId":tenant,"server":server}),
            None => json!({"tenantId":tenant}),
        };
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_disconnect_configured",
            "",
            owner,
            params,
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(server) = server {
            if result["disconnected"] != Value::Bool(true) {
                return Err(unavailable());
            }
            return Ok(json!({
                "message": format!("Disconnected from \"{server}\""),
                "execution": {"state":"disconnected"},
            }));
        }
        if result["error"] == "mcp_config_unavailable" {
            return Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_config_unavailable",
                "MCP settings unavailable",
                "The owner's saved MCP servers could not be read.",
            ));
        }
        let settled: std::collections::BTreeMap<String, bool> =
            serde_json::from_value(result["disconnections"].clone()).map_err(|_| unavailable())?;
        let saved_settings_unavailable = result["saved_settings"] == "unavailable";
        let message = match (
            settled.values().all(|closed| *closed),
            saved_settings_unavailable,
        ) {
            (true, false) => "All MCP servers disconnected",
            (true, true) => "MCP sessions disconnected. The saved Settings list is unavailable.",
            (false, _) => "Some MCP sessions could not be confirmed closed",
        };
        let execution: serde_json::Map<_, _> = settled
            .into_iter()
            .map(|(name, closed)| {
                let state = if closed {
                    "disconnected"
                } else {
                    "unavailable"
                };
                (name, json!({"state":state}))
            })
            .collect();
        let mut receipt = json!({
            "message": message, "execution": execution,
        });
        if saved_settings_unavailable {
            receipt["saved_settings"] = json!("unavailable");
        }
        Ok(receipt)
    }

    fn replace_mcp_tool_filter(
        &self,
        principal: &AuthContext,
        server: &str,
        disabled_tools: &[String],
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm the tool filter.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_replace_tool_filter",
            "",
            owner,
            json!({"tenantId":tenant,"server":server,"disabled_tools":disabled_tools}),
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(code) = result["error"].as_str() {
            let (status, detail) = match code {
                "mcp_server_not_found" => (
                    StatusCode::NOT_FOUND,
                    "The server is absent from the owner's MCP settings.",
                ),
                "mcp_config_unavailable" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The saved MCP settings could not be updated. The request can be retried.",
                ),
                _ => return Err(unavailable()),
            };
            return Err(TaskExecutionFailure::new(
                status,
                code,
                "MCP tool filter unavailable",
                detail,
            ));
        }
        let applied = result["applied"].as_bool().ok_or_else(unavailable)?;
        let summary: tofu_front_host::routes::execution::McpSettingsSummary =
            serde_json::from_value(result["mcp_tool_summary"].clone())
                .map_err(|_| unavailable())?;
        Ok(json!({
            "server":server,
            "disabled_tools":disabled_tools,
            "mcp_tool_summary":summary,
            "execution":{"state":if applied {"applied"} else {"saved"}},
        }))
    }

    fn remove_mcp_server(
        &self,
        principal: &AuthContext,
        server: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm server removal.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_remove_configured",
            "",
            owner,
            json!({"tenantId":tenant,"server":server}),
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(code) = result["error"].as_str() {
            let (status, detail) = match code {
                "mcp_connect_config_changed" => (
                    StatusCode::CONFLICT,
                    "The saved server changed during removal.",
                ),
                "mcp_config_unavailable" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The saved settings could not be updated. The request can be retried.",
                ),
                "mcp_disconnect_unconfirmed" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The server transport did not confirm shutdown. The request can be retried.",
                ),
                _ => return Err(unavailable()),
            };
            return Err(TaskExecutionFailure::new(
                status,
                code,
                "MCP server removal unavailable",
                detail,
            ));
        }
        if result["removed"].as_bool() != Some(true) {
            return Err(unavailable());
        }
        Ok(json!({
            "message":format!("Server \"{server}\" removed"),
            "execution":{"state":"removed"},
        }))
    }

    fn trading_replay_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            tofu_storage_client::trading_replay_job::kind(),
            capability,
            DurableJobAvailability::Unsupported,
        )
    }

    fn research_review_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            tofu_front_host::RESEARCH_REVIEW_JOB_KIND,
            capability,
            DurableJobAvailability::ProbeUnavailable,
        )
    }

    fn research_ideate_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            tofu_front_host::RESEARCH_IDEATE_JOB_KIND,
            capability,
            DurableJobAvailability::ProbeUnavailable,
        )
    }

    fn survey_worker_availability(&self, owner: i64, job_kind: &str) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            job_kind,
            capability,
            DurableJobAvailability::Unsupported,
        )
    }

    fn run_project_checker(
        &self,
        owner: i64,
        project: &std::path::Path,
        definition: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let authenticated = u64::try_from(owner).is_ok_and(|owner| {
            self.compaction_storage
                .as_ref()
                .is_some_and(|(client, _)| client.owner_id() == owner)
        });
        if !authenticated {
            return Err(Self::failure(HostError::UnauthorizedOwner));
        }
        Ok(tofu_core_rs::engine::tools::command::execute_registered_checker(project, definition))
    }

    fn integration_worker_available(&self, owner: i64) -> bool {
        let capability = self.sidecar_health_capability("ownerScopedProjectIntegration");
        self.supports_orchestration_jobs(
            owner,
            tofu_front_host::PROJECT_INTEGRATION_JOB_KIND,
            capability,
        )
    }

    fn update_project_integration_refs(
        &self,
        owner: i64,
        project: &std::path::Path,
        action: tofu_project::git_lanes_engine::IntegrationRefAction,
    ) -> Result<Value, TaskExecutionFailure> {
        use tofu_core_rs::engine::cancel::CancelToken;
        use tofu_core_rs::engine::tools::command::verify_project_integration_gate;
        use tofu_core_rs::engine::tools::project_checkers::ProjectCheckers;
        use tofu_project::error::ProjectError;
        use tofu_project::git_lanes_engine::update_integration_refs;

        let Some((client, _)) = self
            .compaction_storage
            .as_ref()
            .filter(|(client, _)| u64::try_from(owner).ok() == Some(client.owner_id()))
        else {
            return Err(Self::failure(HostError::UnauthorizedOwner));
        };
        let cancel = CancelToken::new();
        update_integration_refs(
            project,
            action,
            || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX)
            },
            |transaction, base, target, command| {
                let (paths, retained) = transaction.change_inventory(base, target)?;
                let checkers = if matches!(
                    action,
                    tofu_project::git_lanes_engine::IntegrationRefAction::Promote { .. }
                ) {
                    let project_key = transaction
                        .project_root()
                        .to_str()
                        .ok_or_else(|| ProjectError::value("Invalid project path"))?;
                    Some(ProjectCheckers::load(client, project_key, "", "release")?)
                } else {
                    None
                };
                verify_project_integration_gate(
                    transaction,
                    base,
                    target,
                    &paths,
                    &retained,
                    command,
                    checkers.as_ref(),
                    &cancel,
                )
            },
        )
        .map_err(|error| {
            TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "integration_ref_update_refused",
                "Integration ref update refused",
                error.to_string(),
            )
        })
    }

    fn compact_idle_conversation(
        &self,
        owner: i64,
        tenant: &str,
        conversation: &str,
        document: &Value,
        billing: Option<&CompactionBilling>,
    ) -> Result<Value, TaskExecutionFailure> {
        crate::manual_compaction::compact(
            self.compaction_storage.as_ref(),
            owner,
            tenant,
            conversation,
            document,
            billing,
            self.compaction_transport(),
            self.push_hub.as_ref(),
        )
    }

    fn hint_scheduled_compaction(
        &self,
        owner: i64,
        tenant: &str,
        conversation: &str,
        request: &str,
    ) -> bool {
        let Ok(owner) = u64::try_from(owner) else {
            return false;
        };
        let Some(state) = self.resident_control.as_ref() else {
            return false;
        };
        let Ok(endpoint) = ControlEndpoint::from_current_service_state(state) else {
            return false;
        };
        CommandControlClient::call(
            &endpoint,
            "scheduled_compaction_hint",
            "",
            owner,
            json!({"tenantId": tenant, "conversationId": conversation, "requestId": request}),
            None,
        )
        .is_ok_and(|receipt| {
            receipt["requestId"] == request
                && receipt["attemptId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
        })
    }

    fn swarm_status(
        &self,
        principal: &AuthContext,
        task_id: &str,
    ) -> Result<Option<Value>, TaskExecutionFailure> {
        if self.resident_control.is_none() {
            return Ok(None);
        }
        let owner = principal
            .owner_user_id
            .and_then(|owner| u64::try_from(owner).ok())
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let (storage, _) = self.compaction_storage.as_ref().ok_or_else(|| {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The resident swarm owner has no selected storage scope.",
            )
        })?;
        if !Self::control_tenant_matches(principal, storage.tenant_id()) {
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Swarm not found",
                "Swarm not found in the current tenant",
            ));
        }
        self.remote_control(
            "swarm_status",
            owner,
            task_id,
            json!({"tenantId":storage.tenant_id()}),
            "known",
        )
    }

    fn control_swarm(
        &self,
        principal: &AuthContext,
        swarm: &str,
        agent: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = principal
            .owner_user_id
            .and_then(|owner| u64::try_from(owner).ok())
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let tenant = self
            .compaction_storage
            .as_ref()
            .and_then(|(storage, _)| storage.tenant_id());
        if !Self::control_tenant_matches(principal, tenant) {
            let (code, title, detail) = if agent.is_some() {
                (
                    "swarm_agent_not_found",
                    "Swarm agent not found",
                    "No live swarm agent with this run and agent ID",
                )
            } else {
                ("not_found", "Swarm not found", "Swarm not found")
            };
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                code,
                title,
                detail,
            ));
        }
        self.send_swarm_control(owner, swarm, agent)
    }

    fn start_headless_client_task(
        &self,
        owner: i64,
        request: &Value,
    ) -> Result<(), TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut route = request.clone();
        let paid_scope = tofu_core_rs::engine::storage_v2::PAID_CONTEXT;
        let paid = route
            .as_object_mut()
            .and_then(|fields| fields.remove(paid_scope));
        let mut task = to_start_request(owner, &route)?;
        if let Some(paid) = paid {
            task.context[paid_scope] = paid;
            task.auto_turn_retry_max = 0;
        }
        let checkpoint = request
            .get("checkpoint")
            .filter(|value| value.is_object())
            .ok_or_else(|| {
                invalid(
                    "checkpoint",
                    "Expected the accepted headless task checkpoint.",
                )
            })?;
        task.context["headlessCheckpoint"] = checkpoint.clone();
        self.host.start(task).map_err(Self::failure)?;
        Ok(())
    }

    fn answer_client_tool(
        &self,
        owner: i64,
        task: &str,
        body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.deliver_client_tool(owner, task, body)
    }

    fn answer_command_stdin(
        &self,
        owner: i64,
        stdin_id: &str,
        line: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.send_stdin(owner, stdin_id, line)
    }

    fn answer_human_guidance(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.answer_guidance(owner, guidance_id, response)
    }

    fn answer_attended_guidance(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
        command: &LiveGuidanceCommand,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.deliver_guidance(owner, guidance_id, response, Some(command))
    }

    fn background_task_command(
        &self,
        owner: i64,
        task_id: &str,
        round: u32,
        call: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut result = self.background_command(owner, task_id, round, call)?;
        // The handle is published in the tool result after the command transfer.
        if let Some(payload) = result.as_object_mut() {
            payload.remove("commandId");
        }
        Ok(result)
    }

    fn background_activity(&self, owner: i64) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut local_commands = self
            .commands
            .as_ref()
            .map(|commands| commands.list_background_commands_owned(owner))
            .unwrap_or_default();
        let Some(path) = &self.resident_control else {
            return Ok(json!({"swarms": [], "backgroundCommands": local_commands}));
        };
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The resident execution owner did not confirm background activity.",
            )
        };
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        let snapshot = CommandControlClient::call(
            &endpoint,
            "background_activity",
            "",
            owner,
            json!({}),
            None,
        )
        .map_err(|_| unavailable())?;
        let swarms = snapshot["swarms"].as_array().ok_or_else(unavailable)?;
        let remote_commands = snapshot["backgroundCommands"]
            .as_array()
            .ok_or_else(unavailable)?;
        let mut known: HashSet<String> = local_commands
            .iter()
            .filter_map(|row| row["command_id"].as_str().map(str::to_owned))
            .collect();
        for command in remote_commands {
            let id = command["command_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(unavailable)?;
            if known.insert(id.to_owned()) {
                local_commands.push(command.clone());
            }
        }
        Ok(json!({"swarms": swarms, "backgroundCommands": local_commands}))
    }

    fn interrupt_task_command(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.interrupt_command(owner, task_id)
    }

    fn start_task(&self, owner_user_id: i64, body: &Value) -> Result<Value, TaskExecutionFailure> {
        let owner_user_id = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| {
                TaskExecutionFailure::new(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "Authentication required",
                    "resident execution requires an authenticated positive owner",
                )
            })?;
        let (kind, start) = self.build_start_request(owner_user_id, body)?;
        let receipt = self.start_and_notify(owner_user_id, body, start)?;
        Ok(json!({
            "taskId": receipt.task_id,
            "task_id": receipt.task_id,
            "kind": kind,
            "deduped": receipt.duplicate,
        }))
    }

    fn prepare_github_account(
        &self,
        owner: i64,
        token: &str,
        plan: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "github_unavailable",
                "GitHub unavailable",
                "The resident GitHub account probe is unavailable.",
            )
        };
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(unavailable)?;
        let path = self.resident_control.as_ref().ok_or_else(unavailable)?;
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        CommandControlClient::call(
            &endpoint,
            "channel_github_account_probe",
            "",
            owner,
            json!({"token": token, "plan": plan}),
            None,
        )
        .map_err(|_| unavailable())
    }

    fn wake_channel_outbox(&self, owner: i64) -> bool {
        let Ok(owner) = u64::try_from(owner) else {
            return false;
        };
        if owner == 0 {
            return false;
        }
        let Some(path) = &self.resident_control else {
            return false;
        };
        let Ok(endpoint) = ControlEndpoint::from_current_service_state(path) else {
            return false;
        };
        CommandControlClient::call(&endpoint, "channel_outbox_wake", "", owner, json!({}), None)
            .is_ok_and(|response| response["woken"] == true)
    }

    fn abort_conversation_before(
        &self,
        owner_user_id: i64,
        conversation_id: &str,
        stop_at: SystemTime,
    ) -> usize {
        let Ok(owner_user_id) = u64::try_from(owner_user_id) else {
            return 0;
        };
        if owner_user_id == 0 {
            return 0;
        }
        let mut aborted =
            self.host
                .abort_conversation_before(owner_user_id, conversation_id, stop_at);
        let mut resident_task_ids: HashSet<String> = HashSet::new();
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if let Some((storage, _)) = &self.compaction_storage {
            if let Ok(Value::Array(rows)) = storage.query(
                "worker_job.active.list",
                json!({
                    "user_id": owner_user_id,
                    "task_kinds": ["conversation-attempt", "conversation-plan"],
                })
                .as_object(),
                None,
                None,
            ) {
                for row in rows {
                    let matches = row
                        .get("conversationId")
                        .or_else(|| row.get("convId"))
                        .or_else(|| row.pointer("/payload/conversationId"))
                        .and_then(Value::as_str)
                        == Some(conversation_id);
                    if !matches {
                        continue;
                    }
                    let Some(task_id) = row
                        .get("taskId")
                        .or_else(|| row.get("task_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    resident_task_ids.insert(task_id.to_owned());
                    let cid = format!("abort-conv:{owner_user_id}:{task_id}:{now_ms}");
                    if let Ok(res) = storage.command(
                        "worker_job.request_cancel",
                        json!({
                            "task_id": task_id,
                            "user_id": owner_user_id,
                            "now_ms": now_ms,
                            "reason": "conversation_aborted_by_user",
                        })
                        .as_object(),
                        Some(&cid),
                        None,
                    ) {
                        if res["accepted"] == true {
                            aborted += 1;
                        }
                    }
                }
            }
        }
        if let Some(path) = &self.resident_control {
            if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                if let Ok(resp) = CommandControlClient::call(
                    &endpoint,
                    "active_turns",
                    "",
                    owner_user_id,
                    json!({}),
                    None,
                ) {
                    if let Some(turns) = resp["turns"].as_array() {
                        for turn in turns {
                            if turn["conversationId"].as_str() == Some(conversation_id) {
                                if let Some(tid) = turn
                                    .get("id")
                                    .or_else(|| turn.get("taskId"))
                                    .and_then(Value::as_str)
                                {
                                    resident_task_ids.insert(tid.to_owned());
                                }
                            }
                        }
                    }
                }
                for task_id in resident_task_ids {
                    if CommandControlClient::call(
                        &endpoint,
                        "abort",
                        &task_id,
                        owner_user_id,
                        json!({"reason": "conversation_aborted_by_user"}),
                        None,
                    )
                    .is_ok_and(|res| {
                        res["aborting"] == true || res["accepted"] == true || res["aborted"] == true
                    }) && aborted == 0
                    {
                        aborted += 1;
                    }
                }
            }
        }
        aborted
    }

    fn abort_task(&self, owner_user_id: i64, task_id: &str) -> Result<Value, TaskExecutionFailure> {
        let owner_user_id = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| {
                TaskExecutionFailure::new(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "Authentication required",
                    "resident execution requires an authenticated positive owner",
                )
            })?;
        let local = self.host.abort(AbortRequest {
            owner_user_id,
            task_id: task_id.to_owned(),
            reason: "user_abort".to_owned(),
        });
        let local_receipt = match local {
            Ok(receipt) => Some(receipt),
            Err(HostError::TaskNotFound { .. }) => None,
            Err(other) => return Err(Self::failure(other)),
        };

        // Also cancel any matching durable worker job (`conversation-attempt`,
        // `conversation-plan`) in storage so split-process workers observe it.
        let mut durable_cancelled = false;
        let mut durable_already_terminal = false;
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if let Some((storage, _)) = &self.compaction_storage {
            let mut cancel_ids: Vec<String> = Vec::new();
            if task_id.starts_with("conversation-attempt:")
                || task_id.starts_with("conversation-plan:")
            {
                cancel_ids.push(task_id.to_owned());
            } else if let Ok(Value::Array(rows)) = storage.query(
                "worker_job.active.list",
                json!({
                    "user_id": owner_user_id,
                    "task_kinds": ["conversation-attempt", "conversation-plan"],
                })
                .as_object(),
                None,
                None,
            ) {
                for row in rows {
                    let row_tid = row
                        .get("taskId")
                        .or_else(|| row.get("task_id"))
                        .and_then(Value::as_str);
                    let row_attempt = row
                        .get("attemptId")
                        .or_else(|| row.pointer("/payload/attemptId"))
                        .and_then(Value::as_str);
                    if row_tid == Some(task_id) || row_attempt == Some(task_id) {
                        if let Some(tid) = row_tid {
                            cancel_ids.push(tid.to_owned());
                        }
                    }
                }
            }
            for tid in &cancel_ids {
                let cid = format!("abort-task:{owner_user_id}:{tid}:{now_ms}");
                if let Ok(res) = storage.command(
                    "worker_job.request_cancel",
                    json!({
                        "task_id": tid,
                        "user_id": owner_user_id,
                        "now_ms": now_ms,
                        "reason": "user_abort",
                    })
                    .as_object(),
                    Some(&cid),
                    None,
                ) {
                    if res["accepted"] == true {
                        durable_cancelled = true;
                    } else if res["alreadyTerminal"] == true {
                        durable_already_terminal = true;
                    }
                }
            }
        }

        // Forward `"abort"` RPC to live `tofu-engine serve` so active turns
        // cancel immediately without waiting for heartbeat expiry.
        let mut resident_aborted = false;
        let mut resident_already_cancelled = false;
        if let Some(path) = &self.resident_control {
            if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                if let Ok(res) = CommandControlClient::call(
                    &endpoint,
                    "abort",
                    task_id,
                    owner_user_id,
                    json!({"reason": "user_abort"}),
                    None,
                ) {
                    if res["aborting"] == true || res["accepted"] == true || res["aborted"] == true
                    {
                        resident_aborted = true;
                    }
                    if res["alreadyCancelled"] == true {
                        resident_already_cancelled = true;
                    }
                }
            }
        }

        if let Some(receipt) = local_receipt {
            return Ok(json!({
                "aborted": receipt.accepted || durable_cancelled || resident_aborted,
                "taskId": receipt.task_id,
                "alreadyCancelled": receipt.already_cancelled || resident_already_cancelled,
            }));
        }
        if durable_cancelled || resident_aborted || resident_already_cancelled {
            return Ok(json!({
                "aborted": durable_cancelled || resident_aborted,
                "taskId": task_id,
                "alreadyCancelled": resident_already_cancelled,
            }));
        }
        if durable_already_terminal {
            return Ok(json!({
                "aborted": false,
                "taskId": task_id,
                "alreadyCancelled": true,
            }));
        }
        Err(TaskExecutionFailure::not_found(task_id))
    }

    fn snapshot_tasks(&self, owner_user_id: i64) -> Value {
        let Some(owner_user_id) = u64::try_from(owner_user_id).ok().filter(|id| *id > 0) else {
            return json!([]);
        };
        let mut rows = self
            .host
            .snapshot_owned(owner_user_id)
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut seen: HashSet<String> = rows
            .iter()
            .filter_map(|row| {
                row.get("task_id")
                    .or_else(|| row.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            })
            .collect();
        if let Some(path) = &self.resident_control {
            if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                if let Ok(snapshot) =
                    CommandControlClient::list_active_tasks(&endpoint, owner_user_id, true)
                {
                    if let Some(remote_tasks) = snapshot.get("tasks").and_then(Value::as_array) {
                        for remote in remote_tasks {
                            let Some(task_id) = remote
                                .get("id")
                                .or_else(|| remote.get("task_id"))
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                            else {
                                continue;
                            };
                            if !seen.insert(task_id.to_owned()) {
                                continue;
                            }
                            rows.push(project_resident_task_row(task_id, remote));
                        }
                    }
                }
            }
        }
        // Preserve active-first ordering across merged local + resident rows.
        let mut active_rows = Vec::with_capacity(rows.len());
        let mut settled_rows = Vec::new();
        for row in rows {
            if is_active_task_row(&row) {
                active_rows.push(row);
            } else {
                settled_rows.push(row);
            }
        }
        active_rows.extend(settled_rows);
        Value::Array(active_rows)
    }

    fn remove_task(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner_user_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| TaskExecutionFailure::not_found(task_id))?;
        match self.host.remove_owned_task(owner, task_id) {
            TaskRemoval::Removed => Ok(json!({"taskId": task_id, "status": "deleted"})),
            TaskRemoval::Active => Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "task_active",
                "Task is still active",
                "Cancellation was requested. Delete the task after it reaches a terminal state.",
            )),
            TaskRemoval::Settling => Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "task_settling",
                "Task is still settling",
                "Retry deletion after terminal settlement.",
            )),
            TaskRemoval::Missing => {
                if let Some(path) = &self.resident_control {
                    if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                        if let Ok(result) =
                            CommandControlClient::remove_settled_task(&endpoint, owner, task_id)
                        {
                            if result["removed"] == true {
                                return Ok(json!({"taskId": task_id, "status": "deleted"}));
                            }
                            if result["removed"] == false {
                                let reason = result["reason"].as_str().unwrap_or("");
                                if reason == "task_still_active" {
                                    return Err(TaskExecutionFailure::new(
                                        StatusCode::CONFLICT,
                                        "task_active",
                                        "Task is still active",
                                        "Cancellation was requested. Delete the task after it reaches a terminal state.",
                                    ));
                                }
                                return Err(TaskExecutionFailure::new(
                                    StatusCode::CONFLICT,
                                    "task_settling",
                                    "Task is still settling",
                                    "Retry deletion after terminal settlement.",
                                ));
                            }
                        }
                    }
                }
                Err(TaskExecutionFailure::not_found(task_id))
            }
        }
    }
}

fn swarm_control_target(path: &str) -> Option<(&str, Option<&str>)> {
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

fn task_segment(path: &str, suffix: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/tasks/")?;
    let task_id = rest.strip_suffix(suffix)?;
    if task_id.is_empty() || task_id.contains('/') || task_id == "start" {
        return None;
    }
    Some(task_id.to_owned())
}

fn chat_background_task_id(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/v4/chat/background-command/")?;
    (!raw.is_empty() && !raw.contains('/')).then_some(raw)
}

fn chat_interrupt_task_id(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/v4/chat/interrupt-command/")?;
    (!raw.is_empty() && !raw.contains('/')).then_some(raw)
}

fn chat_abort_task_id(path: &str) -> Option<String> {
    let task_id = path.strip_prefix("/api/v4/chat/abort/")?;
    if task_id.is_empty() || task_id.contains('/') {
        return None;
    }
    Some(task_id.to_owned())
}

impl NativeExecution {
    fn resolve_default_model(&self, owner_user_id: u64) -> Option<String> {
        if let Some((client, _)) = self
            .compaction_storage
            .as_ref()
            .filter(|(client, _)| client.owner_id() == owner_user_id)
        {
            let tenant = client
                .tenant_id()
                .map(|id| id.to_string())
                .unwrap_or_default();
            if let Ok(Some(authority)) = client.get_authority(owner_user_id, &tenant) {
                if let Some(default_chat) = authority
                    .pointer("/document/defaults/chat")
                    .or_else(|| authority.pointer("/document/default_model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(default_chat.to_owned());
                }
                if let Some(offerings) = authority
                    .pointer("/document/offerings")
                    .and_then(Value::as_array)
                {
                    for offering in offerings {
                        if offering.get("identity_state").and_then(Value::as_str)
                            == Some("pending_identity")
                        {
                            continue;
                        }
                        if let Some(model_id) = offering
                            .pointer("/model/model_id")
                            .or_else(|| offering.get("logical_model_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return Some(model_id.to_owned());
                        }
                    }
                }
            }
        }
        std::env::var("TOFU_NATIVE_DEFAULT_MODEL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    fn build_start_request(
        &self,
        owner_user_id: u64,
        body: &Value,
    ) -> Result<(&'static str, StartRequest), TaskExecutionFailure> {
        let default_model = self.resolve_default_model(owner_user_id);
        parse_start_request(owner_user_id, body, default_model.as_deref())
    }

    fn start_and_notify(
        &self,
        owner_user_id: u64,
        body: &Value,
        start: StartRequest,
    ) -> Result<StartReceipt, TaskExecutionFailure> {
        let conversation_id = start.identity.conversation_id.clone();
        let receipt = self.host.start(start).map_err(Self::failure)?;
        if receipt.accepted && !receipt.duplicate {
            if let Some(hub) = &self.push_hub {
                let autocontinue = body
                    .get("swarmAutoContinue")
                    .or_else(|| body.get("swarm_autocontinue"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if autocontinue {
                    deliver_swarm_autocontinue_started(
                        hub,
                        owner_user_id,
                        &conversation_id,
                        &receipt.task_id,
                    );
                }
                if let Some(swarm_id) = body
                    .get("swarmId")
                    .or_else(|| body.get("swarm_id"))
                    .or_else(|| body.get("swarmRunId"))
                    .or_else(|| body.get("swarm_run_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    deliver_swarm_started(hub, owner_user_id, &conversation_id, Some(swarm_id));
                }
            }
        }
        Ok(receipt)
    }
}

fn project_resident_task_row(task_id: &str, remote: &Value) -> Value {
    let kind = remote
        .get("kind")
        .and_then(Value::as_str)
        .or_else(|| remote.pointer("/workUnit/kind").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or("native-turn");
    let status = remote
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("running");
    let created_at = remote
        .get("startedAtMs")
        .or_else(|| remote.get("created_at"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let finished_at = remote
        .get("finishedAtMs")
        .or_else(|| remote.get("finished_at"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut meta = Map::new();
    if let Some(conv_id) = remote
        .get("conversationId")
        .or_else(|| remote.get("conversation_id"))
        .and_then(Value::as_str)
    {
        meta.insert("conversation_id".to_owned(), json!(conv_id));
    }
    if let Some(turn_id) = remote
        .get("turnId")
        .or_else(|| remote.get("turn_id"))
        .and_then(Value::as_str)
    {
        meta.insert("turn_id".to_owned(), json!(turn_id));
    }
    if let Some(attempt_id) = remote
        .get("attemptId")
        .or_else(|| remote.get("attempt_id"))
        .and_then(Value::as_str)
    {
        meta.insert("attempt_id".to_owned(), json!(attempt_id));
    }
    if let Some(aborted) = remote.get("aborted").and_then(Value::as_bool) {
        meta.insert("aborted".to_owned(), json!(aborted));
    }
    if let Some(reason) = remote.get("abortReason").filter(|v| !v.is_null()) {
        meta.insert("abort_reason".to_owned(), reason.clone());
    }
    if let Some(steers) = remote.get("pendingSteers").and_then(Value::as_u64) {
        meta.insert("pending_steers".to_owned(), json!(steers));
    }
    if let Some(work_unit) = remote.get("workUnit").filter(|v| !v.is_null()) {
        meta.insert("work_unit".to_owned(), work_unit.clone());
    }
    meta.insert("source".to_owned(), json!("resident"));
    let mut row = json!({
        "id": task_id,
        "task_id": task_id,
        "kind": kind,
        "status": status,
        "created_at": created_at,
        "finished_at": finished_at,
        "meta": Value::Object(meta),
    });
    if let Some(active) = remote.get("active").and_then(Value::as_bool) {
        row["active"] = json!(active);
    }
    if let Some(settled) = remote.get("settled").and_then(Value::as_bool) {
        row["settled"] = json!(settled);
    }
    row
}

fn is_active_task_row(row: &Value) -> bool {
    if let Some(active) = row.get("active").and_then(Value::as_bool) {
        return active;
    }
    matches!(
        row.get("status").and_then(Value::as_str),
        Some("pending" | "running" | "cancelling" | "waiting_human")
    )
}

fn to_start_request(
    owner_user_id: u64,
    body: &Value,
) -> Result<StartRequest, TaskExecutionFailure> {
    parse_start_request(owner_user_id, body, None).map(|(_, request)| request)
}

fn parse_start_request(
    owner_user_id: u64,
    body: &Value,
    default_model: Option<&str>,
) -> Result<(&'static str, StartRequest), TaskExecutionFailure> {
    let Some(obj) = body.as_object() else {
        return Err(invalid("body", "start payload must be a JSON object"));
    };
    if obj.contains_key("headlessCheckpoint")
        || obj.contains_key(tofu_core_rs::engine::storage_v2::PAID_CONTEXT)
    {
        return Err(invalid(
            "headlessCheckpoint",
            "Only the agent route can admit a headless task.",
        ));
    }
    let kind_raw = match obj.get("kind") {
        None | Some(Value::Null) => "",
        Some(Value::String(text)) => text.trim(),
        Some(_) => return Err(invalid("kind", "`kind` must be a non-empty string")),
    };
    if kind_raw.is_empty() {
        return Err(invalid(
            "kind",
            "`kind` is required and must be a non-empty string",
        ));
    }
    let kind: &'static str = match kind_raw {
        "native-turn" => "native-turn",
        "longform-report" => "longform-report",
        "slides-deck" => "slides-deck",
        "research" => "research",
        "research-action" => "research-action",
        _ => {
            return Err(NativeExecution::unsupported(
                "start",
                &format!(
                    "kind {kind_raw:?} is not a supported native task kind; supported kinds: \
                     ['native-turn', 'longform-report', 'slides-deck', 'research', 'research-action']"
                ),
            ));
        }
    };

    if kind == "native-turn" {
        let field = |name: &str| -> Result<String, TaskExecutionFailure> {
            obj.get(name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    TaskExecutionFailure::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "Invalid execution request",
                        format!("`{name}` is required and must be a non-empty string"),
                    )
                })
        };
        let identity = TaskIdentity {
            owner_user_id,
            task_id: field("taskId")?,
            conversation_id: field("conversationId")?,
            turn_id: field("turnId")?,
            attempt_id: field("attemptId")?,
        };
        let messages = parse_messages(body)?;
        let content = obj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let base_revision = obj.get("baseRevision").and_then(Value::as_u64).unwrap_or(0);
        let fallback_model = obj
            .get("fallbackModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        let auto_turn_retry_max = obj
            .get("autoTurnRetryMax")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(1);
        return Ok((
            kind,
            StartRequest {
                identity,
                model: field("model")?,
                fallback_model,
                auto_turn_retry_max,
                messages,
                content,
                base_revision,
                context: body.clone(),
            },
        ));
    }

    // Standalone deliverable kinds: longform-report, slides-deck, research, research-action.
    let optional_nonempty = |keys: &[&str],
                             field_name: &str,
                             max_chars: usize|
     -> Result<Option<String>, TaskExecutionFailure> {
        for &key in keys {
            if let Some(value) = obj.get(key) {
                if value.is_null() {
                    continue;
                }
                let text = value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        invalid(
                            field_name,
                            &format!("`{field_name}` must be a non-empty string"),
                        )
                    })?;
                if text.chars().count() > max_chars {
                    return Err(invalid(
                        field_name,
                        &format!("`{field_name}` exceeds {max_chars} characters"),
                    ));
                }
                return Ok(Some(text.to_owned()));
            }
        }
        Ok(None)
    };

    let required_input_key = match kind {
        "longform-report" | "slides-deck" => "topic",
        "research" | "research-action" => "direction",
        _ => unreachable!(),
    };
    let primary_input = obj
        .get(required_input_key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            invalid(
                required_input_key,
                &format!(
                    "'{required_input_key}' is required and must be a non-empty string for kind='{kind}'"
                ),
            )
        })?;

    let lang = optional_nonempty(&["lang"], "lang", 64)?;
    let creative_mode = if kind == "slides-deck" {
        match obj.get("creative_mode") {
            None | Some(Value::Null) => Some("director".to_owned()),
            Some(Value::String(mode)) => {
                let norm = mode.trim();
                if matches!(norm, "director" | "standard") {
                    Some(norm.to_owned())
                } else {
                    return Err(invalid(
                        "creative_mode",
                        "`creative_mode` must be 'director' or 'standard'",
                    ));
                }
            }
            Some(_) => {
                return Err(invalid(
                    "creative_mode",
                    "`creative_mode` must be 'director' or 'standard'",
                ))
            }
        }
    } else {
        None
    };

    let research_action = if kind == "research-action" {
        match obj.get("action") {
            None | Some(Value::Null) => Some("experiment".to_owned()),
            Some(Value::String(action)) => {
                let norm = action.trim();
                if matches!(
                    norm,
                    "experiment" | "analyze" | "manuscript" | "compile" | "publish"
                ) {
                    Some(norm.to_owned())
                } else {
                    return Err(invalid(
                        "action",
                        "`action` must be one of 'experiment', 'analyze', 'manuscript', 'compile', or 'publish'",
                    ));
                }
            }
            Some(_) => {
                return Err(invalid(
                    "action",
                    "`action` must be a valid research-action string",
                ))
            }
        }
    } else {
        None
    };

    if matches!(kind, "research" | "research-action") {
        if let Some(budget) = obj.get("logical_budget").filter(|v| !v.is_null()) {
            let Some(budget_obj) = budget.as_object() else {
                return Err(invalid(
                    "logical_budget",
                    "`logical_budget` must be an object with optional non-negative integer fields `token_budget` and `dispatch_budget`",
                ));
            };
            for (k, v) in budget_obj {
                if !matches!(k.as_str(), "token_budget" | "dispatch_budget") {
                    return Err(invalid(
                        "logical_budget",
                        &format!("unexpected field `{k}` in `logical_budget`"),
                    ));
                }
                if v.as_u64().is_none() {
                    return Err(invalid(
                        "logical_budget",
                        &format!("`logical_budget.{k}` must be a non-negative integer"),
                    ));
                }
            }
        }
        if let Some(confirm) = obj.get("confirm_external_writes").filter(|v| !v.is_null()) {
            if !confirm.is_boolean() {
                return Err(invalid(
                    "confirm_external_writes",
                    "`confirm_external_writes` must be a boolean",
                ));
            }
        }
    }
    if kind == "research-action" {
        if let Some(rev) = obj.get("expected_revision").filter(|v| !v.is_null()) {
            if rev.as_u64().is_none() {
                return Err(invalid(
                    "expected_revision",
                    "`expected_revision` must be a non-negative integer",
                ));
            }
        }
    }

    let generated_suffix = uuid::Uuid::new_v4().simple().to_string();
    let task_id = optional_nonempty(&["taskId", "task_id"], "taskId", 256)?
        .unwrap_or_else(|| format!("{kind}-{generated_suffix}"));
    let conversation_id = optional_nonempty(&["conversationId", "conv_id"], "conversationId", 256)?
        .unwrap_or_else(|| format!("conv-{task_id}"));
    let turn_id = optional_nonempty(&["turnId", "turn_id"], "turnId", 256)?
        .unwrap_or_else(|| format!("turn-{task_id}"));
    let attempt_id = optional_nonempty(&["attemptId", "attempt_id"], "attemptId", 128)?
        .unwrap_or_else(|| format!("att-{generated_suffix}"));
    let model = optional_nonempty(&["model"], "model", 256)?
        .or_else(|| default_model.map(str::to_owned))
        .unwrap_or_else(|| "default".to_owned());

    let messages = if obj.contains_key("messages") || obj.contains_key("prompt") {
        parse_messages(body)?
    } else {
        synthesize_deliverable_messages(
            kind,
            &primary_input,
            lang.as_deref(),
            creative_mode.as_deref(),
            research_action.as_deref(),
            obj,
        )
    };
    let content = obj
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let base_revision = obj
        .get("baseRevision")
        .or_else(|| obj.get("expected_revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let fallback_model = optional_nonempty(&["fallbackModel"], "fallbackModel", 256)?;
    let auto_turn_retry_max = obj
        .get("autoTurnRetryMax")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(1);

    let mut context = obj.clone();
    context.insert("kind".to_owned(), json!(kind));
    context.insert("taskKind".to_owned(), json!(kind));
    context.insert("deliverableMode".to_owned(), json!(kind));
    if let Some(mode) = &creative_mode {
        context.insert("creative_mode".to_owned(), json!(mode));
    }
    if let Some(action) = &research_action {
        context.insert("action".to_owned(), json!(action));
    }

    Ok((
        kind,
        StartRequest {
            identity: TaskIdentity {
                owner_user_id,
                task_id,
                conversation_id,
                turn_id,
                attempt_id,
            },
            model,
            fallback_model,
            auto_turn_retry_max,
            messages,
            content,
            base_revision,
            context: Value::Object(context),
        },
    ))
}

fn synthesize_deliverable_messages(
    kind: &str,
    primary_input: &str,
    lang: Option<&str>,
    creative_mode: Option<&str>,
    research_action: Option<&str>,
    obj: &Map<String, Value>,
) -> Vec<Message> {
    let lang_hint = lang
        .map(|l| format!(" Write in language `{l}`."))
        .unwrap_or_default();
    let (system_prompt, user_prompt) = match kind {
        "longform-report" => (
            format!(
                "You are executing a standalone `longform-report` deliverable task. \
                 Produce a well-structured, comprehensive, evidence-grounded longform report.{lang_hint}"
            ),
            format!("Create a comprehensive longform report on the topic:\n{primary_input}"),
        ),
        "slides-deck" => {
            let mode = creative_mode.unwrap_or("director");
            (
                format!(
                    "You are executing a standalone `slides-deck` deliverable task using \
                     creative_mode=`{mode}`. Plan and author a cohesive presentation deck.{lang_hint}"
                ),
                format!("Create a slides deck on the topic:\n{primary_input}"),
            )
        }
        "research" => {
            let mut constraints = String::new();
            if let Some(budget) = obj.get("logical_budget").filter(|v| v.is_object()) {
                constraints.push_str(&format!(" Respect logical_budget={budget}."));
            }
            if obj.get("confirm_external_writes").and_then(Value::as_bool) == Some(true) {
                constraints.push_str(" External write-class actions are explicitly confirmed.");
            }
            (
                format!(
                    "You are executing a standalone `research` discovery task. Mine literature, \
                     synthesize findings, and produce verifiable research outputs.{lang_hint}{constraints}"
                ),
                format!("Advance research on the direction:\n{primary_input}"),
            )
        }
        "research-action" => {
            let action = research_action.unwrap_or("experiment");
            let mut constraints = String::new();
            if let Some(rev) = obj.get("expected_revision").and_then(Value::as_u64) {
                constraints.push_str(&format!(" Expected workspace revision: {rev}."));
            }
            if let Some(budget) = obj.get("logical_budget").filter(|v| v.is_object()) {
                constraints.push_str(&format!(" Respect logical_budget={budget}."));
            }
            if obj.get("confirm_external_writes").and_then(Value::as_bool) == Some(true) {
                constraints.push_str(" External write-class actions are explicitly confirmed.");
            }
            (
                format!(
                    "You are executing a standalone `research-action` task for action=`{action}`.{lang_hint}{constraints}"
                ),
                format!(
                    "Execute research action `{action}` for direction:\n{primary_input}"
                ),
            )
        }
        _ => (
            format!("Execute task kind `{kind}`.{lang_hint}"),
            primary_input.to_owned(),
        ),
    };
    vec![
        Message::text(Role::System, system_prompt),
        Message::text(Role::User, user_prompt),
    ]
}

fn parse_messages(body: &Value) -> Result<Vec<Message>, TaskExecutionFailure> {
    let Some(raw) = body.get("messages") else {
        if let Some(prompt) = body
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !prompt.trim().is_empty())
        {
            return Ok(vec![Message::text(Role::User, prompt.trim())]);
        }
        return Err(invalid(
            "messages",
            "`messages` is required (or a non-empty `prompt`)",
        ));
    };
    let rows = raw
        .as_array()
        .ok_or_else(|| invalid("messages", "`messages` must be an array of message objects"))?;
    let mut messages = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let object = row
            .as_object()
            .ok_or_else(|| invalid("messages", &format!("message {index} must be an object")))?;
        let role = match object.get("role").and_then(Value::as_str) {
            Some("system") => Role::System,
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            Some("tool") => Role::Tool,
            _ => {
                return Err(invalid(
                    "messages",
                    &format!("message {index} needs role system|user|assistant|tool"),
                ))
            }
        };
        let content = match object.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.as_str())
                })
                .collect::<Vec<_>>()
                .join(""),
            Some(Value::Null) | None => String::new(),
            Some(_) => {
                return Err(invalid(
                    "messages",
                    &format!("message {index} content must be a string or text array"),
                ))
            }
        };
        let tool_calls = match object.get("tool_calls") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(calls)) => calls
                .iter()
                .map(|call| {
                    let call = call.as_object().ok_or_else(|| {
                        invalid(
                            "messages",
                            &format!("message {index} tool call must be an object"),
                        )
                    })?;
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid("messages", "tool call requires `id`"))?;
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid("messages", "tool call requires `name`"))?;
                    let arguments = match call.get("arguments") {
                        Some(Value::String(text)) => text.clone(),
                        Some(value) => value.to_string(),
                        None => "{}".to_owned(),
                    };
                    Ok(ToolCall {
                        id: id.to_owned(),
                        name: name.to_owned(),
                        arguments,
                    })
                })
                .collect::<Result<Vec<_>, TaskExecutionFailure>>()?,
            Some(_) => {
                return Err(invalid(
                    "messages",
                    &format!("message {index} tool_calls must be an array"),
                ))
            }
        };
        let tool_call_id = object
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reasoning_blocks = match object.get("reasoning_blocks") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .map(|block| {
                    let block = block.as_object().ok_or_else(|| {
                        invalid(
                            "messages",
                            &format!("message {index} reasoning block must be an object"),
                        )
                    })?;
                    Ok(ReasoningBlock {
                        text: block.get("text").and_then(Value::as_str).map(str::to_owned),
                        signature: block
                            .get("signature")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        redacted_data: block
                            .get("redacted_data")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        provider_hint: block
                            .get("provider_hint")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    })
                })
                .collect::<Result<Vec<_>, TaskExecutionFailure>>()?,
            Some(_) => {
                return Err(invalid(
                    "messages",
                    &format!("message {index} reasoning_blocks must be an array"),
                ))
            }
        };
        let cache_breakpoint = object
            .get("cache_breakpoint")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_meta = object
            .get("is_meta")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut message = Message::text(role, content);
        message.tool_calls = tool_calls;
        message.tool_call_id = tool_call_id;
        message.reasoning_blocks = reasoning_blocks;
        message.cache_breakpoint = cache_breakpoint;
        message.is_meta = is_meta;
        messages.push(message);
    }
    Ok(messages)
}

fn utc_iso_now() -> String {
    let secs = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

fn parse_personal_timer_verdict(raw: &str) -> (bool, String) {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim().strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let parsed = serde_json::from_str::<Value>(candidate).ok().or_else(|| {
        let start = candidate.find('{')?;
        let end = candidate.rfind('}')?;
        (end > start)
            .then(|| serde_json::from_str::<Value>(&candidate[start..=end]).ok())
            .flatten()
    });
    if let Some(obj) = parsed.as_ref().and_then(Value::as_object) {
        let ready = obj.get("ready").and_then(Value::as_bool).unwrap_or(false);
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if ready {
                "Condition met"
            } else {
                "Condition not yet met"
            })
            .chars()
            .take(500)
            .collect();
        return (ready, reason);
    }
    (false, "Model returned an unparseable timer verdict".into())
}

fn check_unbilled_personal_timer(
    storage: &Arc<tofu_storage_client::StorageV2Client>,
    config_dir: &std::path::Path,
    request: tofu_front_host::routes::execution::PaidTimerCheckRequest,
    transport: Arc<dyn StreamingTransportPort>,
) -> Result<Value, TaskExecutionFailure> {
    use tofu_core_rs::engine::{
        cancel::CancelToken,
        provider_routing::{RouteLookup, StorageProviderResolver},
        types::{Message as CoreMessage, ProviderOutcome, Role as CoreRole},
    };
    use tofu_front_host::routes::execution::timer_contract::EVALUATION_WORKER_LEASE_MS;

    let unavailable = || {
        TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timer_readiness_unavailable",
            "Timer readiness unavailable",
            "The configured model cannot complete a readiness check.",
        )
    };
    if request.owner != storage.owner_id() {
        return Err(unavailable());
    }
    let current = storage
        .query(
            "timer.get",
            json!({"timer_id": request.timer, "user_id": request.owner}).as_object(),
            None,
            None,
        )
        .map_err(|_| unavailable())?;
    if current.is_null() {
        return Ok(json!({"outcome": "missing"}));
    }
    if current["status"] != "active" {
        return Ok(json!({
            "outcome": "inactive",
            "status": current["status"],
        }));
    }
    if current["poll_count"].as_i64() != Some(request.poll_count) {
        return Ok(json!({
            "outcome": "stale_poll",
            "poll_count": current["poll_count"],
        }));
    }

    let mut lookup = RouteLookup::for_model(request.owner, &request.model);
    lookup.tenant_id = request.tenant;
    lookup.preferred_provider_id = request.preferred_provider;
    lookup.offering_id = request.offering;
    let route =
        StorageProviderResolver::for_storage_client(Arc::clone(storage), config_dir.to_path_buf())
            .resolve(&lookup)
            .map_err(|_| unavailable())?;
    let route_model = route.logical_model_id.clone();
    let redactor = route.credential_redactor();
    let output = route.max_output_tokens.unwrap_or(1024).clamp(64, 1024);
    let messages = vec![
        CoreMessage::text(
            CoreRole::System,
            "Evaluate the readiness check and reply only with JSON containing a boolean ready and a short string reason. Use only the supplied check instruction. A missing or uncertain condition is not ready.",
        ),
        CoreMessage::text(CoreRole::User, request.instruction.as_str()),
    ];
    let cancel = CancelToken::new();
    let timeout = tokio::runtime::Handle::try_current().ok().map(|handle| {
        let cancel = cancel.clone();
        handle.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(EVALUATION_WORKER_LEASE_MS)).await;
            cancel.cancel("timer evaluation lease elapsed");
        })
    });
    let request_id = format!(
        "timer-personal-check:{}:{}:{}",
        request.owner, request.poll_count, request.timer
    );
    let (outcome, entered) = crate::metered_text::invoke(
        route,
        output,
        transport,
        "timer_check",
        request_id,
        messages,
        &cancel,
    );
    if let Some(handle) = timeout {
        handle.abort();
    }
    let (true, ProviderOutcome::Completed { text, usage, .. }) = (entered, outcome) else {
        return Err(unavailable());
    };
    let redacted_text = redactor.redact(&text);
    let (ready, reason) = parse_personal_timer_verdict(&redacted_text);
    let next_poll = request.poll_count.saturating_add(1);
    let decision = if ready { "ready" } else { "wait" };
    let poll_time = utc_iso_now();
    let poll_id = format!("personal.{}.p{next_poll}", request.timer);
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tokens_used = input_tokens
        .saturating_add(output_tokens)
        .min(i64::MAX as u64) as i64;
    storage
        .command(
            "timer.poll.commit",
            json!({
                "timer_id": request.timer,
                "user_id": request.owner,
                "poll_id": poll_id,
                "poll_time": poll_time,
                "decision": decision,
                "reason": reason,
                "check_output": decision,
                "tokens_used": tokens_used,
                "model": route_model,
                "raw_output": redacted_text,
                "tier": "llm",
            })
            .as_object(),
            Some(&format!("timer-personal-poll:{poll_id}")),
            None,
        )
        .map_err(|_| unavailable())?;
    let updated = storage
        .query(
            "timer.get",
            json!({"timer_id": request.timer, "user_id": request.owner}).as_object(),
            None,
            None,
        )
        .ok();
    let outcome = if updated
        .as_ref()
        .is_some_and(|row| row["status"].as_str() == Some("exhausted"))
    {
        "exhausted"
    } else {
        decision
    };
    let final_poll_count = updated
        .as_ref()
        .and_then(|row| row["poll_count"].as_i64())
        .unwrap_or(next_poll);
    Ok(json!({
        "outcome": outcome,
        "poll_count": final_poll_count,
        "reason": reason,
    }))
}

fn invalid(field: &str, detail: &str) -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid execution request",
        format!("`{field}`: {detail}"),
    )
}

#[cfg(all(test, unix))]
mod headless_test;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_host::{
        CancelToken, EventSink, HostError, NativeExecutionHost, SessionLauncher, SessionReport,
        StartRequest, TaskControl,
    };
    use std::sync::Arc;

    async fn wait_paper_task(
        routes: &tofu_front_host::routes::NativeRoutes,
        principal: &tofu_front_host::auth::AuthContext,
        task_id: &str,
    ) -> Value {
        use http::header::CONTENT_TYPE;
        use http::{HeaderMap, Method};
        use http_body_util::BodyExt;
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            http::header::HeaderValue::from_static("application/json"),
        );
        // This canary launches the installed compiler and waits for durable
        // settlement, including a cold toolchain and filesystem reads.
        let settlements = routes.paper_build_settlements();
        loop {
            // Register before reading so a settlement between the read and the
            // await still leaves the notification permit available.
            let notified = settlements.notified();
            let response = routes
                .handle(
                    &Method::GET,
                    &format!("/api/v4/paper/builds/tasks/{task_id}"),
                    None,
                    &headers,
                    bytes::Bytes::new(),
                    Some(principal),
                    "paper-task-status",
                )
                .await
                .expect("status route must be handled");
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, http::StatusCode::OK, "paper task {task_id}: {body}");
            if matches!(
                body["data"]["status"].as_str(),
                Some("done" | "error" | "aborted")
            ) {
                return body["data"].clone();
            }
            // The durable record is the deadline-free settlement signal; this
            // guard only keeps a broken worker from hanging the test binary.
            if tokio::time::timeout(std::time::Duration::from_secs(300), notified)
                .await
                .is_err()
            {
                panic!("paper task {task_id} produced no settlement signal: {body}");
            }
        }
    }

    struct RejectingLauncher;

    impl SessionLauncher for RejectingLauncher {
        fn launch(
            &self,
            _task: &StartRequest,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            Err(HostError::LaunchFailed {
                detail: "test launcher".to_owned(),
            })
        }
    }

    fn execution() -> NativeExecution {
        let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
        NativeExecution::new(host)
    }

    #[tokio::test]
    async fn admin_can_cancel_then_remove_only_their_settled_task() {
        use std::time::Duration;
        use tofu_front_host::auth::AuthContext;
        use tofu_front_host::routes::NativeRoutes;

        struct CancellableLauncher;
        impl SessionLauncher for CancellableLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "aborted",
                    terminal_committed: true,
                    finish_reason: Some("aborted".to_owned()),
                    content: String::new(),
                    error_kind: None,
                    error_detail: None,
                    requests: 0,
                    tools: Vec::new(),
                    published_events: 0,
                })
            }
        }

        let host = Arc::new(NativeExecutionHost::new(Arc::new(CancellableLauncher)));
        let execution = Arc::new(NativeExecution::new(Arc::clone(&host)));
        execution
            .start_task(
                7,
                &json!({
                    "kind": "native-turn",
                    "taskId": "remove-me",
                    "conversationId": "conv-7",
                    "turnId": "turn-7",
                    "attemptId": "attempt-7",
                    "model": "test-model",
                    "messages": [{"role": "user", "content": "hello"}]
                }),
            )
            .unwrap();
        let routes = NativeRoutes::with_store(Arc::new(crate::storage::UnconfiguredStorage))
            .with_task_execution(execution);
        let delete = |owner, scope| {
            let routes = Arc::clone(&routes);
            async move {
                let principal = AuthContext {
                    key_id: "admin-test".into(),
                    name: "admin-test".into(),
                    scopes: [scope].into_iter().map(str::to_owned).collect(),
                    rate_limit_rpm: 0,
                    rate_limit_tpd: 0,
                    via_open_mode: false,
                    owner_user_id: Some(owner),
                    account_user_id: String::new(),
                    tenant_id: None,
                }
                .validate()
                .unwrap();
                routes
                    .handle(
                        &Method::DELETE,
                        "/api/v4/tasks/remove-me",
                        None,
                        &http::HeaderMap::new(),
                        Default::default(),
                        Some(&principal),
                        "remove-request",
                    )
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(delete(8, "admin").await, StatusCode::NOT_FOUND);
        assert_eq!(delete(7, "tasks").await, StatusCode::FORBIDDEN);
        assert_eq!(delete(7, "admin").await, StatusCode::CONFLICT);
        let report = crate::execution_host::wait_for_terminal(
            host.as_ref(),
            7,
            "remove-me",
            Duration::from_secs(5),
        )
        .unwrap()
        .unwrap();
        assert_eq!(report.terminal, "aborted");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = delete(7, "admin").await;
                if status == StatusCode::OK {
                    break;
                }
                assert_eq!(status, StatusCode::CONFLICT);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            host.status(7, "remove-me"),
            Err(HostError::TaskNotFound { .. })
        ));
        assert_eq!(delete(7, "admin").await, StatusCode::NOT_FOUND);
    }

    #[test]
    fn capability_and_preflight_admit_only_native_start_and_abort() {
        let execution = execution();
        let capability = execution.capability();
        assert!(capability.available);
        assert_eq!(capability.owner.as_str(), "native-core");

        for path in [
            "/api/v4/tasks/start",
            "/api/v4/tasks/task-1/abort",
            "/api/v4/chat/abort/task-1",
        ] {
            execution
                .preflight(&ExecutionRequest {
                    method: Method::POST,
                    path: path.to_owned(),
                    owner_user_id: None,
                    body: None,
                })
                .unwrap_or_else(|error| panic!("{path} refused: {error}"));
        }
        let unsupported = execution
            .preflight(&ExecutionRequest {
                method: Method::POST,
                path: "/api/v4/tasks/t1/tool_result".to_owned(),
                owner_user_id: None,
                body: None,
            })
            .unwrap_err();
        assert_eq!(unsupported.code(), "execution_operation_unsupported");
        assert_eq!(unsupported.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[test]
    fn the_gate_admits_native_start_and_returns_typed_unsupported_instead_of_503() {
        use tofu_front_host::RequestGate;
        let execution = Arc::new(execution());
        let gate = crate::execution::ExecutionGate::new(execution);
        assert!(gate.refuse(&Method::POST, "/api/v4/tasks/start").is_none());
        assert!(gate
            .refuse(&Method::POST, "/api/v4/tasks/t/abort")
            .is_none());
        assert!(gate.refuse(&Method::POST, "/api/v4/chat/abort/t").is_none());
        let refusal = gate
            .refuse(&Method::POST, "/api/v4/tasks/t/tool_result")
            .expect("tool_result is not native");
        assert_eq!(refusal.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(refusal.code, "execution_operation_unsupported");
        assert!(!refusal.detail.contains("execution_host_unavailable"));
    }

    #[tokio::test]
    async fn human_response_route_delivers_only_the_authenticated_owners_reply() {
        use http::{header::CONTENT_TYPE, HeaderMap};
        use std::time::Duration;
        use tofu_front_host::auth::AuthContext;
        use tofu_front_host::routes::NativeRoutes;

        fn principal(owner: i64) -> AuthContext {
            AuthContext {
                key_id: format!("k-{owner}"),
                name: format!("owner-{owner}"),
                scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(owner),
                account_user_id: String::new(),
                tenant_id: None,
            }
            .validate()
            .unwrap()
        }

        let gates = PendingHumanGateRegistry::new();
        let waiter = gates
            .open_gate(7, "question-1", &CancelToken::new())
            .unwrap();
        let execution = Arc::new(execution().with_human_gates(gates));
        let routes = NativeRoutes::with_store(Arc::new(crate::storage::UnconfiguredStorage))
            .with_task_execution(execution);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        let request = br#"{"guidanceId":"question-1","response":" Keep the spaces. "}"#;
        let owner = principal(7);
        let foreign = principal(8);
        for (principal, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(&foreign), StatusCode::NOT_FOUND),
            (Some(&owner), StatusCode::OK),
            (Some(&owner), StatusCode::NOT_FOUND),
        ] {
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/v4/chat/human-response",
                    None,
                    &headers,
                    request.as_slice().into(),
                    principal,
                    "guidance-test",
                )
                .await
                .expect("native guidance route");
            assert_eq!(response.status(), expected);
        }
        assert_eq!(
            waiter.wait_timeout(Duration::ZERO).as_deref(),
            Some(" Keep the spaces. ")
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn native_stdin_route_resumes_the_command_and_model() {
        use crate::execution_host::{
            CoreSessionLauncher, EnginePortsFactory, NativeEngineConfig, NativeEnginePortsFactory,
        };
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;
        use tofu_front_host::{auth::AuthContext, routes::NativeRoutes};

        struct Capture(mpsc::Sender<Value>);
        impl EventSink for Capture {
            fn publish(&self, event: &Value) {
                let _ = self.0.send(event.clone());
            }
        }
        let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base_url = format!("http://{}/v1", provider.local_addr().unwrap());
        let (model, seen_by_model) = mpsc::channel();
        let service = std::thread::spawn(move || {
            for response in [
                json!({"choices":[{"delta":{"tool_calls":[{
                    "index":0, "id":"read-1", "type":"function", "function":{
                        "name":"run_command",
                        "arguments": json!({
                            "command":"printf 'input: '; IFS= read -r line; printf '[%s]\n' \"$line\"",
                            "timeout_secs": 10,
                        }).to_string()
                    }
                }]},"finish_reason":"tool_calls"}]}),
                json!({"choices":[{"delta":{"content":"command finished"},"finish_reason":"stop"}]}),
            ] {
                let (mut stream, _) = provider.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((header, value)) = line.split_once(':') {
                        if header.eq_ignore_ascii_case("Content-Length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                model
                    .send(serde_json::from_slice::<Value>(&body).unwrap())
                    .unwrap();
                let body = format!("data: {response}\n\ndata: [DONE]\n\n");
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let factory = Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: std::env::temp_dir(),
            default_provider_base_url: Some(base_url),
            default_provider_api_key: Some("test-key".into()),
            default_protocol: Some("openai".into()),
            ..Default::default()
        }));
        let commands = Arc::clone(factory.command_registry().unwrap());
        let (events, observed) = mpsc::channel();
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(CoreSessionLauncher::new(factory)),
            Arc::new(Capture(events)),
        ));
        let execution =
            Arc::new(NativeExecution::new(Arc::clone(&host)).with_command_registry(commands));
        let routes = NativeRoutes::with_store(Arc::new(crate::storage::UnconfiguredStorage))
            .with_task_execution(execution.clone());
        let owner = AuthContext {
            key_id: "k-7".into(),
            name: "test owner".into(),
            scopes: ["chat"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap();

        let task = json!({
            "kind":"native-turn", "taskId":"t-stdin", "conversationId":"c-stdin",
            "turnId":"turn-stdin", "attemptId":"attempt-stdin", "prompt":"Read my command input",
            "model":"gpt-4.1",
        });
        execution.start_task(7, &task).unwrap();
        let timeout = Duration::from_secs(5);
        let deadline = std::time::Instant::now() + timeout;
        let stdin_id = loop {
            let event = observed
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if event["type"] == "stdin_request" {
                assert_eq!(event["toolCallId"], "read-1");
                assert_eq!(event["roundNum"], 1);
                break event["stdinId"].as_str().unwrap().to_owned();
            }
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        let response = routes
            .handle(
                &Method::POST,
                "/api/v4/chat/stdin-response",
                None,
                &headers,
                json!({"stdinId":stdin_id,"input":"  native pipe  "})
                    .to_string()
                    .into(),
                Some(&owner),
                "stdin-test",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        seen_by_model.recv_timeout(timeout).unwrap();
        let resumed = seen_by_model.recv_timeout(timeout).unwrap();
        assert!(resumed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("[  native pipe  ]"))
            }));
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let event = observed
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if event["type"] == "done" {
                break;
            }
        }
        service.join().unwrap();
        host.shutdown("test completed");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn split_control_is_used_only_after_a_local_miss() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let root = std::env::temp_dir().join(format!("tofu-split-stdin-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let state = root.join("execution-service.json");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let pid = std::process::id();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let (_, tail) = stat.rsplit_once(')').unwrap();
        let start: u64 = tail.split_whitespace().nth(19).unwrap().parse().unwrap();
        let format = "tofu.execution-command-control/v1";
        let record = json!({
            "format": "tofu.execution-service/v1", "state": "ready", "serviceId": "split",
            "pid": pid, "processStartTime": start,
            "commandControl": {"format":format,"serviceId":"split","token":"test-control-token","host":"127.0.0.1","port":addr.port()}
        });
        std::fs::write(&state, record.to_string()).unwrap();
        let peer = std::thread::spawn(move || {
            for (method, id, owner, params, result) in [
                (
                    "channel_outbox_wake",
                    "",
                    7,
                    json!({}),
                    json!({"woken":true}),
                ),
                (
                    "guidance_answer",
                    "remote-guidance",
                    7,
                    json!({"response":" answer "}),
                    json!({"resolved":true}),
                ),
                (
                    "stdin_response",
                    "remote-input",
                    7,
                    json!({"input":" line "}),
                    json!({"resolved":true}),
                ),
                (
                    "stdin_response",
                    "remote-eof",
                    7,
                    json!({"input":null}),
                    json!({"resolved":true}),
                ),
                (
                    "stdin_response",
                    "remote-input",
                    9,
                    json!({"input":"foreign"}),
                    Value::Null,
                ),
                (
                    "interrupt",
                    "resident-task",
                    7,
                    json!({}),
                    json!({"interrupted":true,"pid":42}),
                ),
                (
                    "background",
                    "resident-task",
                    7,
                    json!({"round_num":2,"tool_call_id":"cmd"}),
                    json!({"backgrounded":true,"commandId":"bg-42"}),
                ),
                (
                    "stdin_response",
                    "uncertain",
                    7,
                    json!({"input":null}),
                    json!({"resolved":false}),
                ),
                (
                    "client_tool_result",
                    "resident-task",
                    9,
                    json!({"call_id":"ctool","content":"foreign","is_error":false}),
                    Value::Null,
                ),
                (
                    "client_tool_result",
                    "resident-task",
                    7,
                    json!({"call_id":"ctool","content":"client reply","is_error":false}),
                    json!({"resolved":true}),
                ),
                (
                    "swarm_agent_stop",
                    "swarm-exact",
                    9,
                    json!({"agent_id":"member"}),
                    Value::Null,
                ),
                (
                    "swarm_agent_stop",
                    "swarm-exact",
                    7,
                    json!({"agent_id":"member"}),
                    json!({"stopped":true,"status":"stopped"}),
                ),
                (
                    "swarm_agent_stop",
                    "swarm-exact",
                    7,
                    json!({"agent_id":"member"}),
                    json!({"stopped":false,"reason":"not_running","status":"stopped"}),
                ),
                (
                    "swarm_abort",
                    "parent-task",
                    7,
                    json!({}),
                    json!({"aborted":true}),
                ),
                (
                    "swarm_abort",
                    "parent-task",
                    7,
                    json!({}),
                    json!({"aborted":false}),
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut header = [0; 4];
                stream.read_exact(&mut header).unwrap();
                let mut body = vec![0; u32::from_be_bytes(header) as usize];
                stream.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["method"], method);
                assert_eq!(request["taskId"], id);
                assert_eq!(request["ownerId"], owner);
                assert_eq!(request["params"], params);
                assert_eq!(request["token"], "test-control-token");
                let body = json!({"format":format,"requestId":request["requestId"],"result":result,"error":null}).to_string();
                stream
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(body.as_bytes()).unwrap();
            }
        });
        let gates = PendingHumanGateRegistry::new();
        let waiter = gates
            .open_gate(7, "local-guidance", &CancelToken::new())
            .unwrap();
        let execution = execution()
            .with_command_registry(ActiveTurnRegistry::new())
            .with_human_gates(gates)
            .with_resident_control(state.clone());
        assert_eq!(
            execution
                .answer_guidance(7, "local-guidance", "local")
                .unwrap(),
            json!({"guidanceId":"local-guidance"})
        );
        assert_eq!(
            waiter.wait_timeout(std::time::Duration::ZERO).as_deref(),
            Some("local")
        );
        assert!(execution.wake_channel_outbox(7));
        assert_eq!(
            execution
                .answer_guidance(7, "remote-guidance", " answer ")
                .unwrap(),
            json!({"guidanceId":"remote-guidance"})
        );
        assert_eq!(
            execution
                .send_stdin(7, "remote-input", Some(" line "))
                .unwrap(),
            json!({"stdinId":"remote-input"})
        );
        assert!(execution.send_stdin(7, "remote-eof", None).is_ok());
        assert_eq!(
            execution
                .send_stdin(9, "remote-input", Some("foreign"))
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            execution.interrupt_command(7, "resident-task").unwrap()["pid"],
            42
        );
        assert_eq!(
            execution
                .background_command(7, "resident-task", 2, "cmd")
                .unwrap()["commandId"],
            "bg-42"
        );
        assert_eq!(
            execution
                .send_stdin(7, "uncertain", None)
                .unwrap_err()
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let execution = Arc::new(execution);
        let routes = tofu_front_host::routes::NativeRoutes::with_store(Arc::new(
            crate::storage::UnconfiguredStorage,
        ))
        .with_task_execution(execution.clone());
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        for (owner, content, expected) in [
            (9, "foreign", StatusCode::NOT_FOUND),
            (7, "client reply", StatusCode::OK),
        ] {
            let principal = tofu_front_host::auth::AuthContext {
                key_id: format!("k-{owner}"),
                name: "client tool".into(),
                scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(owner),
                account_user_id: String::new(),
                tenant_id: None,
            }
            .validate()
            .unwrap();
            let body = json!({"call_id": "ctool", "content": content}).to_string();
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/v4/tasks/resident-task/tool_result",
                    None,
                    &headers,
                    body.into_bytes().into(),
                    Some(&principal),
                    "tool-result-test",
                )
                .await
                .expect("native client tool result route");
            assert_eq!(response.status(), expected);
        }
        let stop_path = "/api/v4/swarm/runs/swarm-exact/agents/member/stop";
        let public_abort_path = "/api/v4/agents/swarm/abort/parent-task";
        for (path, owner, tenant, scope, expected) in [
            (stop_path, 7, None, "chat", StatusCode::FORBIDDEN),
            (
                stop_path,
                7,
                Some("19"),
                "agents:swarm",
                StatusCode::NOT_FOUND,
            ),
            (stop_path, 9, None, "agents:swarm", StatusCode::NOT_FOUND),
            (stop_path, 7, None, "agents:swarm", StatusCode::OK),
            (stop_path, 7, None, "agents:swarm", StatusCode::CONFLICT),
            (public_abort_path, 7, None, "agents:swarm", StatusCode::OK),
            (
                "/api/v4/swarm/abort/parent-task",
                7,
                None,
                "agents:swarm",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let principal = tofu_front_host::auth::AuthContext {
                key_id: format!("k-{owner}"),
                name: "swarm control".into(),
                scopes: [scope].into_iter().map(str::to_owned).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(owner),
                account_user_id: String::new(),
                tenant_id: tenant.map(str::to_owned),
            }
            .validate()
            .unwrap();
            let response = routes
                .handle(
                    &Method::POST,
                    path,
                    None,
                    &headers,
                    Default::default(),
                    Some(&principal),
                    "swarm-test",
                )
                .await
                .expect("native swarm control");
            assert_eq!(response.status(), expected, "{path}");
        }

        peer.join().unwrap();

        let mut stale = record;
        stale["processStartTime"] = json!(start + 1);
        std::fs::write(&state, stale.to_string()).unwrap();
        assert!(ControlEndpoint::from_current_service_state(&state)
            .unwrap_err()
            .contains("no longer current"));
        assert_eq!(
            execution
                .send_stdin(7, "uncertain", None)
                .unwrap_err()
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_python_task_kind_is_a_typed_unsupported_start() {
        let execution = execution();
        let failure = execution
            .start_task(
                7,
                &json!({"kind": "retired-python-task", "topic": "a topic"}),
            )
            .unwrap_err();
        assert_eq!(failure.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(failure.code, "execution_operation_unsupported");
        assert!(failure.detail.contains("not a supported native task kind"));

        let missing_kind = execution.start_task(7, &json!({})).unwrap_err();
        assert_eq!(missing_kind.status, StatusCode::BAD_REQUEST);
        assert_eq!(missing_kind.code, "invalid_request");
    }

    #[test]
    fn native_start_requires_identity_and_messages() {
        let execution = execution();
        let failure = execution
            .start_task(7, &json!({"kind": "native-turn"}))
            .unwrap_err();
        assert_eq!(failure.status, StatusCode::BAD_REQUEST);
        assert!(failure.detail.contains("taskId"));
        let failure = execution
            .start_task(
                7,
                &json!({
                    "kind": "native-turn",
                    "taskId": "t",
                    "conversationId": "c",
                    "turnId": "turn",
                    "attemptId": "a",
                    "model": "m"
                }),
            )
            .unwrap_err();
        assert_eq!(failure.status, StatusCode::BAD_REQUEST);
        assert!(failure.detail.contains("messages"));
    }

    #[test]
    fn abort_of_an_unknown_or_foreign_task_is_not_found() {
        let execution = execution();
        let failure = execution.abort_task(7, "missing").unwrap_err();
        assert_eq!(failure.status, StatusCode::NOT_FOUND);
        let failure = execution.abort_task(0, "missing").unwrap_err();
        assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn native_message_ingress_keeps_reasoning_metadata() {
        let input = json!({"messages":[{"role":"assistant","content":"hello", "reasoning_blocks":[{"signature":"must-survive"}]}]});
        let messages = parse_messages(&input).unwrap();
        assert_eq!(
            messages[0].reasoning_blocks[0].signature.as_deref(),
            Some("must-survive")
        );
    }

    #[test]
    fn native_start_body_parses_roles_tool_calls_and_context() {
        let request = to_start_request(
            7,
            &json!({
                "kind": "native-turn",
                "taskId": "task",
                "conversationId": "conv",
                "turnId": "turn",
                "attemptId": "attempt",
                "model": "model",
                "provider": {"baseUrl": "http://127.0.0.1:9/v1"},
                "messages": [
                    {"role": "system", "content": "rules"},
                    {"role": "user", "content": "go"},
                    {"role": "assistant", "content": "", "tool_calls": [
                        {"id": "c1", "name": "probe", "arguments": {"a": 1}}
                    ]},
                    {"role": "tool", "content": "ok", "tool_call_id": "c1"}
                ]
            }),
        )
        .unwrap();
        assert_eq!(request.identity.owner_user_id, 7);
        assert_eq!(request.messages.len(), 4);
        assert_eq!(request.messages[2].tool_calls[0].arguments, "{\"a\":1}");
        assert_eq!(request.messages[3].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(
            request.context["provider"]["baseUrl"],
            "http://127.0.0.1:9/v1"
        );
    }
    #[tokio::test]
    async fn paper_build_route_retains_receipt_through_resident_control_and_tofudb() {
        use http::header::{HeaderValue, CONTENT_TYPE};
        use http::{HeaderMap, Method, StatusCode};
        use http_body_util::BodyExt;
        use sha2::{Digest, Sha256};
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;
        use tofu_core_rs::engine::resident::{CommandControlServer, ResidentControlHandler};
        use tofu_core_rs::engine::tools::McpHostClient;
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_front_host::auth::AuthContext;
        use tofu_front_host::routes::NativeRoutes;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let root = tempfile::tempdir().unwrap();
        let db_dir = root.path().join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, 7, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let lease_token = "e".repeat(64);
        let sha = format!("{:x}", Sha256::digest(b"pdf"));
        let ready_marker = root.path().join("overleaf-read-started");
        let gate = root.path().join("overleaf-read-blocked");
        let released = root.path().join("overleaf-read-released");
        let script = root.path().join("mock-mcp-host.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
PATH=/bin:/usr/bin
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  project=$(printf '%s' "$line" | sed -n 's/.*"project_id":"\([0-9a-f]*\)".*/\1/p')
  request=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([0-9a-f]*\)".*/\1/p')
  case "$line" in
    *paper_build_bundle*) result="{{\"schema_version\":1,\"owner_user_id\":7,\"project_id\":\"$project\",\"request_id\":\"$request\",\"lease_token\":\"{lease}\",\"remote_build_id\":\"$request\",\"compile_status\":\"success\",\"version_verified\":false,\"source_digest\":null,\"expires_in_seconds\":120,\"main_file\":\"main.tex\",\"artifacts\":[{{\"name\":\"document.pdf\",\"sha256\":\"{sha}\",\"size_bytes\":3}}]}}" ;;
    *paper_read_artifact*)
      if [ -f '{gate}' ]; then
        : > '{ready_marker}'
        IFS= read -r cancellation || exit 0
        case "$cancellation" in
          *'"method":"cancel"'*'"id":"'"$id"'"'*) : > '{cancelled}'; continue ;;
          *) exit 1 ;;
        esac
      fi
      result="{{\"schema_version\":1,\"owner_user_id\":7,\"project_id\":\"$project\",\"request_id\":\"$request\",\"artifact\":\"document.pdf\",\"offset\":0,\"data\":\"cGRm\",\"eof\":true}}" ;;
    *paper_release_build*) : > '{released}'; result='{{"released":true}}' ;;
    *) result='null' ;;
  esac
  printf '{{"id":%s,"result":%s}}\n' "$id" "$result"
done
"#,
                lease = lease_token,
                sha = sha,
                gate = gate.display(),
                ready_marker = ready_marker.display(),
                released = released.display(),
                cancelled = root.path().join("overleaf-read-cancelled").display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
        handler.bind_storage_client(Arc::clone(&client));
        let mcp = McpHostClient::new(script);
        handler.bind_mcp_catalog(Arc::clone(&mcp));
        let control = CommandControlServer::start("paper-route-svc", handler, None).unwrap();
        let endpoint = control.endpoint().clone();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let start = stat.rfind(')').unwrap();
        let ticks: u64 = stat[start + 2..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let state = root.path().join("execution-service.json");
        std::fs::write(
            &state,
            json!({
                "format": "tofu.execution-service/v1",
                "state": "ready",
                "serviceId": endpoint.service_id,
                "pid": std::process::id(),
                "processStartTime": ticks,
                "commandControl": endpoint.to_json(),
            })
            .to_string(),
        )
        .unwrap();

        let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
        let execution = Arc::new(
            NativeExecution::new(host)
                .with_compaction_storage(Some(Arc::clone(&client)), root.path().join("config"))
                .with_resident_control(state),
        );
        let routes = NativeRoutes::with_storage_client(Arc::clone(&client))
            .with_task_execution(Arc::clone(&execution) as Arc<dyn TaskExecutionPort>);
        let principal = AuthContext {
            key_id: "fixture".into(),
            name: "fixture".into(),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "7".into(),
            tenant_id: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let start_build = |subscriber: &'static str| {
            let routes = &routes;
            let headers = &headers;
            let principal = &principal;
            async move {
                let response = routes.handle(
                    &Method::POST,
                    "/api/v4/paper/builds",
                    None,
                    headers,
                    bytes::Bytes::from(json!({
                        "source": "overleaf", "conv_id": "conv-paper", "request_id": subscriber,
                        "subscriber_id": subscriber, "project_id": "a".repeat(24),
                        "mcp_server": "overleaf", "main_file": "main.tex",
                    }).to_string()),
                    Some(principal),
                    "paper-e2e",
                ).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&body).unwrap();
                body["data"]["task_id"].as_str().unwrap().to_owned()
            }
        };
        let task_id = start_build("sub-paper").await;
        let task = wait_paper_task(&routes, &principal, &task_id).await;
        assert_eq!(task["published"], true, "{task}");
        assert_eq!(task["receipt"]["status"], "success", "{task}");
        let document_id = task["document_id"].as_str().unwrap();
        let payload = json!({"user_id": 7, "document_id": document_id})
            .as_object()
            .cloned()
            .unwrap();
        let document = client
            .query("paper.document.get", Some(&payload), None, None)
            .unwrap();
        assert_eq!(document["receipt"]["build_id"], task["build_id"]);
        assert_eq!(document["receipt"]["status"], "success");
        let current_payload = json!({"user_id": 7, "conversation_id": "conv-paper"})
            .as_object()
            .cloned()
            .unwrap();
        let current = client
            .query("paper.document.current", Some(&current_payload), None, None)
            .unwrap();
        assert_eq!(current["receipt"]["build_id"], task["build_id"]);

        std::fs::remove_file(&released).unwrap();
        std::fs::write(&gate, "").unwrap();
        let stopped_id = start_build("sub-detach").await;
        let started = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !ready_marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if started.is_err() {
            mcp.close();
            panic!("the second build never entered its artifact read");
        }
        let detach = routes
            .handle(
                &Method::POST,
                &format!("/api/v4/paper/builds/tasks/{stopped_id}/detach"),
                None,
                &headers,
                bytes::Bytes::from_static(br#"{"subscriber_id":"sub-detach"}"#),
                Some(&principal),
                "paper-e2e-detach",
            )
            .await;
        let cancelled = root.path().join("overleaf-read-cancelled");
        let stopped_transfer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !cancelled.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if stopped_transfer.is_err() {
            mcp.close();
            panic!("detachment did not cancel the exact pending artifact read");
        }
        let detach = detach.unwrap();
        assert_eq!(detach.status(), StatusCode::OK);
        let detached: Value =
            serde_json::from_slice(&detach.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(detached["data"]["detached"], true);
        let stopped = wait_paper_task(&routes, &principal, &stopped_id).await;
        assert_eq!(stopped["status"], "aborted", "{stopped}");
        assert!(stopped["receipt"].is_null(), "{stopped}");
        assert!(
            released.exists(),
            "the resident must release the verified exporter lease"
        );
        let retained = client
            .query("paper.document.get", Some(&payload), None, None)
            .unwrap();
        assert_eq!(retained["receipt"]["build_id"], task["build_id"]);

        control.close();
        drop(client);
        drop(mcp);
        drop(lease);
        worker.join().unwrap();
    }

    #[tokio::test]
    async fn local_paper_build_route_compiles_and_retains_through_tofudb() {
        use http::header::{HeaderValue, CONTENT_TYPE};
        use http::{HeaderMap, Method, StatusCode};
        use http_body_util::BodyExt;
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_front_host::auth::AuthContext;
        use tofu_front_host::routes::NativeRoutes;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("paper");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("main.tex"),
            "\\documentclass{article}\n\\begin{document}\nHello local paper.\n\\end{document}\n",
        )
        .unwrap();
        let db_dir = root.path().join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, 7, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
            .command(
                "conversation.create",
                Some(
                    &json!({
                        "conv_id": "conv-local",
                        "user_id": 7,
                        "settings": {"projectPath": project.to_string_lossy()},
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
                Some("seed-local-conversation"),
                None,
            )
            .unwrap();

        let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
        let execution = Arc::new(
            NativeExecution::new(host)
                .with_compaction_storage(Some(Arc::clone(&client)), root.path().join("config")),
        );
        let routes = NativeRoutes::with_storage_client(Arc::clone(&client))
            .with_task_execution(Arc::clone(&execution) as Arc<dyn TaskExecutionPort>);
        let principal = AuthContext {
            key_id: "fixture".into(),
            name: "fixture".into(),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "7".into(),
            tenant_id: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let response = routes
            .handle(
                &Method::POST,
                "/api/v4/paper/builds",
                None,
                &headers,
                bytes::Bytes::from(
                    json!({
                        "source": "local",
                        "conv_id": "conv-local",
                        "request_id": "req-local",
                        "subscriber_id": "sub-local",
                        "project_root": project.to_string_lossy(),
                        "main_file": "main.tex",
                    })
                    .to_string(),
                ),
                Some(&principal),
                "paper-local-e2e",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let task_id = body["data"]["task_id"].as_str().unwrap();
        let task = wait_paper_task(&routes, &principal, task_id).await;
        assert_eq!(task["published"], true, "{task}");
        assert_eq!(task["receipt"]["target"], "host", "{task}");
        assert_eq!(task["receipt"]["status"], "success", "{task}");
        let document_id = task["document_id"].as_str().unwrap();
        let payload = json!({"user_id": 7, "document_id": document_id})
            .as_object()
            .cloned()
            .unwrap();
        let document = client
            .query("paper.document.get", Some(&payload), None, None)
            .unwrap();
        assert_eq!(document["receipt"]["status"], "success");
        assert_eq!(document["receipt"]["target"], "host");

        drop(client);
        drop(lease);
        worker.join().unwrap();
    }

    #[test]
    fn abort_task_and_abort_conversation_forward_to_live_resident_control() {
        use tofu_core_rs::engine::resident::{
            ActiveTurnRegistration, ActiveTurnRegistry, CommandControlServer,
            ResidentControlHandler,
        };

        let registry = ActiveTurnRegistry::new();
        let cancel_one = CancelToken::new();
        let _guard_one = registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "conversation-attempt:att-remote-1".into(),
                conversation_id: "conv-remote".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-remote-1".into(),
                status: "running".into(),
                cancel: cancel_one.clone(),
                pid: None,
            })
            .unwrap();
        let cancel_two = CancelToken::new();
        let _guard_two = registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "conversation-attempt:att-remote-2".into(),
                conversation_id: "conv-stop-all".into(),
                turn_id: "turn-2".into(),
                attempt_id: "att-remote-2".into(),
                status: "running".into(),
                cancel: cancel_two.clone(),
                pid: None,
            })
            .unwrap();

        let handler = ResidentControlHandler::new(Arc::clone(&registry));
        let server = CommandControlServer::start_with_token(
            "svc-abort-test",
            "tok-abort-test",
            handler.clone(),
            Some(Arc::clone(&registry)),
        )
        .unwrap();
        let ep = server.endpoint().clone();
        handler.bind_endpoint(ep.clone());
        let tmp = tempfile::tempdir().unwrap();
        let state_path = tmp.path().join("execution-service.json");
        let mut state = json!({
            "format": "tofu.execution-service/v1",
            "serviceId": ep.service_id,
            "state": "ready",
            "commandControl": ep.to_json(),
            "pid": std::process::id(),
        });
        #[cfg(target_os = "linux")]
        {
            if let Some(started) =
                tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
            {
                state["processStartTime"] = json!(started);
            }
        }
        std::fs::write(&state_path, state.to_string()).unwrap();

        let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
        let execution = NativeExecution::new(host).with_resident_control(state_path);

        // 1. abort_task forwards to resident_control even when task is absent from local host.
        let receipt = execution
            .abort_task(7, "conversation-attempt:att-remote-1")
            .expect("resident abort_task must succeed");
        assert_eq!(receipt["aborted"], true);
        assert!(cancel_one.is_cancelled());

        // 2. abort_conversation_before queries active_turns and aborts remote turn too.
        let count = execution.abort_conversation_before(7, "conv-stop-all", SystemTime::now());
        assert!(count >= 1);
        assert!(cancel_two.is_cancelled());

        server.close();
    }

    #[test]
    fn parse_personal_timer_verdict_handles_json_fenced_and_invalid_outputs() {
        assert_eq!(
            parse_personal_timer_verdict(r#"{"ready": true, "reason": "Build green"}"#),
            (true, "Build green".into())
        );
        assert_eq!(
            parse_personal_timer_verdict(
                "```json\n{\"ready\": false, \"reason\": \"Still pending\"}\n```"
            ),
            (false, "Still pending".into())
        );
        let (ready, reason) = parse_personal_timer_verdict("not json at all");
        assert!(!ready);
        assert!(reason.contains("unparseable"));
    }

    #[cfg(unix)]
    #[test]
    fn storage_queue_steer_requeue_persists_undelivered_steer_into_tofudb_queue() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use tofu_core_rs::engine::serve::StorageQueueSteerRequeue;
        use tofu_core_rs::engine::storage_v2::{SteerRequeue, StorageIdentity};
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let root = tempfile::tempdir().unwrap();
        let db_dir = root.path().join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, 7, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "conv-requeue-1",
                    "user_id": 7,
                    "settings": {"model": "m"},
                })
                .as_object(),
                Some("seed-requeue-conv"),
                None,
            )
            .unwrap();

        let requeue = StorageQueueSteerRequeue::new(Arc::clone(&client), json!({"model": "m"}));
        let identity = StorageIdentity {
            owner_user_id: 7,
            conversation_id: "conv-requeue-1".into(),
            task_id: "conversation-attempt:att-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
        };
        let steer_record = json!({
            "text": "Don't forget edge case B",
            "images": [],
            "author": {
                "actor": "human",
                "origin": {
                    "initiator": "human",
                    "channel": {"channel": "wechat", "thread": "wx-requeue"}
                }
            }
        });
        requeue
            .requeue(&identity, &steer_record, "steer-cmd-99")
            .expect("requeue must enqueue into queue.enqueue");

        let queued = client
            .query(
                "queue.list",
                json!({"user_id": 7, "conv_id": "conv-requeue-1"}).as_object(),
                None,
                None,
            )
            .unwrap();
        let rows = queued.as_array().expect("queue.list array");
        assert_eq!(rows.len(), 1, "{queued}");
        assert_eq!(rows[0]["kind"], "real");
        assert_eq!(rows[0]["payload"]["content"], "Don't forget edge case B");
        assert_eq!(
            rows[0]["payload"]["origin"]["channel"]["thread"],
            "wx-requeue"
        );

        drop(client);
        drop(lease);
        worker.join().unwrap();
    }

    #[test]
    fn start_task_dispatches_and_validates_standalone_deliverable_kinds() {
        use crate::execution_host::{
            CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
        };

        struct CapturingLauncher {
            requests: Arc<Mutex<Vec<StartRequest>>>,
        }
        impl SessionLauncher for CapturingLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                self.requests.lock().unwrap().push(task.clone());
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: format!("deliverable done for {}", task.identity.task_id),
                    error_kind: None,
                    error_detail: None,
                    requests: 1,
                    tools: Vec::new(),
                    published_events: 1,
                })
            }
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(NativeExecutionHost::new(Arc::new(CapturingLauncher {
            requests: Arc::clone(&captured),
        })));
        let exec = NativeExecution::new(Arc::clone(&host));

        // 1. Validation failures return typed 400 invalid_request (never 501).
        for bad in [
            json!({}),
            json!({"kind": ""}),
            json!({"kind": "longform-report"}),
            json!({"kind": "longform-report", "topic": "   "}),
            json!({"kind": "slides-deck"}),
            json!({"kind": "slides-deck", "topic": "AI", "creative_mode": "invalid"}),
            json!({"kind": "research"}),
            json!({"kind": "research", "direction": "ML", "logical_budget": {"token_budget": -5}}),
            json!({"kind": "research", "direction": "ML", "logical_budget": {"extra": 1}}),
            json!({"kind": "research", "direction": "ML", "confirm_external_writes": "yes"}),
            json!({"kind": "research-action"}),
            json!({"kind": "research-action", "direction": "ML", "action": "bogus"}),
            json!({"kind": "research-action", "direction": "ML", "expected_revision": -1}),
        ] {
            let err = exec.start_task(7, &bad).unwrap_err();
            assert_eq!(
                err.status,
                StatusCode::BAD_REQUEST,
                "expected 400 for payload {bad}, got {err:?}"
            );
            assert_eq!(err.code, "invalid_request", "payload {bad}");
        }

        // Unauthenticated owner is 401.
        assert_eq!(
            exec.start_task(0, &json!({"kind": "longform-report", "topic": "x"}))
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );

        // Unknown / retired kind is 501 execution_operation_unsupported.
        let retired = exec
            .start_task(7, &json!({"kind": "retired-legacy-kind", "topic": "x"}))
            .unwrap_err();
        assert_eq!(retired.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(retired.code, "execution_operation_unsupported");

        // 2. All 4 standalone deliverable kinds dispatch with proper owner scoping & metadata.
        let cases = [
            (
                "longform-report",
                json!({"kind": "longform-report", "topic": "Rust Systems", "lang": "en", "taskId": "deliv-report-1", "attemptId": "att-1"}),
            ),
            (
                "slides-deck",
                json!({"kind": "slides-deck", "topic": "Q4 Roadmap", "creative_mode": "standard", "taskId": "deliv-slides-1", "attemptId": "att-1"}),
            ),
            (
                "research",
                json!({"kind": "research", "direction": "Efficient KV Caching", "logical_budget": {"token_budget": 100000, "dispatch_budget": 4}, "taskId": "deliv-research-1", "attemptId": "att-1"}),
            ),
            (
                "research-action",
                json!({"kind": "research-action", "direction": "Efficient KV Caching", "action": "analyze", "expected_revision": 3, "confirm_external_writes": false, "taskId": "deliv-action-1", "attemptId": "att-1"}),
            ),
        ];

        for (expected_kind, payload) in &cases {
            let receipt = exec
                .start_task(7, payload)
                .unwrap_or_else(|e| panic!("start failed for {expected_kind}: {e:?}"));
            assert_eq!(receipt["kind"], *expected_kind);
            assert_eq!(receipt["deduped"], false);
            assert_eq!(receipt["taskId"], payload["taskId"]);
            assert_eq!(receipt["task_id"], payload["taskId"]);

            // Idempotent replay with same taskId + attemptId deduplicates.
            let replay = exec.start_task(7, payload).unwrap();
            assert_eq!(replay["deduped"], true);
            assert_eq!(replay["kind"], *expected_kind);

            // Foreign owner cannot attach to owner 7's task.
            let foreign = exec.start_task(8, payload).unwrap_err();
            assert_eq!(foreign.status, StatusCode::NOT_FOUND);
        }

        // Wait for all 4 tasks to settle.
        for (_, payload) in &cases {
            let tid = payload["taskId"].as_str().unwrap();
            let report = crate::execution_host::wait_for_terminal(
                host.as_ref(),
                7,
                tid,
                std::time::Duration::from_secs(5),
            )
            .unwrap()
            .expect("deliverable task settled");
            assert_eq!(report.terminal, "done");
        }

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests.iter().all(|r| r.identity.owner_user_id == 7));
        assert!(requests.iter().all(|r| r.messages.len() >= 2));

        // snapshot_tasks surfaces each deliverable with its exact kind & metadata, strictly owner-scoped.
        let snap7 = exec.snapshot_tasks(7);
        let rows7 = snap7.as_array().unwrap();
        assert_eq!(rows7.len(), 4);
        for (expected_kind, payload) in &cases {
            let tid = payload["taskId"].as_str().unwrap();
            let row = rows7
                .iter()
                .find(|r| r["task_id"] == tid)
                .unwrap_or_else(|| panic!("missing {tid} in snapshot: {rows7:?}"));
            assert_eq!(row["kind"], *expected_kind);
        }
        assert!(
            exec.snapshot_tasks(8).as_array().unwrap().is_empty(),
            "foreign owner must see zero tasks"
        );
    }

    #[test]
    fn split_process_snapshot_tasks_and_remove_task_enforce_owner_isolation_over_resident_control()
    {
        use crate::execution_host::{
            CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
        };
        use tofu_core_rs::engine::resident::{
            ActiveTurnRegistration, CommandControlServer, ResidentControlHandler,
        };

        struct InstantLauncher;
        impl SessionLauncher for InstantLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: "done".into(),
                    error_kind: None,
                    error_detail: None,
                    requests: 1,
                    tools: Vec::new(),
                    published_events: 1,
                })
            }
        }

        let resident_registry = ActiveTurnRegistry::new();
        let live7_guard = resident_registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "res-7-live".into(),
                conversation_id: "conv-res-7-live".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
                status: "running".into(),
                cancel: CancelToken::new(),
                pid: None,
            })
            .unwrap();
        {
            let _settled7_guard = resident_registry
                .register(ActiveTurnRegistration {
                    owner_user_id: 7,
                    task_id: "res-7-done".into(),
                    conversation_id: "conv-res-7-done".into(),
                    turn_id: "turn-2".into(),
                    attempt_id: "att-2".into(),
                    status: "completed".into(),
                    cancel: CancelToken::new(),
                    pid: None,
                })
                .unwrap();
            // Dropping guard moves res-7-done into resident settled_turns.
        }
        let live9_guard = resident_registry
            .register(ActiveTurnRegistration {
                owner_user_id: 9,
                task_id: "res-9-live".into(),
                conversation_id: "conv-res-9-live".into(),
                turn_id: "turn-9".into(),
                attempt_id: "att-9".into(),
                status: "running".into(),
                cancel: CancelToken::new(),
                pid: None,
            })
            .unwrap();
        {
            let _settled9_guard = resident_registry
                .register(ActiveTurnRegistration {
                    owner_user_id: 9,
                    task_id: "res-9-done".into(),
                    conversation_id: "conv-res-9-done".into(),
                    turn_id: "turn-9b".into(),
                    attempt_id: "att-9b".into(),
                    status: "completed".into(),
                    cancel: CancelToken::new(),
                    pid: None,
                })
                .unwrap();
        }

        let handler = ResidentControlHandler::new(Arc::clone(&resident_registry));
        let control = CommandControlServer::start("split-task-vis-svc", handler, None).unwrap();
        let endpoint = control.endpoint().clone();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let start = stat.rfind(')').unwrap();
        let ticks: u64 = stat[start + 2..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("execution-service.json");
        std::fs::write(
            &state,
            json!({
                "format": "tofu.execution-service/v1",
                "state": "ready",
                "serviceId": endpoint.service_id,
                "pid": std::process::id(),
                "processStartTime": ticks,
                "commandControl": endpoint.to_json(),
            })
            .to_string(),
        )
        .unwrap();

        let host = Arc::new(NativeExecutionHost::new(Arc::new(InstantLauncher)));
        let exec = NativeExecution::new(Arc::clone(&host)).with_resident_control(state);

        // Also run a local task for owner 7 so we prove local + resident merge.
        exec.start_task(
            7,
            &json!({
                "kind": "longform-report",
                "topic": "Local report",
                "taskId": "local-7-done",
                "attemptId": "att-local-7"
            }),
        )
        .unwrap();
        crate::execution_host::wait_for_terminal(
            host.as_ref(),
            7,
            "local-7-done",
            std::time::Duration::from_secs(5),
        )
        .unwrap()
        .expect("local task settled");

        // Owner 7 observes local + resident tasks (active first), zero owner 9 tasks.
        let snap7 = exec.snapshot_tasks(7);
        let ids7: Vec<&str> = snap7
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["task_id"].as_str())
            .collect();
        assert_eq!(
            ids7[0], "res-7-live",
            "active resident task must appear first: {ids7:?}"
        );
        assert!(ids7.contains(&"res-7-done"), "{ids7:?}");
        assert!(ids7.contains(&"local-7-done"), "{ids7:?}");
        assert!(!ids7.contains(&"res-9-live"), "cross-owner leak: {ids7:?}");
        assert!(!ids7.contains(&"res-9-done"), "cross-owner leak: {ids7:?}");

        // Owner 9 observes only owner 9 tasks.
        let snap9 = exec.snapshot_tasks(9);
        let ids9: Vec<&str> = snap9
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["task_id"].as_str())
            .collect();
        assert_eq!(ids9, vec!["res-9-live", "res-9-done"]);

        // remove_task refuses active resident task with 409 task_active.
        let err_active = exec.remove_task(7, "res-7-live").unwrap_err();
        assert_eq!(err_active.status, StatusCode::CONFLICT);
        assert_eq!(err_active.code, "task_active");

        // remove_task refuses cross-owner removal with 404 task_not_found.
        let err_foreign = exec.remove_task(9, "res-7-done").unwrap_err();
        assert_eq!(err_foreign.status, StatusCode::NOT_FOUND);

        // remove_task forwards removal of owner 7's settled resident task and deletes it.
        let removed = exec.remove_task(7, "res-7-done").unwrap();
        assert_eq!(removed["status"], "deleted");
        assert_eq!(removed["taskId"], "res-7-done");
        let after7: Vec<String> = exec
            .snapshot_tasks(7)
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["task_id"].as_str().map(str::to_owned))
            .collect();
        assert!(!after7.contains(&"res-7-done".to_owned()), "{after7:?}");
        assert!(after7.contains(&"res-7-live".to_owned()));
        assert!(after7.contains(&"local-7-done".to_owned()));

        // Without resident_control, snapshot_tasks falls back cleanly to local tasks.
        let local_only = NativeExecution::new(Arc::clone(&host));
        let local_ids: Vec<String> = local_only
            .snapshot_tasks(7)
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["task_id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(local_ids, vec!["local-7-done"]);

        drop(live7_guard);
        drop(live9_guard);
        drop(control);
    }

    #[test]
    fn swarm_lifecycle_transitions_deliver_contracted_swarm_push_frames() {
        use crate::execution_host::{
            CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
        };
        use tofu_contracts::generated_events_v1::ContractedPushFrame;
        use tofu_core_rs::engine::resident::{
            CommandControlServer, ResidentControlHandler, SwarmAgentState, SwarmSessionState,
        };
        use tofu_front_host::push::client::{Outgoing, PushClient};

        struct InstantLauncher;
        impl SessionLauncher for InstantLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: "ok".into(),
                    error_kind: None,
                    error_detail: None,
                    requests: 1,
                    tools: Vec::new(),
                    published_events: 0,
                })
            }
        }

        let hub = Arc::new(PushHub::new());
        let client7 = Arc::new(PushClient::new("7".into(), "swarm-7".into(), 64));
        let client8 = Arc::new(PushClient::new("8".into(), "swarm-8".into(), 64));
        let sid7 = hub
            .register(Arc::clone(&client7), hub.generation())
            .unwrap();
        let sid8 = hub
            .register(Arc::clone(&client8), hub.generation())
            .unwrap();
        hub.subscribe(sid7, "swarm", "*");
        hub.subscribe(sid8, "swarm", "*");

        let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
        handler.swarms.register(SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "conv-swarm-7".into(),
            swarm_run_id: "run-swarm-7".into(),
            active: true,
            task_aliases: vec!["conv-swarm-7".into()],
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents: vec![SwarmAgentState {
                agent_id: "a1".into(),
                role: "researcher".into(),
                status: "running".into(),
                cancel: CancelToken::new(),
            }],
        });
        let control = CommandControlServer::start("swarm-push-svc", handler, None).unwrap();
        let endpoint = control.endpoint().clone();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let start = stat.rfind(')').unwrap();
        let ticks: u64 = stat[start + 2..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("execution-service.json");
        std::fs::write(
            &state,
            json!({
                "format": "tofu.execution-service/v1",
                "state": "ready",
                "serviceId": endpoint.service_id,
                "pid": std::process::id(),
                "processStartTime": ticks,
                "commandControl": endpoint.to_json(),
            })
            .to_string(),
        )
        .unwrap();

        let host = Arc::new(NativeExecutionHost::new(Arc::new(InstantLauncher)));
        let exec = NativeExecution::new(Arc::clone(&host))
            .with_push_hub(Arc::clone(&hub))
            .with_resident_control(state);

        exec.start_task(
            7,
            &json!({
                "kind": "native-turn",
                "taskId": "task-swarm-auto-1",
                "conversationId": "conv-swarm-7",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "model": "m",
                "prompt": "continue swarm",
                "swarmAutoContinue": true,
                "swarmId": "run-swarm-7"
            }),
        )
        .unwrap();

        exec.send_swarm_control(7, "conv-swarm-7", None).unwrap();

        let mut frames7 = Vec::new();
        while let Some(Outgoing::Text(text)) = client7.try_next() {
            frames7.push(serde_json::from_str::<Value>(&text).unwrap());
        }
        assert!(
            client8.try_next().is_none(),
            "foreign owner must receive zero swarm frames"
        );
        let parsed: Vec<ContractedPushFrame> = frames7
            .iter()
            .map(|f| {
                assert_eq!(f["channel"], "swarm");
                serde_json::from_value(f.clone())
                    .unwrap_or_else(|e| panic!("invalid swarm push frame {f}: {e}"))
            })
            .collect();
        assert!(parsed.iter().any(|f| matches!(
            f,
            ContractedPushFrame::SwarmAutocontinueStarted(a)
                if a.conv_id == "conv-swarm-7" && a.new_task_id == "task-swarm-auto-1"
        )));
        assert!(parsed.iter().any(|f| matches!(
            f,
            ContractedPushFrame::SwarmStarted(s) if s.swarm_id.as_deref() == Some("run-swarm-7")
        )));
        assert!(parsed.iter().any(|f| matches!(
            f,
            ContractedPushFrame::SwarmComplete(c) if c.status.as_deref() == Some("aborted")
        )));

        drop(control);
    }

    #[test]
    fn postgres_backend_wires_native_execution_availability_without_returning_unsupported() {
        use crate::execution_host::{
            CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
        };
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;
        use tofu_core_rs::engine::resident::{
            CommandControlServer, ControlHandler, ControlRequest,
        };
        use tofu_storage_client::{ClientConfig, StorageBackend, StorageV2Client};

        struct NoopLauncher;
        impl SessionLauncher for NoopLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: String::new(),
                    error_kind: None,
                    error_detail: None,
                    requests: 1,
                    tools: Vec::new(),
                    published_events: 0,
                })
            }
        }

        struct PgHealthControlHandler {
            pg_port: u16,
            kinds: Vec<&'static str>,
        }

        impl ControlHandler for PgHealthControlHandler {
            fn handle(&self, request: &ControlRequest, _closing: bool) -> Result<Value, String> {
                assert_eq!(request.method, "health");
                Ok(json!({
                    "state": "ready",
                    "durableJobs": {
                        "storageEndpoint": ["127.0.0.1", self.pg_port],
                        "storageTenantId": Value::Null,
                        "kinds": self.kinds,
                    }
                }))
            }
        }

        // Start a minimal storage.v1 SQL Sidecar answering system.health for postgres.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let pg_port = listener.local_addr().unwrap().port();
        let token = "postgres-native-execution-test-token-32b";
        let stop_sidecar = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_sidecar_bg = Arc::clone(&stop_sidecar);
        let sidecar = std::thread::spawn(move || {
            while !stop_sidecar_bg.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_sidecar_bg.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                while !stop_sidecar_bg.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut hdr = [0u8; 4];
                    match stream.read_exact(&mut hdr) {
                        Ok(()) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                    let len = u32::from_be_bytes(hdr) as usize;
                    let mut body = vec![0u8; len];
                    if stream.read_exact(&mut body).is_err() {
                        break;
                    }
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let resp = json!({
                        "protocol": "storage.v1",
                        "request_id": req["request_id"],
                        "ok": true,
                        "result": {
                            "ready": true,
                            "backend": "postgres",
                            "protocol": "storage.v1",
                            "ownerScopedWorkerClaims": 1,
                            "ownerScopedProjectIntegration": 1,
                            "ownerScopedOrchestrationRoleExecution": 1,
                        },
                        "keep_alive": {},
                    })
                    .to_string();
                    let _ = stream.write_all(&(resp.len() as u32).to_be_bytes());
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let mut cfg = ClientConfig::new("127.0.0.1", pg_port, token.as_bytes(), 7, None);
        cfg.backend = StorageBackend::Postgres;
        let client = Arc::new(StorageV2Client::new(cfg).unwrap());
        assert!(client.capabilities().supports_native_execution);
        assert!(client.capabilities().requires_health_capability_probe());

        let handler = Arc::new(PgHealthControlHandler {
            pg_port,
            kinds: vec![
                DurableOrchestrationRole::Single.worker_kind(),
                tofu_front_host::PROJECT_INTEGRATION_JOB_KIND,
                tofu_storage_client::trading_replay_job::kind(),
            ],
        });
        let control = CommandControlServer::start("pg-exec-svc", handler, None).unwrap();
        let endpoint = control.endpoint().clone();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let start = stat.rfind(')').unwrap();
        let ticks: u64 = stat[start + 2..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("execution-service.json");
        std::fs::write(
            &state,
            json!({
                "format": "tofu.execution-service/v1",
                "state": "ready",
                "serviceId": endpoint.service_id,
                "pid": std::process::id(),
                "processStartTime": ticks,
                "commandControl": endpoint.to_json(),
            })
            .to_string(),
        )
        .unwrap();

        let host = Arc::new(NativeExecutionHost::new(Arc::new(NoopLauncher)));
        let exec = NativeExecution::new(host)
            .with_compaction_storage(Some(Arc::clone(&client)), dir.path().to_path_buf())
            .with_resident_control(state);

        assert_eq!(
            exec.orchestration_worker_availability(7, DurableOrchestrationRole::Single),
            DurableJobAvailability::Available
        );
        assert_eq!(
            exec.trading_replay_worker_availability(7),
            DurableJobAvailability::Available
        );
        assert!(exec.integration_worker_available(7));
        // Wrong owner still fails closed.
        assert_eq!(
            exec.orchestration_worker_availability(99, DurableOrchestrationRole::Single),
            DurableJobAvailability::Unsupported
        );

        drop(control);
        drop(client);
        stop_sidecar.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", pg_port));
        let _ = sidecar.join();
    }
}
