//! Execute authorized personal/delegated external runtime Turns through
//! `tofu-agent-runtime` adapters:
//! - `"acp"` (`antigravity`) and `"opencode_acp"` (`opencode`) via `AcpRuntime`
//! - `"codex_app_server"` (`codex`) via `CodexRuntime` + `RuntimeSessionPool<CodexRuntime>`
//! - `"claude_code"` (`claude`) via `ClaudeRuntime` (+ Linux systemd user scope when available)
//!
//! Session continuity across turns is planned via `decide_session_transition`
//! and tracked per owner/conversation in `MemorySessionStore`.

use super::external_mcp_bridge::{self, ExternalMcpBridge, ExternalMcpToolEvent};
use super::*;
use crate::engine::events::Emitter;
use crate::engine::provider_routing::ModelRoutingStore;
use crate::engine::settlement::{self, TerminalCandidate, TurnSettlement};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tofu_agent_runtime::acp::{AcpRuntime, ACP_CONNECT_LIVENESS_DEADLINE};
use tofu_agent_runtime::claude::ClaudeRuntime;
use tofu_agent_runtime::codex::CodexRuntime;
use tofu_agent_runtime::context::{render_handoff, HandoffSummary};
use tofu_agent_runtime::contracts::{
    EventKind, RuntimeBinding, RuntimeError, RuntimeEvent, RuntimeSession, RuntimeUsage,
    TurnRequest, TurnStatus,
};
use tofu_agent_runtime::pool::{PoolKey, RuntimeSessionPool};
use tofu_agent_runtime::routing::{require_runtime_for_purpose, ExecutionPurpose};
use tofu_agent_runtime::scope::ScopeEnvironment;
use tofu_agent_runtime::session::{MemorySessionStore, RuntimeSessionBinding, RuntimeSessionStore};
use tofu_agent_runtime::transition::{
    decide_session_transition, HandoffStrategy, SessionTransition, SessionTransitionState,
    SessionTransitionTarget, TransitionRejectReason,
};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;
use tofu_conversation_sync::execution_identity::{
    external_runtime_action_for, has_external_runtime_admission,
    has_external_runtime_antigravity_admission, IdentityContract,
};
use tofu_oauth::antigravity;
use tofu_tasks::external_runtime::{
    check_external_runtime_interactive_only, extract_turn_prompt_and_handoff,
    map_external_runtime_error_with_retry,
};

pub(super) fn selected(config: &Value) -> bool {
    !config["externalRuntime"].is_null() || !config[antigravity::ATTEMPT_ACCOUNT].is_null()
}

/// The registry `(driver, subscription)` pair for a config, if it selects a
/// known external runtime. Antigravity keeps its legacy `acp` driver name.
pub(super) fn selection(config: &Value) -> Option<(&'static str, &'static str)> {
    let raw = config["externalRuntime"].as_object()?;
    let driver = raw.get("runtime").and_then(Value::as_str)?;
    let subscription = raw.get("subscription").and_then(Value::as_str);
    tofu_agent_runtime::registry::resolve_pair(driver, subscription)
        .map(|spec| (spec.driver, spec.subscription))
}

/// Parameters for executing a single external runtime turn through
/// [`ExternalSessionCoordinator`].
pub(super) struct ExternalDispatchRequest<'a> {
    pub driver: &'a str,
    pub subscription: &'a str,
    pub owner_id: String,
    pub conversation_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: &'a str,
    pub model: &'a str,
    pub prompt_only: &'a str,
    pub full_handoff_text: &'a str,
    pub system_prompt: &'a str,
    pub approval_policy: &'a str,
    pub executable: &'a str,
    pub options: BTreeMap<String, Value>,
    pub local_images: Vec<String>,
    pub turn_metadata: BTreeMap<String, Value>,
}

/// Outcome of dispatching one turn through [`ExternalSessionCoordinator`].
pub(super) struct ExternalDispatchResult {
    pub status: TurnStatus,
    pub usage: Option<RuntimeUsage>,
    pub text: String,
    pub transition: SessionTransition,
    pub external_session_id: String,
}

/// Coordinates owner-scoped `RuntimeSessionPool<CodexRuntime>`,
/// `MemorySessionStore`, and `decide_session_transition` across external
/// runtime turns.
#[derive(Default)]
pub(super) struct ExternalSessionCoordinator {
    codex_pool: RuntimeSessionPool<CodexRuntime>,
    sessions: MemorySessionStore,
    active_states: Mutex<BTreeMap<(String, String), SessionTransitionState>>,
}

fn default_external_coordinator() -> &'static ExternalSessionCoordinator {
    static COORD: OnceLock<ExternalSessionCoordinator> = OnceLock::new();
    COORD.get_or_init(ExternalSessionCoordinator::default)
}

impl ExternalSessionCoordinator {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn runtime_instance_id(driver: &str, subscription: &str, owner_id: &str) -> String {
        format!("{driver}:{subscription}:u{owner_id}")
    }

    #[cfg(test)]
    pub(super) fn codex_live_daemon_count(&self) -> usize {
        self.codex_pool.live_daemon_count()
    }

    #[cfg(test)]
    pub(super) fn stored_binding(
        &self,
        owner_id: &str,
        conversation_id: &str,
        driver: &str,
        subscription: &str,
    ) -> Option<RuntimeSessionBinding> {
        let instance_id = Self::runtime_instance_id(driver, subscription, owner_id);
        self.sessions.get(owner_id, conversation_id, &instance_id)
    }

    pub(super) fn dispatch_turn(
        &self,
        req: &ExternalDispatchRequest<'_>,
        cancel: &CancelToken,
        events: &mut dyn FnMut(&RuntimeEvent),
    ) -> Result<ExternalDispatchResult, ExternalFailure> {
        let err = |error: RuntimeError| runtime_error_for(req.subscription, error);
        let runtime_instance_id =
            Self::runtime_instance_id(req.driver, req.subscription, &req.owner_id);
        let mcp_enabled = req.options.contains_key("mcp_servers");
        let target_caps = match req.driver {
            "codex_app_server" => tofu_agent_runtime::codex::capabilities(mcp_enabled),
            "claude_code" => tofu_agent_runtime::claude::capabilities(mcp_enabled),
            _ => {
                tofu_agent_runtime::acp::capabilities(true, req.driver == "acp", false, mcp_enabled)
            }
        };
        let state_key = (req.owner_id.clone(), req.conversation_id.to_owned());
        let current_state = self
            .active_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&state_key)
            .cloned();
        let prior_binding =
            self.sessions
                .get(&req.owner_id, req.conversation_id, &runtime_instance_id);
        let target = SessionTransitionTarget {
            owner_id: req.owner_id.clone(),
            driver: req.driver.to_owned(),
            runtime_instance_id: runtime_instance_id.clone(),
            environment_id: "local".to_owned(),
            workspace_id: req.cwd.to_owned(),
            model: req.model.to_owned(),
            approval_policy: req.approval_policy.to_owned(),
            available: true,
            capabilities: target_caps,
            supports_in_session_model_switch: req.driver == "codex_app_server"
                || tofu_agent_runtime::registry::is_acp_driver(req.driver),
        };
        let transition =
            decide_session_transition(current_state.as_ref(), &target, prior_binding.as_ref());
        if let SessionTransition::Reject { reason } = &transition {
            let (code, detail) = match reason {
                TransitionRejectReason::CrossOwnerForbidden => (
                    "external_runtime_admission_required",
                    "Cross-owner external runtime session transition refused",
                ),
                TransitionRejectReason::TargetUnavailable => (
                    "external_runtime_unavailable",
                    "Target external runtime is unavailable",
                ),
                TransitionRejectReason::InvalidTarget => (
                    "external_runtime_unavailable",
                    "Target external runtime transition configuration is invalid",
                ),
            };
            return Err(ExternalFailure::from(failure(code, detail)));
        }

        let resume_id: Option<String> = match &transition {
            SessionTransition::Reuse | SessionTransition::SwitchModelInSession => current_state
                .as_ref()
                .map(|s| s.external_session_id.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    prior_binding
                        .as_ref()
                        .map(|b| b.external_session_id.clone())
                        .filter(|s| !s.is_empty())
                }),
            SessionTransition::RestartAndResume {
                external_session_id,
            } => (!external_session_id.is_empty()).then(|| external_session_id.clone()),
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::DeltaSinceLastSeen,
                resume_external_session_id,
                ..
            } => {
                (!resume_external_session_id.is_empty()).then(|| resume_external_session_id.clone())
            }
            SessionTransition::CreateWithHandoff { .. } | SessionTransition::Reject { .. } => None,
        };

        let reuse_text = match &transition {
            SessionTransition::Reuse
            | SessionTransition::SwitchModelInSession
            | SessionTransition::RestartAndResume { .. } => req.prompt_only,
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::DeltaSinceLastSeen,
                ..
            } => {
                if req.full_handoff_text.is_empty() {
                    req.prompt_only
                } else {
                    req.full_handoff_text
                }
            }
            SessionTransition::CreateWithHandoff { .. } | SessionTransition::Reject { .. } => {
                req.full_handoff_text
            }
        };

        let (status, usage, text, committed_session, outcome_session_id) = match req.driver {
            "codex_app_server" => {
                let pool_key =
                    PoolKey::new(&req.owner_id, &runtime_instance_id, "local").map_err(err)?;
                if matches!(transition, SessionTransition::RestartAndResume { .. }) {
                    self.codex_pool.detach(&pool_key, req.conversation_id);
                }
                let binding = RuntimeBinding {
                    runtime_instance_id: runtime_instance_id.clone(),
                    driver: req.driver.to_owned(),
                    environment_id: "local".to_owned(),
                    executable: req.executable.to_owned(),
                    cwd: req.cwd.to_owned(),
                    model_provider: req.subscription.to_owned(),
                    options: req.options.clone(),
                };
                let attachment = self
                    .codex_pool
                    .attach(pool_key.clone(), req.conversation_id, || {
                        CodexRuntime::new(binding.clone())
                    })
                    .map_err(err)?;
                let rt = Arc::clone(&attachment.runtime);
                require_runtime_for_purpose(&rt.capabilities(), ExecutionPurpose::AgentTurn)
                    .map_err(err)?;

                let mut open_meta = BTreeMap::new();
                if !req.model.is_empty() {
                    open_meta.insert("model".to_owned(), json!(req.model));
                }
                if !req.system_prompt.trim().is_empty() {
                    open_meta.insert("system_prompt".to_owned(), json!(req.system_prompt));
                }

                let mut effective_text = reuse_text.to_owned();
                let session = if let Some(ext_id) = resume_id.as_deref() {
                    let prev_gen = prior_binding.as_ref().map_or(1, |b| b.generation);
                    let candidate = RuntimeSession {
                        runtime_instance_id: runtime_instance_id.clone(),
                        external_session_id: ext_id.to_owned(),
                        conversation_id: req.conversation_id.to_owned(),
                        environment_id: "local".to_owned(),
                        workspace_id: req.cwd.to_owned(),
                        generation: prev_gen,
                        metadata: BTreeMap::new(),
                    };
                    if attachment.reused_process
                        && rt.is_process_running()
                        && matches!(
                            transition,
                            SessionTransition::Reuse | SessionTransition::SwitchModelInSession
                        )
                    {
                        candidate
                    } else if rt.is_process_running() {
                        match rt.resume(&candidate) {
                            Ok(resumed) => resumed,
                            Err(_) => {
                                effective_text = req.full_handoff_text.to_owned();
                                rt.open_session(req.conversation_id, req.cwd, &open_meta)
                                    .map_err(err)?
                            }
                        }
                    } else {
                        // Process not yet booted: open_session boots the process; if
                        // native resume is desired we can resume once initialized.
                        let opened = rt
                            .open_session(req.conversation_id, req.cwd, &open_meta)
                            .map_err(err)?;
                        match rt.resume(&candidate) {
                            Ok(resumed) => {
                                let _ = rt.close_session(&opened);
                                resumed
                            }
                            Err(_) => {
                                effective_text = req.full_handoff_text.to_owned();
                                opened
                            }
                        }
                    }
                } else {
                    effective_text = req.full_handoff_text.to_owned();
                    rt.open_session(req.conversation_id, req.cwd, &open_meta)
                        .map_err(err)?
                };

                let _cancel_guard = rt
                    .cancel_handle()
                    .map(|handle| cancel.on_cancel(move || handle.request_cancel()));
                let turn_result = rt
                    .run_turn(
                        &session,
                        &TurnRequest {
                            text: effective_text,
                            model: req.model.to_owned(),
                            workspace: req.cwd.to_owned(),
                            approval_policy: req.approval_policy.to_owned(),
                            local_images: req.local_images.clone(),
                            metadata: req.turn_metadata.clone(),
                        },
                        events,
                    )
                    .map_err(err);
                let still_alive = rt.is_process_running();
                drop(_cancel_guard);
                drop(rt);
                if !still_alive {
                    self.codex_pool.detach(&pool_key, req.conversation_id);
                }
                let result = turn_result?;
                if still_alive {
                    self.codex_pool.bind_session(
                        &pool_key,
                        req.conversation_id,
                        result.session.clone(),
                    );
                }
                let session_id = result.session.external_session_id.clone();
                (
                    result.status,
                    result.usage,
                    result.text,
                    Some(result.session),
                    session_id,
                )
            }
            "claude_code" => {
                let mut options = req.options.clone();
                if !options.contains_key("use_systemd_scope") {
                    let host_env: BTreeMap<String, String> = std::env::vars().collect();
                    let scope_env = ScopeEnvironment::detect(&host_env);
                    options.insert(
                        "use_systemd_scope".to_owned(),
                        json!(scope_env.supports_systemd_scope()),
                    );
                }
                let binding = RuntimeBinding {
                    runtime_instance_id: runtime_instance_id.clone(),
                    driver: req.driver.to_owned(),
                    environment_id: "local".to_owned(),
                    executable: req.executable.to_owned(),
                    cwd: req.cwd.to_owned(),
                    model_provider: req.subscription.to_owned(),
                    options,
                };
                let mut rt = ClaudeRuntime::new(binding).map_err(err)?;
                require_runtime_for_purpose(&rt.capabilities(), ExecutionPurpose::AgentTurn)
                    .map_err(err)?;
                let cancel_handle = rt.cancel_handle();
                let _cancel_guard = cancel.on_cancel(move || cancel_handle.request_cancel());
                let resume_session = resume_id.as_deref().map(|ext_id| RuntimeSession {
                    runtime_instance_id: runtime_instance_id.clone(),
                    external_session_id: ext_id.to_owned(),
                    conversation_id: req.conversation_id.to_owned(),
                    environment_id: "local".to_owned(),
                    workspace_id: req.cwd.to_owned(),
                    generation: prior_binding.as_ref().map_or(1, |b| b.generation),
                    metadata: BTreeMap::new(),
                });
                let result = rt
                    .run_turn(
                        req.conversation_id,
                        resume_session.as_ref(),
                        false,
                        req.system_prompt,
                        &TurnRequest {
                            text: reuse_text.to_owned(),
                            model: req.model.to_owned(),
                            workspace: req.cwd.to_owned(),
                            approval_policy: req.approval_policy.to_owned(),
                            local_images: Vec::new(),
                            metadata: req.turn_metadata.clone(),
                        },
                        &mut |ev| events(&ev),
                    )
                    .map_err(err)?;
                let session_id = result.session.external_session_id.clone();
                (
                    result.status,
                    result.usage,
                    result.text,
                    Some(result.session),
                    session_id,
                )
            }
            _ => {
                // Unified ACP path covering Antigravity (`acp`), OpenCode (`opencode_acp`),
                // Command Code (`command_code_acp`), Qwen (`qwen_acp`), Kiro (`kiro_acp`),
                // Copilot (`copilot_acp`), Gemini CLI (`gemini_acp`), and `acp_custom`.
                let runtime_cancel = cancel.clone();
                let mut runtime = AcpRuntime::new(RuntimeBinding {
                    runtime_instance_id: runtime_instance_id.clone(),
                    driver: req.driver.to_owned(),
                    environment_id: "local".to_owned(),
                    executable: req.executable.to_owned(),
                    cwd: req.cwd.to_owned(),
                    model_provider: req.subscription.to_owned(),
                    options: req.options.clone(),
                })
                .map_err(err)?
                .observe_cancellation(move |handle| {
                    Box::new(runtime_cancel.on_cancel(move || handle.request_cancel()))
                });
                let metadata = if !req.system_prompt.is_empty() {
                    BTreeMap::from([("system_prompt".to_owned(), json!(req.system_prompt))])
                } else {
                    BTreeMap::new()
                };
                let (session, effective_text) = if let Some(ext_id) = resume_id.as_deref() {
                    let candidate = RuntimeSession {
                        runtime_instance_id: runtime_instance_id.clone(),
                        external_session_id: ext_id.to_owned(),
                        conversation_id: req.conversation_id.to_owned(),
                        environment_id: "local".to_owned(),
                        workspace_id: req.cwd.to_owned(),
                        generation: prior_binding.as_ref().map_or(1, |b| b.generation),
                        metadata: BTreeMap::from([("cwd".to_owned(), json!(req.cwd))]),
                    };
                    match runtime.resume_session_until(
                        Instant::now() + ACP_CONNECT_LIVENESS_DEADLINE,
                        &candidate,
                    ) {
                        Ok(resumed) => (resumed, reuse_text.to_owned()),
                        Err(
                            e @ (RuntimeError::Cancelled
                            | RuntimeError::Unavailable { .. }
                            | RuntimeError::AuthRequired { .. }),
                        ) => return Err(err(e)),
                        Err(_) => {
                            let opened = runtime
                                .open_session_until(
                                    Instant::now() + ACP_CONNECT_LIVENESS_DEADLINE,
                                    req.conversation_id,
                                    req.cwd,
                                    &metadata,
                                )
                                .map_err(err)?;
                            (opened, req.full_handoff_text.to_owned())
                        }
                    }
                } else {
                    let opened = runtime
                        .open_session_until(
                            Instant::now() + ACP_CONNECT_LIVENESS_DEADLINE,
                            req.conversation_id,
                            req.cwd,
                            &metadata,
                        )
                        .map_err(err)?;
                    (opened, req.full_handoff_text.to_owned())
                };
                require_runtime_for_purpose(&runtime.capabilities(), ExecutionPurpose::AgentTurn)
                    .map_err(err)?;
                // The vendor catalog is authoritative for model ids: refuse models the
                // CLI did not list instead of letting set_config_option fail obscurely.
                if req.subscription == "opencode" && !req.model.trim().is_empty() {
                    let catalog = runtime.models();
                    if !catalog.is_empty() && !catalog.iter().any(|model| model.id == req.model) {
                        return Err(ExternalFailure::from(failure(
                            "external_runtime_model_unavailable",
                            "The selected OpenCode model is not in the CLI catalog",
                        )));
                    }
                }
                let result = runtime
                    .run_turn(
                        &session,
                        &TurnRequest {
                            text: effective_text,
                            model: req.model.to_owned(),
                            workspace: req.cwd.to_owned(),
                            approval_policy: req.approval_policy.to_owned(),
                            local_images: Vec::new(),
                            metadata: req.turn_metadata.clone(),
                        },
                        events,
                    )
                    .map_err(err)?;
                let session_id = result.session.external_session_id.clone();
                (
                    result.status,
                    result.usage,
                    result.text,
                    Some(result.session),
                    session_id,
                )
            }
        };

        if status == TurnStatus::Completed {
            if let Some(session) = committed_session.as_ref() {
                if let Ok(binding) = RuntimeSessionBinding::from_session(
                    req.conversation_id,
                    &req.owner_id,
                    session,
                    req.cwd,
                ) {
                    let digest = tofu_bytes_util::sha256_hex(req.full_handoff_text.as_bytes());
                    let committed = binding.committed(
                        req.turn_id,
                        &digest,
                        None,
                        (now_unix_ms() as f64) / 1000.0,
                    );
                    self.sessions.put(committed);
                }
            }
            self.active_states
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    state_key,
                    SessionTransitionState {
                        owner_id: req.owner_id.clone(),
                        driver: req.driver.to_owned(),
                        runtime_instance_id,
                        environment_id: "local".to_owned(),
                        workspace_id: req.cwd.to_owned(),
                        model: req.model.to_owned(),
                        approval_policy: req.approval_policy.to_owned(),
                        external_session_id: outcome_session_id.clone(),
                    },
                );
        }

        Ok(ExternalDispatchResult {
            status,
            usage,
            text,
            transition,
            external_session_id: outcome_session_id,
        })
    }
}

fn is_worker(config: &Value) -> bool {
    if !config["_delegatedWorkerScope"].is_object() {
        return false;
    }
    match config
        .get("sessionRole")
        .or_else(|| config.get("session_role"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(role) => {
            super::super::tools::tool_role_policy::SessionRole::parse(role)
                == super::super::tools::tool_role_policy::SessionRole::TaskWorkerL2
        }
        // Engine-authored `_delegatedWorkerScope` without a conflicting role
        // label resolves to `TaskWorkerL2` (matching `SessionRole::resolve_from_config`).
        None => true,
    }
}

/// Return `true` when `config_obj` is disqualified from external-runtime
/// execution by interactive-only / non-worker policy gates.
///
/// Delegated Workers (`worker == true`, carrying engine-authored
/// `_delegatedWorkerScope`) legitimately carry `_coordinatorSource` on
/// Coordinator-dispatched follow-up / rework turns and `_resumeSource` on
/// restart-resumed turns; those two fields are permitted ONLY for verified
/// delegated workers while Coordinators and interactive chats retain strict
/// interactive-only rejection.
fn external_runtime_policy_blocked(config_obj: &Map<String, Value>, worker: bool) -> bool {
    let interactive_violation = if worker {
        if config_obj.contains_key("_coordinatorSource") {
            let mut filtered = config_obj.clone();
            filtered.remove("_coordinatorSource");
            check_external_runtime_interactive_only(&filtered, false, false)
        } else {
            check_external_runtime_interactive_only(config_obj, false, false)
        }
    } else {
        check_external_runtime_interactive_only(config_obj, false, false)
    };
    if interactive_violation {
        return true;
    }
    let blocked_fields: &[&str] = if worker {
        &[
            COORDINATOR_REPORT_SCOPE,
            tofu_contracts::automation_agent::ATTEMPT_FIELD,
        ]
    } else {
        // Mode C authorizes Coordinator external CLI turns carrying
        // `COORDINATOR_REPORT_SCOPE`, while still blocking `_resumeSource`
        // and automation attempts on non-worker turns.
        &[
            "_resumeSource",
            tofu_contracts::automation_agent::ATTEMPT_FIELD,
        ]
    };
    blocked_fields
        .iter()
        .any(|field| config_obj.get(*field).is_some_and(|value| !value.is_null()))
}

pub(super) fn admitted(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    config: &Value,
    principal: &Value,
) -> bool {
    let Some((driver, subscription)) = selection(config) else {
        return false;
    };
    let worker = is_worker(config);
    let coordinator_scope = config
        .get(COORDINATOR_REPORT_SCOPE)
        .is_some_and(Value::is_object);
    if !cfg!(unix)
        || identity.owner_user_id != 1
        || config["model"]
            .as_str()
            .is_none_or(|model| model.trim().is_empty())
        || !antigravity::personal_host_enabled(&ctx.data_root)
        || (!worker && !coordinator_scope && config["chatMode"] != "chat")
        || config
            .get("_projectDispatchAdmission")
            .is_some_and(|v| !v.is_null())
    {
        return false;
    }
    let Some(mut config_obj) = config.as_object().cloned() else {
        return false;
    };
    if external_runtime_policy_blocked(&config_obj, worker) {
        return false;
    }
    // Compare against the verified logical Attempt tenant, not the raw storage
    // partition: personal single-user TofuDB runs on `--tenant-id 1` while its
    // principal carries `tenant_id: null`. `resolve_attempt_tenant_id` is the
    // single authority for that personal-partition carve-out.
    let storage_tenant = ctx.client.tenant_id();
    let attempt_tenant = match super::execute_job::resolve_attempt_tenant_id(
        &config_obj,
        identity.owner_user_id,
        &identity.conversation_id,
        storage_tenant,
    ) {
        Ok(tenant) => tenant,
        Err(_) => return false,
    };
    let principal_tenant = match principal.get("tenant_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return false,
    };
    let personal_partition_alias = attempt_tenant.is_none()
        && storage_tenant.is_some_and(|partition| {
            principal_tenant
                .as_deref()
                .and_then(|tenant| tenant.parse::<u64>().ok())
                == Some(partition)
        });
    if principal_tenant != attempt_tenant && !personal_partition_alias {
        return false;
    }
    if worker {
        // Delegated-worker admission derives from the engine-authored
        // assignment scope (created only by delegate_project_work after
        // owner/charter admission) — never from a user-turn capability
        // envelope, which worker turns do not carry.
        let scope = &config["_delegatedWorkerScope"];
        let read_only = scope["readOnly"].as_bool().unwrap_or(false)
            || config["workerReadOnly"].as_bool().unwrap_or(false);
        let read_only_ok = !read_only
            || tofu_agent_runtime::registry::find_spec_by_driver(driver)
                .is_some_and(|spec| spec.supports_read_only_worker);
        let account_ok = !tofu_agent_runtime::registry::find_spec_by_driver(driver)
            .is_some_and(|spec| spec.requires_verified_account)
            || config[antigravity::ATTEMPT_ACCOUNT]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty());
        return read_only_ok
            && account_ok
            && scope["assignmentId"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            && scope["parentConversationId"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            && scope["owner"].as_u64() == Some(identity.owner_user_id);
    }
    static CONTRACT: std::sync::OnceLock<IdentityContract> = std::sync::OnceLock::new();
    let contract = CONTRACT.get_or_init(|| {
        let source =
            include_str!("../../../../../contracts/conversation_execution_identity_v1.json");
        IdentityContract::from_value(
            &serde_json::from_str(source).expect("execution identity JSON"),
        )
        .expect("execution identity contract")
    });
    config_obj.insert("_turnId".into(), json!(identity.turn_id));
    config_obj.insert("_attemptId".into(), json!(identity.attempt_id));
    let Some(action) = external_runtime_action_for(subscription) else {
        return false;
    };
    if subscription == "antigravity" {
        has_external_runtime_antigravity_admission(
            contract,
            &config_obj,
            1,
            principal,
            &identity.conversation_id,
        )
    } else {
        let _ = driver;
        has_external_runtime_admission(
            contract,
            &config_obj,
            1,
            principal,
            &identity.conversation_id,
            action,
        )
    }
}

#[derive(Debug, Clone)]
pub(super) struct ExternalFailure {
    pub code: String,
    pub message: String,
    pub hint: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub raw_kind: String,
    pub rpc_code: Option<i64>,
}

impl ExternalFailure {
    fn simple(code: &str, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: detail.into(),
            hint: String::new(),
            retryable: false,
            retry_after_ms: None,
            raw_kind: code.into(),
            rpc_code: None,
        }
    }
}

impl From<StoreError> for ExternalFailure {
    fn from(error: StoreError) -> Self {
        Self {
            raw_kind: error.code.clone(),
            code: error.code,
            message: error.message,
            hint: String::new(),
            retryable: error.transient,
            retry_after_ms: None,
            rpc_code: None,
        }
    }
}

fn failure(code: &str, detail: impl Into<String>) -> StoreError {
    StoreError {
        code: code.into(),
        message: detail.into(),
        transient: false,
        not_dispatched: false,
    }
}

fn verify_account(
    ctx: &ServeContext,
    config: &Map<String, Value>,
    subscription: &str,
) -> Result<(), StoreError> {
    // OpenCode carries no Tofu-side account fingerprint: the CLI owns its
    // credential (or anonymous free tier) and Tofu never reads it. Only
    // Antigravity re-verifies its bound local-CLI account.
    if subscription != "antigravity" {
        return Ok(());
    }
    let current = ctx
        .client
        .get_authority(ctx.owner_user_id, "")
        .map_err(|error| failure("external_runtime_unavailable", error.to_string()))?;
    let account = current.as_ref().and_then(antigravity::verified_account);
    if account.is_none()
        || account
            != config
                .get(antigravity::ATTEMPT_ACCOUNT)
                .and_then(Value::as_str)
    {
        return Err(failure(
            "external_runtime_not_connected",
            "The verified Antigravity CLI account changed",
        ));
    }
    Ok(())
}

fn runtime_error_for(vendor: &str, error: RuntimeError) -> ExternalFailure {
    let retry_after_ms = error.retry_after_ms();
    let rpc_code = match &error {
        RuntimeError::Rpc { code } => Some(*code),
        _ => None,
    };
    let (raw_kind, local_msg) = match &error {
        RuntimeError::Unavailable { kind, .. } => (kind.clone(), String::new()),
        RuntimeError::AuthRequired { kind } => (kind.clone(), String::new()),
        RuntimeError::Unsupported { capability } => {
            ("runtime_unsupported".to_owned(), capability.clone())
        }
        RuntimeError::Rpc { code } => ("runtime_rpc_error".to_owned(), format!("code {code}")),
        other => (other.kind().to_owned(), String::new()),
    };
    let safe = map_external_runtime_error_with_retry(vendor, &raw_kind, &local_msg, retry_after_ms);
    ExternalFailure {
        code: safe["kind"]
            .as_str()
            .unwrap_or("external_runtime_unavailable")
            .to_owned(),
        message: safe["detail"]
            .as_str()
            .unwrap_or("The external runtime could not execute the request")
            .to_owned(),
        hint: safe["hint"].as_str().unwrap_or("").to_owned(),
        retryable: safe["retryable"].as_bool().unwrap_or(false),
        retry_after_ms,
        raw_kind,
        rpc_code,
    }
}

fn resolve_workspace_for_handoff(config: &Map<String, Value>) -> Option<&str> {
    config
        .get("_delegatedWorkerScope")
        .and_then(|s| s.get("workspace"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            config
                .get("projectPath")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
}

/// Build the Turn's authorized Mode C loopback MCP bridge backed directly by
/// `ProductionToolPort`. Exposes ONLY ToFu-owned orchestration, supply,
/// supervision, memory, and swarm tools permitted for this Turn's role and
/// binding; returns `None` when disabled or when no bridge tools are permitted.
#[allow(clippy::too_many_arguments)]
fn build_mode_c_bridge(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
    turn: &Value,
    cwd: &str,
    requested_model: &str,
    worker: bool,
    worker_read_only: bool,
    cancel: &CancelToken,
    bridge_events: Option<external_mcp_bridge::BridgeEventCallback>,
) -> Option<(ExternalMcpBridge, bool)> {
    if config
        .get("disableExternalMcpBridge")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let session_role = super::super::tools::SessionRole::resolve_from_config(
        config,
        Some(&ctx.data_root),
        identity.owner_user_id,
    );
    let attempt_tenant_id = super::execute_job::resolve_attempt_tenant_id(
        config,
        identity.owner_user_id,
        &identity.conversation_id,
        ctx.client.tenant_id(),
    )
    .ok()
    .flatten();
    let disabled_tools: HashSet<String> = config
        .get("disabledTools")
        .or_else(|| config.get("disabled_tools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let storage_capabilities = ctx.storage_capabilities();
    let has_coordinator_scope = config
        .get(COORDINATOR_REPORT_SCOPE)
        .is_some_and(Value::is_object);
    let coordinator_report = if storage_capabilities.coordinator_report
        && (has_coordinator_scope || session_role.is_coordination_role())
    {
        super::coordinator_binding::resolve_scope_with_turn(
            &ctx.client,
            identity.owner_user_id,
            &identity.conversation_id,
            &identity.turn_id,
            &identity.attempt_id,
            config,
            Some(turn),
        )
        .ok()
        .map(|scope| super::super::tools::coordinator_report::Binding {
            accepts_files: false,
            accepts_board_updates: storage_capabilities.coordinator_board,
            accepts_board_deadlines: storage_capabilities.coordinator_deadline,
            scope,
            turn_id: identity.turn_id.clone(),
            attempt_id: identity.attempt_id.clone(),
            worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                worker_id: claim.worker_id.clone(),
                fencing_token: claim.fencing_token,
            },
        })
    } else {
        None
    };
    let is_coordinator = coordinator_report.is_some() || session_role.is_coordination_role();
    let coordinator_accepts_files = coordinator_report.as_ref().is_some_and(|b| b.accepts_files);

    let workspace_path = PathBuf::from(cwd);
    let mut tools = super::super::tools::coordination_runtime::attach_role_workspace_roots(
        super::super::tools::ProductionToolPort::new(
            workspace_path.clone(),
            identity.owner_user_id,
            &identity.task_id,
            Some(Arc::clone(&ctx.registry)),
            ctx.mcp_client.clone(),
        )
        .with_storage(Arc::clone(&ctx.client), &identity.conversation_id)
        .with_domain_cli(Arc::clone(&ctx.domain_cli))
        .with_session_role(session_role)
        .with_data_root(ctx.data_root.clone())
        .with_tenant_id(attempt_tenant_id)
        .with_disabled_tools(disabled_tools),
        session_role,
        &workspace_path,
        Some(config),
        Some(ctx.client.as_ref()),
        Some(ctx.data_root.as_path()),
        identity.owner_user_id,
    );

    if let Some(binding) = coordinator_report {
        tools = tools.with_coordinator_report(binding);
    }
    if worker {
        if worker_read_only {
            tools = tools.with_dag_read_only();
        }
        tools = tools.with_delegated_resource_tools(!worker_read_only);
    } else if super::super::tools::ProductionToolPort::permits_conversation_input(Some(config))
        && !identity.conversation_id.is_empty()
    {
        tools = tools.with_resource_tools();
    }

    let swarm_allowed = !worker || !worker_read_only;
    if swarm_allowed {
        let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client)));
        let has_explicit_provider_base_url = config
            .get("providerBaseUrl")
            .or_else(|| config.get("baseUrl"))
            .or_else(|| config.get("base_url"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || ctx.provider_base_url.is_some();
        if let Some(swarm_port) = super::swarm_native::prepare(
            ctx,
            config,
            requested_model,
            &identity.conversation_id,
            &identity.turn_id,
            &identity.attempt_id,
            claim,
            routing_store,
            has_explicit_provider_base_url,
        ) {
            tools.tool_schemas.insert(
                super::swarm_native::TOOL.into(),
                super::swarm_native::specification()["function"]["parameters"].clone(),
            );
            tools.tool_schemas.insert(
                super::super::tools::swarm_archive::NAME.into(),
                super::super::tools::swarm_archive::specification()["function"]["parameters"]
                    .clone(),
            );
            tools.tool_schemas.insert(
                "manage_agents".into(),
                super::super::tools::storage_tools::manage_agents_specification()["function"]
                    ["parameters"]
                    .clone(),
            );
            tools.native_swarm = Some(
                swarm_port
                    .with_execution_context(PathBuf::from(cwd), 0, cancel.clone())
                    .with_force_read_only(worker && worker_read_only),
            );
            tools.swarm_sessions = Some(Arc::clone(&ctx.swarms));
        }
    }

    let surface_profile = super::super::tools::SurfaceProfile::resolve(session_role, config);
    tools = tools.with_surface_profile(surface_profile);

    let bridge_tools = external_mcp_bridge::collect_bridge_tools(
        &tools,
        is_coordinator,
        coordinator_accepts_files,
    );
    if bridge_tools.is_empty() {
        return None;
    }
    match ExternalMcpBridge::start(Arc::new(tools), bridge_tools, cancel.clone(), bridge_events) {
        Ok(bridge) => Some((bridge, is_coordinator)),
        Err(err) => {
            eprintln!(
                "tofu-engine serve: Mode C MCP bridge failed to start for {}: {err}",
                identity.attempt_id
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
    turn: &Value,
    cancel: &CancelToken,
    bridge_events: Option<external_mcp_bridge::BridgeEventCallback>,
    events: &mut dyn FnMut(&tofu_agent_runtime::contracts::RuntimeEvent),
) -> Result<(TurnStatus, Option<RuntimeUsage>, String), ExternalFailure> {
    let (driver, subscription) =
        selection(&Value::Object(config.clone())).unwrap_or(("acp", "antigravity"));
    if turn["actor"] != "assistant"
        || turn["laneId"] != "main"
        || turn["currentAttemptId"] != identity.attempt_id
    {
        return Err(ExternalFailure::simple(
            "external_runtime_admission_required",
            "The external runtime requires the original Turn",
        ));
    }
    let messages = load_initial_messages(
        &ctx.client,
        identity.owner_user_id,
        &identity.conversation_id,
        turn,
        config,
    )
    .map_err(|error| failure("external_runtime_context_unavailable", error))?;
    let text_messages: Vec<_> = messages
        .iter()
        .map(|message| json!({"role":message.role.as_str(),"content":message.content}))
        .collect();
    let input = extract_turn_prompt_and_handoff(&text_messages);
    let prompt = input["prompt"].as_str().ok_or_else(|| {
        failure(
            "external_runtime_empty_prompt",
            "The external runtime requires a text prompt",
        )
    })?;
    let project_workspace_for_handoff = resolve_workspace_for_handoff(config);
    let project_memory_handoff = project_workspace_for_handoff
        .map(std::path::Path::new)
        .and_then(HandoffSummary::from_project_memory_dir);
    let mut handoff_summary: Option<HandoffSummary> = if input["handoff"].is_null() {
        project_memory_handoff
    } else {
        let mut summary: HandoffSummary = serde_json::from_value(input["handoff"].clone())
            .map_err(|_| {
                failure(
                    "external_runtime_context_unavailable",
                    "Invalid ACP context handoff",
                )
            })?;
        if let Some(pm) = project_memory_handoff {
            if summary.objective.trim().is_empty() {
                summary.objective = pm.objective;
            }
            for c in pm.constraints {
                if !summary.constraints.contains(&c) {
                    summary.constraints.push(c);
                }
            }
            for e in pm.evidence {
                if !summary.evidence.contains(&e) {
                    summary.evidence.push(e);
                }
            }
        }
        Some(summary)
    };
    // Non-Antigravity ACP CLIs do not expose a dedicated systemPrompt field, so
    // fold any explicit conversation systemPrompt into handoff constraints
    // instead of silently dropping it.
    if tofu_agent_runtime::registry::is_acp_driver(driver) && subscription != "antigravity" {
        if let Some(sys) = config
            .get("systemPrompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let target = handoff_summary.get_or_insert_with(HandoffSummary::default);
            target.constraints.insert(0, sys.to_owned());
        }
    }
    let handoff = handoff_summary
        .as_ref()
        .map(|s| {
            let max_chars = if input["handoff"].is_null() {
                Some(4_000)
            } else {
                None
            };
            render_handoff(s, max_chars)
        })
        .unwrap_or_default();
    let full_handoff_text = if handoff.is_empty() {
        prompt.to_owned()
    } else {
        format!("{handoff}\n\n{prompt}")
    };
    // Workers run in their prepared worktree; ordinary project chats run in the
    // selected project directory; plain chats use a stable conversation-scoped
    // local working directory so native sessions can stay anchored across turns.
    let worker = is_worker(&Value::Object(config.clone()));
    let cwd_owned: String = if worker {
        let workspace = config
            .get("_delegatedWorkerScope")
            .and_then(|s| s.get("workspace"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.get("projectPath").and_then(Value::as_str))
            .ok_or_else(|| {
                failure(
                    "external_runtime_unavailable",
                    "Delegated worker has no workspace",
                )
            })?;
        if !Path::new(workspace).is_dir() {
            return Err(ExternalFailure::simple(
                "external_runtime_unavailable",
                "Delegated worker workspace is missing",
            ));
        }
        workspace.to_owned()
    } else if let Some(project) = config
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty() && Path::new(path).is_dir())
    {
        project.to_owned()
    } else {
        let safe_conv: String = identity
            .conversation_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .take(64)
            .collect();
        let conv_dir = ctx
            .data_root
            .join("scratch")
            .join("ext-sessions")
            .join(format!("u{}", identity.owner_user_id))
            .join(if safe_conv.is_empty() {
                "default"
            } else {
                &safe_conv
            });
        std::fs::create_dir_all(&conv_dir).map_err(|_| {
            failure(
                "external_runtime_unavailable",
                "Could not prepare the working directory",
            )
        })?;
        conv_dir
            .to_str()
            .ok_or_else(|| failure("external_runtime_unavailable", "Invalid working directory"))?
            .to_owned()
    };
    let cwd = cwd_owned.as_str();
    verify_account(ctx, config, subscription)?;
    if cancel.is_cancelled() {
        return Ok((TurnStatus::Cancelled, None, String::new()));
    }
    // Delegated writable workers run unattended inside their scoped worktree with
    // the same OS authority as native workers, so vendor permission prompts are
    // allowed. Read-only workers and interactive turns keep the strict deny default.
    let worker_read_only = config
        .get("_delegatedWorkerScope")
        .and_then(|s| s.get("readOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || config
            .get("workerReadOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let mut options = if worker && !worker_read_only {
        BTreeMap::from([("approval_mode".to_owned(), json!("allow"))])
    } else {
        BTreeMap::new()
    };
    if let Some(extra_opts) = config
        .get("externalRuntime")
        .and_then(|v| v.get("options"))
        .and_then(Value::as_object)
    {
        for (k, v) in extra_opts {
            options.insert(k.clone(), v.clone());
        }
    }
    let executable = config
        .get("externalRuntime")
        .and_then(|v| v.get("executable"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let requested_model = config
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mode_c_bridge = build_mode_c_bridge(
        ctx,
        identity,
        claim,
        config,
        turn,
        cwd,
        requested_model,
        worker,
        worker_read_only,
        cancel,
        bridge_events,
    );
    let mut effective_system_prompt = config
        .get("systemPrompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut effective_full_handoff_text = full_handoff_text;
    if let Some((ref bridge, is_coordinator)) = mode_c_bridge {
        bridge.inject_into_options(driver, &mut options);
        let guidance = bridge.prompt_guidance(is_coordinator);
        if !guidance.is_empty() {
            if effective_system_prompt.trim().is_empty() {
                effective_system_prompt = guidance.clone();
            } else {
                effective_system_prompt.push_str("\n\n");
                effective_system_prompt.push_str(&guidance);
            }
            if tofu_agent_runtime::registry::is_acp_driver(driver) && subscription != "antigravity"
            {
                effective_full_handoff_text =
                    format!("{guidance}\n\n{effective_full_handoff_text}");
            }
        }
    }
    let mut turn_meta = BTreeMap::new();
    if let Some(depth) = config
        .get("thinkingDepth")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        turn_meta.insert("thinking_depth".to_owned(), json!(depth));
    }
    let staged_images = if driver == "codex_app_server" {
        let turn_images = messages
            .iter()
            .rev()
            .find(|m| m.role == crate::engine::types::Role::User && !m.is_meta)
            .map(|m| m.images.as_slice())
            .unwrap_or(&[]);
        if turn_images.is_empty() {
            None
        } else {
            Some(
                super::attachment_input::materialize_owned_local_images(
                    &ctx.client,
                    identity.owner_user_id,
                    &ctx.data_root,
                    &identity.attempt_id,
                    turn_images,
                    cancel,
                )
                .map_err(|detail| failure("external_runtime_attachment_unavailable", detail))?,
            )
        }
    } else {
        None
    };
    let mut effective_prompt = prompt.to_owned();
    if let Some(ref staged) = staged_images {
        for marker in &staged.dropped_markers {
            effective_prompt.push_str(marker);
            effective_full_handoff_text.push_str(marker);
        }
    }
    let local_images = staged_images
        .as_ref()
        .map(|s| s.paths.clone())
        .unwrap_or_default();
    let req = ExternalDispatchRequest {
        driver,
        subscription,
        owner_id: identity.owner_user_id.to_string(),
        conversation_id: &identity.conversation_id,
        turn_id: &identity.turn_id,
        cwd,
        model: requested_model,
        prompt_only: &effective_prompt,
        full_handoff_text: &effective_full_handoff_text,
        system_prompt: &effective_system_prompt,
        approval_policy: "never",
        executable,
        options,
        local_images,
        turn_metadata: turn_meta,
    };
    let outcome = default_external_coordinator().dispatch_turn(&req, cancel, events)?;
    drop(staged_images);
    drop(mode_c_bridge);
    eprintln!(
        "tofu-engine serve: external runtime driver={driver} subscription={subscription} conv={} transition={:?} session={}",
        identity.conversation_id, outcome.transition, outcome.external_session_id,
    );
    Ok((outcome.status, outcome.usage, outcome.text))
}

/// Dispatch one Swarm sub-agent turn through the shared [`ExternalSessionCoordinator`]
/// (`codex_app_server`, `claude_code`, or `opencode_acp`) inside the sub-agent's
/// isolated workspace/worktree.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_swarm_external_turn(
    driver: &str,
    subscription: &str,
    owner_user_id: u64,
    conversation_id: &str,
    task_id: &str,
    cwd: &str,
    model: &str,
    system_prompt: &str,
    objective: &str,
    allow_writes: bool,
    cancel: &CancelToken,
) -> Result<(TurnStatus, Option<RuntimeUsage>, String), ExternalFailure> {
    let options = if allow_writes {
        BTreeMap::from([("approval_mode".to_owned(), json!("allow"))])
    } else {
        BTreeMap::new()
    };
    let req = ExternalDispatchRequest {
        driver,
        subscription,
        owner_id: owner_user_id.to_string(),
        conversation_id,
        turn_id: task_id,
        cwd,
        model,
        prompt_only: objective,
        full_handoff_text: objective,
        system_prompt,
        approval_policy: "never",
        executable: "",
        options,
        local_images: Vec::new(),
        turn_metadata: BTreeMap::new(),
    };
    let mut noop = |_: &RuntimeEvent| {};
    let outcome = default_external_coordinator().dispatch_turn(&req, cancel, &mut noop)?;
    Ok((outcome.status, outcome.usage, outcome.text))
}

/// Authoritative projection & sequence cursor handed off from an external
/// runtime phase when it fails over to the native Rust Turn loop on the SAME
/// attempt. Preserving this state keeps `projectionRevision`, `task_event`
/// sequence numbers, `Emitter` `seq`, and round numbering strictly contiguous.
pub(super) struct ExternalFailoverHandoff {
    pub projection: Arc<LiveProjection>,
    pub next_seq: i64,
    pub completed_rounds: u32,
    pub next_tool_round_num: u32,
}

/// Outcome of executing an external runtime attempt (`antigravity` or `opencode_acp`).
/// When a free OpenCode worker fails operationally (429 / quota / crash / empty output)
/// and `autoFallbackOnFreeFailure` is enabled with a `nativeFallbackModel`, returns
/// `FallbackToNative` WITHOUT settling a terminal error so `execute_job.rs` seamlessly
/// continues the SAME attempt on ToFu's native subscription/credit/BYO loop.
pub(super) enum ExternalRunOutcome {
    Settled(&'static str, Value, String),
    FallbackToNative {
        native_model: String,
        trail: Vec<Value>,
        worktree_status: String,
        handoff: ExternalFailoverHandoff,
    },
}

fn worktree_porcelain_status(cwd: &str) -> String {
    worktree_porcelain_status_with(
        "git",
        cwd,
        crate::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT,
    )
}

fn worktree_porcelain_status_with(program: &str, cwd: &str, timeout: Duration) -> String {
    if cwd.trim().is_empty() || !Path::new(cwd).is_dir() {
        return String::new();
    }
    let mut cmd = std::process::Command::new(program);
    cmd.args(["status", "--porcelain"]).current_dir(cwd);
    let Ok(output) = super::trading_replay::run_bounded_command(
        &mut cmd,
        timeout,
        crate::engine::tools::command_background::PIPE_CAPTURE_MAX_BYTES,
        "antigravity::git_status",
    ) else {
        return String::new();
    };
    if !output.status.success() {
        return String::new();
    }
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[derive(Debug, Clone)]
struct ExternalToolCallState {
    round_num: i64,
    tool_name: String,
    tool_args: Option<String>,
    title: String,
    query: String,
    result_text: String,
    terminal: bool,
}

#[derive(Debug)]
struct ExternalToolTracker {
    next_tool_round_num: i64,
    rounds: HashMap<String, i64>,
    calls: HashMap<String, ExternalToolCallState>,
}

impl Default for ExternalToolTracker {
    fn default() -> Self {
        Self {
            next_tool_round_num: 1,
            rounds: HashMap::new(),
            calls: HashMap::new(),
        }
    }
}

impl ExternalToolTracker {
    fn allocate_tool_round(&mut self, cid: &str) -> i64 {
        let n = self.next_tool_round_num;
        self.next_tool_round_num += 1;
        self.rounds.insert(cid.to_owned(), n);
        n
    }

    fn tool_round_for(&mut self, cid: &str) -> i64 {
        if let Some(&existing) = self.rounds.get(cid) {
            return existing;
        }
        self.allocate_tool_round(cid)
    }

    fn clear(&mut self) {
        self.rounds.clear();
        self.calls.clear();
    }

    fn apply_event(
        &mut self,
        event: &RuntimeEvent,
        round_num: u32,
        now_ts: f64,
    ) -> Vec<(&'static str, Value)> {
        let payload = &event.payload;
        let raw_cid = payload["tool_call_id"]
            .as_str()
            .or_else(|| payload["id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let incoming_title = payload["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let incoming_name = payload["name"]
            .as_str()
            .or_else(|| payload["tool_name"].as_str())
            .or_else(|| inferred_acp_tool_name(payload))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let raw_status = payload["status"]
            .as_str()
            .unwrap_or("running")
            .to_ascii_lowercase();
        let is_terminal = matches!(
            raw_status.as_str(),
            "done" | "completed" | "success" | "ok" | "failed" | "error" | "cancelled" | "aborted"
        );
        let is_error = matches!(raw_status.as_str(), "failed" | "error");
        let ui_status = if is_error {
            "error"
        } else if is_terminal {
            "done"
        } else {
            "searching"
        };
        let incoming_args = raw_tool_args(payload);
        let incoming_result = external_tool_result_text(payload);
        let call_kind = payload["session_update"].as_str();
        let cid = raw_cid
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ext-r{round_num}-{}", self.next_tool_round_num));

        let starts_new = match self.calls.get(&cid) {
            None => true,
            Some(state) => match call_kind {
                Some("tool_call") => true,
                _ => {
                    // Repeating a terminal update with the same call id, name and
                    // arguments is the same occurrence, not a new round.
                    let args_changed = incoming_args.as_deref().is_some_and(|incoming| {
                        state
                            .tool_args
                            .as_deref()
                            .is_some_and(|previous| !same_serialized_tool_args(previous, incoming))
                    });
                    let name_changed = incoming_name
                        .as_ref()
                        .is_some_and(|name| name != &state.tool_name);
                    state.terminal && (!is_terminal || args_changed || name_changed)
                }
            },
        };

        if starts_new {
            let tool_round = if self.calls.contains_key(&cid) {
                self.rounds.remove(&cid);
                self.allocate_tool_round(&cid)
            } else {
                self.tool_round_for(&cid)
            };
            let tool_name = incoming_name.unwrap_or_else(|| {
                if event.kind == EventKind::Plan {
                    "plan".to_owned()
                } else {
                    "external_tool".to_owned()
                }
            });
            let title = incoming_title.unwrap_or("plan").to_owned();
            let mut state = ExternalToolCallState {
                round_num: tool_round,
                tool_name,
                tool_args: incoming_args,
                title,
                query: String::new(),
                result_text: incoming_result,
                terminal: is_terminal,
            };
            refresh_external_tool_query(&mut state);
            let mut updates = vec![(
                "tool_start",
                external_tool_start_fields(&cid, &state, round_num, now_ts, ui_status),
            )];
            if is_terminal {
                updates.push((
                    "tool_complete",
                    external_tool_complete_fields(
                        &cid, &state, round_num, now_ts, ui_status, is_error,
                    ),
                ));
            }
            self.calls.insert(cid, state);
            updates
        } else {
            let state = self
                .calls
                .get_mut(&cid)
                .expect("tool call state exists for update");
            if let Some(name) = incoming_name {
                state.tool_name = name;
            }
            if let Some(args) = incoming_args {
                state.tool_args = Some(args);
            }
            if let Some(title) = incoming_title {
                state.title = title.to_owned();
            }
            if !incoming_result.is_empty() {
                state.result_text = incoming_result;
            }
            state.terminal = is_terminal;
            refresh_external_tool_query(state);
            if is_terminal {
                vec![(
                    "tool_complete",
                    external_tool_complete_fields(
                        &cid, state, round_num, now_ts, ui_status, is_error,
                    ),
                )]
            } else {
                vec![(
                    "tool_progress",
                    external_tool_progress_fields(&cid, state, round_num, now_ts, ui_status),
                )]
            }
        }
    }
}

fn refresh_external_tool_query(state: &mut ExternalToolCallState) {
    let fallback = if state.title.trim().is_empty() {
        state.tool_name.as_str()
    } else {
        state.title.as_str()
    };
    state.query = tool_query_from_args(&state.tool_name, state.tool_args.as_deref(), fallback);
}

fn external_tool_start_fields(
    cid: &str,
    state: &ExternalToolCallState,
    llm_round: u32,
    now_ts: f64,
    status: &str,
) -> Value {
    let mut fields = json!({
        "origin": "external_cli",
        "roundNum": state.round_num,
        "llmRound": i64::from(llm_round.saturating_sub(1)),
        "toolCallId": cid,
        "toolName": state.tool_name,
        "query": state.query,
        "status": status,
        "tStart": now_ts,
    });
    if let Some(args) = state.tool_args.as_deref() {
        fields["toolArgs"] = json!(args);
    }
    fields
}

fn external_tool_progress_fields(
    cid: &str,
    state: &ExternalToolCallState,
    llm_round: u32,
    now_ts: f64,
    status: &str,
) -> Value {
    let _ = (llm_round, now_ts);
    let mut fields = json!({
        "origin": "external_cli",
        "roundNum": state.round_num,
        "toolCallId": cid,
        "toolName": state.tool_name,
        "query": state.query,
        "title": state.title,
        "status": status,
    });
    if let Some(args) = state.tool_args.as_deref() {
        fields["toolArgs"] = json!(args);
    }
    fields
}

fn external_tool_complete_fields(
    cid: &str,
    state: &ExternalToolCallState,
    llm_round: u32,
    now_ts: f64,
    status: &str,
    is_error: bool,
) -> Value {
    let mut fields = json!({
        "origin": "external_cli",
        "roundNum": state.round_num,
        "llmRound": i64::from(llm_round.saturating_sub(1)),
        "toolCallId": cid,
        "toolName": state.tool_name,
        "query": state.query,
        "status": status,
        "toolContent": state.result_text,
        "isError": is_error,
        "tEnd": now_ts,
    });
    if let Some(args) = state.tool_args.as_deref() {
        fields["toolArgs"] = json!(args);
    }
    fields
}

pub(super) fn run(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
    cancel: &CancelToken,
    preloaded_turn: Option<&Value>,
    attempt_created_at_ms: u64,
    attempt_started_at_ms: u64,
    attempt_started_instant: std::time::Instant,
) -> Result<ExternalRunOutcome, StoreError> {
    let owned_turn;
    let turn = match preloaded_turn {
        Some(turn) => turn,
        None => {
            owned_turn = read_turn_record(
                &ctx.client,
                identity.owner_user_id,
                &identity.conversation_id,
                &identity.turn_id,
            )?;
            &owned_turn
        }
    };
    let revision = turn["projectionRevision"].as_u64().ok_or_else(|| {
        failure(
            "external_runtime_unavailable",
            "Invalid Antigravity Turn projection",
        )
    })?;
    let initial_model = config
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let initial_provider = config
        .get("externalRuntime")
        .and_then(|v| v.get("runtime").or_else(|| v.get("subscription")))
        .and_then(Value::as_str)
        .or_else(|| {
            config
                .get("preferredProviderId")
                .or_else(|| config.get("providerId"))
                .or_else(|| config.get("provider_id"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let initial_depth = config
        .get("thinkingDepth")
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.trim().is_empty());
    let projection = Arc::new(
        LiveProjection::new(revision, 1, String::new(), String::new(), Vec::new())
            .with_timing_origin(
                attempt_created_at_ms,
                attempt_started_at_ms,
                attempt_started_instant,
            )
            .with_turn_metadata(initial_model, initial_provider, initial_depth),
    );
    let store = Arc::new(
        StorageV2DurableStore::new(
            Arc::clone(&ctx.client),
            identity.clone(),
            CheckpointArchive {
                archive_id: format!("ckpt-{}", identity.attempt_id),
                created_at_ms: now_unix_ms(),
            },
            Arc::clone(&projection) as Arc<dyn StorageProjection>,
            Arc::new(StorageQueueSteerRequeue::new(
                Arc::clone(&ctx.client),
                Value::Object(config.clone()),
            )),
        )?
        .with_publication_fence(claim.to_json(), None),
    );
    struct SharedEventSink {
        emitter: Emitter,
        tools: ExternalToolTracker,
        event_error: Option<StoreError>,
    }
    let sink = Arc::new(Mutex::new(SharedEventSink {
        emitter: Emitter::new(&identity.task_id, &identity.attempt_id),
        tools: ExternalToolTracker::default(),
        event_error: None,
    }));
    let emit_shared = |sink: &Arc<Mutex<SharedEventSink>>,
                       store: &Arc<StorageV2DurableStore>,
                       kind: &'static str,
                       fields: Value|
     -> Result<(), StoreError> {
        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
        let event = guard.emitter.emit(kind, fields).map_err(|_| {
            failure(
                "external_runtime_protocol_error",
                "Invalid Antigravity Turn event",
            )
        })?;
        store.record_events(std::slice::from_ref(&event))?;
        Ok(())
    };
    let emit = |kind: &'static str, fields: Value| -> Result<(), StoreError> {
        emit_shared(&sink, &store, kind, fields)
    };

    let (driver, subscription) =
        selection(&Value::Object(config.clone())).unwrap_or(("acp", "antigravity"));
    let worker = is_worker(&Value::Object(config.clone()));
    let disable_model_fallback = config
        .get("disableModelFallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Universal external CLI failover across ALL subscriptions (antigravity,
    // opencode, codex, claude) in both direct chat and delegated workers unless
    // explicitly disabled by caller config.
    let auto_fallback_enabled = !disable_model_fallback
        && config
            .get("autoFallbackOnFreeFailure")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    let native_fallback_model = config
        .get("nativeFallbackModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tenant_id = config
        .get("tenantId")
        .or_else(|| config.get("tenant_id"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let primary_model = config
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut candidates = vec![primary_model.clone()];
    for key in [
        "externalFallbackModels",
        "opencodeFallbackModels",
        "candidateModels",
    ] {
        if let Some(arr) = config.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(m) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !candidates.iter().any(|c| c == m) {
                        candidates.push(m.to_owned());
                    }
                }
            }
        }
    }

    let mut trail: Vec<Value> = Vec::new();
    let mut round_num: u32 = 0;
    let mut last_result: Result<(TurnStatus, Option<RuntimeUsage>, String), ExternalFailure> =
        Err(ExternalFailure::simple(
            "external_runtime_turn_failed",
            "The external runtime did not complete the Turn",
        ));
    let mut last_model = primary_model.clone();
    let mut content = String::new();

    for (idx, candidate_model) in candidates.iter().enumerate() {
        // Skip sibling CLI candidates already known unhealthy in the unified
        // SupplyHealthAuthority (when other candidates or native fallback exist).
        if idx > 0
            && !super::external_runtime::is_external_runtime_admissible(
                &ctx.circuit_breaker.authority(),
                tenant_id,
                identity.owner_user_id,
                driver,
                subscription,
                candidate_model,
                now_unix_ms(),
            )
        {
            continue;
        }
        round_num = round_num.saturating_add(1);
        last_model = candidate_model.clone();
        content.clear();
        emit("round_start", json!({"roundNum": round_num}))?;

        let mut candidate_cfg = config.clone();
        candidate_cfg.insert("model".into(), json!(candidate_model));

        {
            let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
            guard.tools.clear();
            guard.event_error = None;
        }
        let mut emitted_thinking = false;
        let bridge_sink = Arc::clone(&sink);
        let bridge_store = Arc::clone(&store);
        let bridge_cancel = cancel.clone();
        let bridge_round_num = round_num;
        let bridge_cb: external_mcp_bridge::BridgeEventCallback = Arc::new(move |ev| {
            if bridge_cancel.is_cancelled() {
                return;
            }
            let mut guard = bridge_sink.lock().unwrap_or_else(|e| e.into_inner());
            if guard.event_error.is_some() {
                return;
            }
            let now_ts = now_unix_ms() as f64;
            match ev {
                ExternalMcpToolEvent::Started {
                    tool_call_id,
                    tool_name,
                    arguments,
                    arguments_preview,
                } => {
                    let tool_rn = guard.tools.tool_round_for(&tool_call_id);
                    let query = tool_query_from_args(
                        &tool_name,
                        Some(arguments.as_str()),
                        &arguments_preview,
                    );
                    let start_fields = json!({
                        "origin": "tofu_tool",
                        "roundNum": tool_rn,
                        "llmRound": i64::from(bridge_round_num.saturating_sub(1)),
                        "toolCallId": tool_call_id,
                        "toolName": tool_name,
                        "toolArgs": arguments,
                        "query": query,
                        "status": "searching",
                        "tStart": now_ts,
                    });
                    if let Ok(event) = guard.emitter.emit("tool_start", start_fields) {
                        if let Err(error) = bridge_store.record_events(std::slice::from_ref(&event))
                        {
                            guard.event_error = Some(error);
                            bridge_cancel.cancel("storage_failed");
                        }
                    }
                }
                ExternalMcpToolEvent::Completed {
                    tool_call_id,
                    tool_name,
                    arguments,
                    arguments_preview,
                    output,
                    is_error,
                } => {
                    let tool_rn = guard.tools.tool_round_for(&tool_call_id);
                    let query = tool_query_from_args(
                        &tool_name,
                        Some(arguments.as_str()),
                        &arguments_preview,
                    );
                    let complete_fields = json!({
                        "origin": "tofu_tool",
                        "roundNum": tool_rn,
                        "llmRound": i64::from(bridge_round_num.saturating_sub(1)),
                        "toolCallId": tool_call_id,
                        "toolName": tool_name,
                        "toolArgs": arguments,
                        "query": query,
                        "status": if is_error { "error" } else { "done" },
                        "toolContent": output,
                        "isError": is_error,
                        "tEnd": now_ts,
                    });
                    if let Ok(event) = guard.emitter.emit("tool_complete", complete_fields) {
                        if let Err(error) = bridge_store.record_events(std::slice::from_ref(&event))
                        {
                            guard.event_error = Some(error);
                            bridge_cancel.cancel("storage_failed");
                        }
                    }
                }
            }
        });

        let result = execute(
            ctx,
            identity,
            claim,
            &candidate_cfg,
            turn,
            cancel,
            Some(bridge_cb),
            &mut |event| {
                if cancel.is_cancelled() {
                    return;
                }
                if sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .event_error
                    .is_some()
                {
                    return;
                }
                if matches!(event.kind, EventKind::ToolCall | EventKind::Plan) {
                    let now_ts = now_unix_ms() as f64;
                    let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                    let updates = guard.tools.apply_event(event, round_num, now_ts);
                    for (kind, fields) in updates {
                        match guard.emitter.emit(kind, fields) {
                            Ok(ev) => {
                                if let Err(error) = store.record_events(std::slice::from_ref(&ev)) {
                                    guard.event_error = Some(error);
                                    cancel.cancel("storage_failed");
                                    return;
                                }
                            }
                            Err(_) => {
                                guard.event_error = Some(failure(
                                    "external_runtime_protocol_error",
                                    "Invalid Antigravity Turn event",
                                ));
                                cancel.cancel("storage_failed");
                                return;
                            }
                        }
                    }
                    return;
                }
                let Some(text) = event.payload["text"]
                    .as_str()
                    .or_else(|| event.payload["delta"].as_str())
                    .filter(|text| !text.is_empty())
                else {
                    return;
                };
                let fields = match event.kind {
                    EventKind::AgentMessageDelta => json!({"content":text}),
                    EventKind::Reasoning => json!({"thinking":text}),
                    _ => return,
                };
                if let Err(error) = emit("delta", fields) {
                    sink.lock().unwrap_or_else(|e| e.into_inner()).event_error = Some(error);
                    cancel.cancel("storage_failed");
                } else if event.kind == EventKind::AgentMessageDelta {
                    content.push_str(text);
                } else if event.kind == EventKind::Reasoning {
                    emitted_thinking = true;
                }
            },
        );
        if let Some(error) = sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .event_error
            .take()
        {
            return Err(error);
        }
        if let Ok((TurnStatus::Completed, _, ref final_text)) = result {
            if content.is_empty() && !final_text.is_empty() {
                emit("delta", json!({"content": final_text}))?;
                content.push_str(final_text);
            }
        }

        // User cancellation: stop immediately, NEVER failover!
        if cancel.is_cancelled() || matches!(result, Ok((TurnStatus::Cancelled, _, _))) {
            last_result = result;
            break;
        }

        // Healthy non-empty completion: mark external CLI supply healthy in BOTH
        // SupplyHealthAuthority and durable ledger (self-healing!) and settle.
        let empty_output = matches!(result, Ok((TurnStatus::Completed, _, _)))
            && content.trim().is_empty()
            && worker;
        if matches!(result, Ok((TurnStatus::Completed, _, _))) && !empty_output {
            super::external_runtime::record_external_runtime_success(
                &ctx.circuit_breaker.authority(),
                &ctx.client,
                tenant_id,
                identity.owner_user_id,
                driver,
                subscription,
                candidate_model,
                now_unix_ms(),
            );
            last_result = result;
            break;
        }

        // Failure or empty output on external CLI supply: classify through the
        // single unified external_runtime bridge and record in SupplyHealthAuthority!
        let err = if empty_output {
            ExternalFailure::simple(
                "external_runtime_empty_output",
                format!("{subscription} external CLI completed with empty output"),
            )
        } else {
            result.err().unwrap_or_else(|| {
                ExternalFailure::simple(
                    "external_runtime_turn_failed",
                    "The external runtime did not complete the Turn",
                )
            })
        };
        let now_ms = now_unix_ms();
        let (verdict, failure_class) = super::external_runtime::record_external_runtime_failure(
            &ctx.circuit_breaker.authority(),
            &ctx.client,
            tenant_id,
            identity.owner_user_id,
            driver,
            subscription,
            candidate_model,
            &err.code,
            &err.message,
            err.retry_after_ms,
            now_ms,
        );
        eprintln!(
            "tofu-engine serve: attempt {} external runtime error owner={} conversation_id={} turn_id={} task_id={} driver={} subscription={} model={} kind={} raw_kind={} rpc_code={:?} retry_after_ms={:?} retryable={} verdict_class={} detail={}",
            identity.attempt_id,
            identity.owner_user_id,
            identity.conversation_id,
            identity.turn_id,
            identity.task_id,
            driver,
            subscription,
            candidate_model,
            err.code,
            err.raw_kind,
            err.rpc_code,
            err.retry_after_ms,
            err.retryable,
            verdict.class.as_str(),
            err.message,
        );
        trail.push(json!({
            "runtime": driver,
            "model": candidate_model,
            "failure_class": verdict.class.as_str(),
            "code": err.code,
            "detail": err.message,
        }));

        let allows_failover = verdict.class.allows_cross_model_failover()
            && failure_class.allows_automatic_failover();
        if auto_fallback_enabled && allows_failover {
            let worktree_cwd = resolve_workspace_for_handoff(config).unwrap_or("");
            let wt_status = worktree_porcelain_status(worktree_cwd);
            let next_free = candidates.get(idx + 1..).and_then(|slice| {
                slice.iter().find(|cand| {
                    super::external_runtime::is_external_runtime_admissible(
                        &ctx.circuit_breaker.authority(),
                        tenant_id,
                        identity.owner_user_id,
                        driver,
                        subscription,
                        cand,
                        now_ms,
                    )
                })
            });
            if wt_status.is_empty() {
                if let Some(next_model) = next_free {
                    if !content.is_empty() || emitted_thinking {
                        let _ = emit(
                            "delta_reset",
                            json!({
                                "roundNum": round_num,
                                "discard": true,
                                "contentEpoch": round_num,
                            }),
                        );
                    }
                    let detail_suffix = err.message.trim();
                    let reason = if detail_suffix.is_empty() {
                        format!("free_rotation:{}", verdict.class.as_str())
                    } else {
                        format!(
                            "{}: [local_cli:{subscription}] {detail_suffix}",
                            verdict.class.as_str()
                        )
                        .chars()
                        .take(super::super::fallback::FALLBACK_REASON_CHAR_LIMIT)
                        .collect()
                    };
                    let _ = emit(
                        "model_fallback",
                        json!({
                            "fallbackFrom": candidate_model,
                            "fallbackModel": next_model,
                            "fallbackKind": verdict.class.as_str(),
                            "fallbackReason": reason,
                            "fromProvider": format!("local_cli:{subscription}"),
                            "toProvider": format!("local_cli:{subscription}"),
                        }),
                    );
                    let _ = emit(
                        "round_end",
                        json!({"roundNum": round_num, "reason": "fallback"}),
                    );
                    continue;
                }
            }
            let resolved_native = native_fallback_model.clone().or_else(|| {
                super::external_runtime::resolve_dynamic_native_fallback(
                    ctx,
                    config,
                    candidate_model,
                )
            });
            if let Some(native_model) = resolved_native {
                if !content.is_empty() || emitted_thinking {
                    let _ = emit(
                        "delta_reset",
                        json!({
                            "roundNum": round_num,
                            "discard": true,
                            "contentEpoch": round_num,
                        }),
                    );
                }
                let detail_suffix = err.message.trim();
                let reason = if detail_suffix.is_empty() {
                    format!("external_cli_failover:{}", verdict.class.as_str())
                } else {
                    format!(
                        "{}: [local_cli:{subscription}] {detail_suffix}",
                        verdict.class.as_str()
                    )
                    .chars()
                    .take(super::super::fallback::FALLBACK_REASON_CHAR_LIMIT)
                    .collect()
                };
                let _ = emit(
                    "model_fallback",
                    json!({
                        "fallbackFrom": candidate_model,
                        "fallbackModel": native_model,
                        "fallbackKind": verdict.class.as_str(),
                        "fallbackReason": reason,
                        "fromProvider": format!("local_cli:{subscription}"),
                    }),
                );
                let _ = emit(
                    "round_end",
                    json!({"roundNum": round_num, "reason": "fallback"}),
                );
                let next_seq = i64::try_from(projection.current_next_sequence())
                    .unwrap_or(i64::MAX)
                    .max(1);
                let sink_next_tool_round = sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .tools
                    .next_tool_round_num;
                let handoff = ExternalFailoverHandoff {
                    projection: Arc::clone(&projection),
                    next_seq,
                    completed_rounds: round_num,
                    next_tool_round_num: u32::try_from(sink_next_tool_round.max(1)).unwrap_or(1),
                };
                return Ok(ExternalRunOutcome::FallbackToNative {
                    native_model,
                    trail,
                    worktree_status: wt_status,
                    handoff,
                });
            }
        }

        last_result = Err(err);
        break;
    }

    let model = last_model.as_str();
    let usage = match &last_result {
        Ok((_, usage, _)) => usage.clone(),
        Err(_) => None,
    };
    let usage_fields = |terminal: &mut Value| {
        if let Some(usage) = &usage {
            let mut u = serde_json::Map::new();
            if let Some(v) = usage.input_tokens {
                u.insert("inputTokens".into(), json!(v));
                u.insert("prompt_tokens".into(), json!(v));
            }
            if let Some(v) = usage.output_tokens {
                u.insert("outputTokens".into(), json!(v));
                u.insert("completion_tokens".into(), json!(v));
            }
            if let Some(v) = usage.total_tokens {
                u.insert("totalTokens".into(), json!(v));
                u.insert("total_tokens".into(), json!(v));
            }
            if let Some(v) = usage.cost_usd {
                u.insert("costUsd".into(), json!(v));
                u.insert("cost_usd".into(), json!(v));
            }
            terminal["usage"] = Value::Object(u);
        }
    };
    if let Some(ref ext_usage) = usage {
        let mut usage_obj = serde_json::Map::new();
        let tok_in = ext_usage.input_tokens.unwrap_or(0);
        let tok_out = ext_usage.output_tokens.unwrap_or(0);
        if let Some(v) = ext_usage.input_tokens {
            usage_obj.insert("prompt_tokens".into(), json!(v));
            usage_obj.insert("inputTokens".into(), json!(v));
        }
        if let Some(v) = ext_usage.output_tokens {
            usage_obj.insert("completion_tokens".into(), json!(v));
            usage_obj.insert("outputTokens".into(), json!(v));
        }
        if let Some(v) = ext_usage.total_tokens {
            usage_obj.insert("total_tokens".into(), json!(v));
            usage_obj.insert("totalTokens".into(), json!(v));
        }
        if let Some(v) = ext_usage.cost_usd {
            usage_obj.insert("cost_usd".into(), json!(v));
            usage_obj.insert("costUsd".into(), json!(v));
        }
        if !usage_obj.is_empty() {
            let _ = emit(
                "round_usage",
                json!({
                    "usage": Value::Object(usage_obj),
                    "roundNum": round_num,
                    "model": model,
                    "tag": format!("R{round_num}"),
                    "turn": "",
                    "tokensIn": tok_in,
                    "tokensOut": tok_out,
                }),
            );
        }
    }
    let (terminal, status, settlement_status, reason, error) = match last_result {
        _ if cancel.is_cancelled() || matches!(last_result, Ok((TurnStatus::Cancelled, _, _))) => {
            let done = settlement::stop_done_event(
                &cancel.reason().unwrap_or_default(),
                "user",
                "",
                model,
            );
            let mut terminal = serde_json::to_value(done).map_err(|err| {
                failure(
                    "external_runtime_protocol_error",
                    format!("Failed serializing Antigravity cancellation event: {err}"),
                )
            })?;
            usage_fields(&mut terminal);
            (terminal, "cancelled", "aborted", "aborted", json!({}))
        }
        Ok((TurnStatus::Completed, _, _)) => {
            let mut terminal = json!({"finishReason":"stop","model":model});
            usage_fields(&mut terminal);
            (terminal, "succeeded", "done", "complete", json!({}))
        }
        Ok(_) | Err(_) => {
            let error = last_result.err().unwrap_or_else(|| {
                ExternalFailure::simple(
                    "external_runtime_turn_failed",
                    "The external runtime did not complete the Turn",
                )
            });
            let mut err_obj = Map::new();
            err_obj.insert("kind".into(), json!(error.code));
            err_obj.insert("detail".into(), json!(error.message));
            if !error.hint.is_empty() {
                err_obj.insert("hint".into(), json!(error.hint));
            }
            err_obj.insert("retryable".into(), json!(error.retryable));
            if let Some(secs) = error
                .retry_after_ms
                .filter(|ms| *ms > 0)
                .map(|ms| ms.div_ceil(1_000))
            {
                err_obj.insert("retryAfterSeconds".into(), json!(secs));
                let resets_at = (now_unix_ms() / 1_000).saturating_add(secs);
                err_obj.insert("resetsAt".into(), json!(resets_at));
            }
            (
                json!({"finishReason":"error","model":model,"error":Value::Object(err_obj)}),
                "failed",
                "error",
                "error",
                json!({"code":error.code,"message":error.message}),
            )
        }
    };
    emit(
        "round_end",
        json!({"roundNum": round_num, "reason": reason}),
    )?;
    let event = sink
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .emitter
        .emit("done", terminal)
        .map_err(|_| {
            failure(
                "external_runtime_protocol_error",
                "Invalid Antigravity completion event",
            )
        })?;
    let mut settlement = TurnSettlement::new();
    settlement
        .propose(TerminalCandidate {
            kind: settlement::TerminalKind::Done,
            event,
            projection: json!({"turnId":identity.turn_id,"attemptId":identity.attempt_id,
            "status":settlement_status,"content":content}),
        })
        .expect("fresh Antigravity settlement");
    loop {
        match settlement.commit(store.as_ref(), &super::super::ports::NullEventSink) {
            Ok(_) => break,
            Err(settlement::CommitError::Store(error))
                if error.transient && !cancel.is_cancelled() =>
            {
                std::thread::yield_now();
                continue;
            }
            Err(settlement::CommitError::Store(error)) => return Err(error),
            Err(_) => {
                return Err(failure(
                    "external_runtime_protocol_error",
                    "Could not settle the Antigravity Turn",
                ))
            }
        }
    }
    Ok(ExternalRunOutcome::Settled(status, error, content))
}

fn raw_tool_args(payload: &Value) -> Option<String> {
    let raw = payload
        .get("raw_input")
        .or_else(|| payload.get("rawInput"))
        .or_else(|| payload.get("arguments"))
        .or_else(|| payload.get("input"))
        .or_else(|| payload.get("toolArgs"))?;
    match raw {
        Value::Null => None,
        Value::String(text) if text.trim().is_empty() => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

fn same_serialized_tool_args(previous: &str, incoming: &str) -> bool {
    if previous == incoming {
        return true;
    }
    match (
        serde_json::from_str::<Value>(previous),
        serde_json::from_str::<Value>(incoming),
    ) {
        (Ok(previous), Ok(incoming)) => previous == incoming,
        _ => false,
    }
}

fn inferred_acp_tool_name(payload: &Value) -> Option<&'static str> {
    let arguments =
        raw_tool_args(payload).and_then(|args| serde_json::from_str::<Value>(&args).ok());
    let has_arg = |key: &str| {
        arguments
            .as_ref()
            .and_then(|args| args.get(key))
            .is_some_and(|value| !value.is_null())
    };
    match payload["kind"].as_str().map(str::trim) {
        Some("execute") => Some(if has_arg("code") {
            "code_exec"
        } else {
            "run_command"
        }),
        Some("read") => Some("read_file"),
        Some("edit") => Some("edit_file"),
        Some("delete") => Some("delete_file"),
        Some("move") => Some("move_file"),
        Some(_) => None,
        None if has_arg("command") => Some("run_command"),
        None if has_arg("code") => Some("code_exec"),
        None => None,
    }
}

fn tool_query_from_args(tool_name: &str, tool_args: Option<&str>, fallback: &str) -> String {
    let Some(args) = tool_args else {
        return fallback.to_owned();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(args) else {
        return fallback.to_owned();
    };
    if !parsed.is_object() {
        return fallback.to_owned();
    }
    let display = tofu_tasks::tool_display::format_tool_start(tool_name, &parsed);
    if display.query.trim().is_empty() {
        fallback.to_owned()
    } else {
        display.query
    }
}

fn external_tool_result_text(payload: &Value) -> String {
    for key in ["output", "result"] {
        if let Some(text) = payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return text.to_owned();
        }
    }
    if let Some(raw) = payload
        .get("raw_output")
        .or_else(|| payload.get("rawOutput"))
    {
        if let Some(text) = raw
            .get("output")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return text.to_owned();
        }
        if let Some(text) = raw.as_str().filter(|text| !text.is_empty()) {
            return text.to_owned();
        }
    }
    match payload.get("content") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| {
                        item.get("content")
                            .and_then(|inner| inner.get("text"))
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                    })
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_worker_config_without_optional_keys_never_panics() {
        let mut plain = Map::new();
        plain.insert("model".into(), json!("opencode/muse-ember-1.1-free"));
        assert_eq!(resolve_workspace_for_handoff(&plain), None);
        assert!(!is_worker(&Value::Object(plain.clone())));

        let mut project_cfg = plain.clone();
        project_cfg.insert("projectPath".into(), json!("/tmp/demo-project"));
        assert_eq!(
            resolve_workspace_for_handoff(&project_cfg),
            Some("/tmp/demo-project")
        );

        let mut worker_cfg = project_cfg;
        worker_cfg.insert(
            "_delegatedWorkerScope".into(),
            json!({"workspace": "/tmp/worker-tree"}),
        );
        assert_eq!(
            resolve_workspace_for_handoff(&worker_cfg),
            Some("/tmp/worker-tree")
        );
    }

    #[test]
    fn selection_recognizes_opencode_and_antigravity_runtimes() {
        let oc = json!({
            "externalRuntime": {
                "runtime": "opencode_acp",
                "subscription": "opencode",
                "candidateModels": ["opencode/minimax-m2.5-free", "opencode/nemotron-3-super-free"],
                "nativeFallbackModel": "gpt-5.4",
                "autoFallbackOnFreeFailure": true
            }
        });
        assert_eq!(selection(&oc), Some(("opencode_acp", "opencode")));

        let ag = json!({
            "externalRuntime": {
                "runtime": "acp",
                "subscription": "antigravity"
            }
        });
        assert_eq!(selection(&ag), Some(("acp", "antigravity")));

        let codex = json!({
            "externalRuntime": {
                "runtime": "codex_app_server",
                "subscription": "codex"
            }
        });
        assert_eq!(selection(&codex), Some(("codex_app_server", "codex")));

        let claude = json!({
            "externalRuntime": {
                "runtime": "claude_code",
                "subscription": "claude"
            }
        });
        assert_eq!(selection(&claude), Some(("claude_code", "claude")));
        assert_eq!(selection(&json!({})), None);
    }

    #[test]
    fn external_runtime_worker_rework_and_resume_admission_keeps_coordinator_gate_strict() {
        let base_worker = json!({
            "sessionRole": "task_worker_l2",
            "model": "gpt-5.3-codex",
            "externalRuntime": {
                "runtime": "codex_app_server",
                "subscription": "codex"
            },
            "_delegatedWorkerScope": {
                "assignmentId": "asgn-1",
                "parentConversationId": "conv-lead",
                "owner": 1,
                "readOnly": false
            }
        });
        assert!(is_worker(&base_worker));

        // CamelCase / omitted role on a delegated worker with `_delegatedWorkerScope`
        // is also recognized cleanly.
        let mut camel_role = base_worker.clone();
        camel_role["sessionRole"] = json!("L2");
        assert!(is_worker(&camel_role));
        let mut omitted_role = base_worker.clone();
        omitted_role.as_object_mut().unwrap().remove("sessionRole");
        assert!(is_worker(&omitted_role));

        // Follow-up/rework turn carrying `_coordinatorSource` and restart-resumed
        // turn carrying `_resumeSource` are admitted for delegated workers.
        let mut rework = base_worker.as_object().unwrap().clone();
        rework.insert(
            "_coordinatorSource".into(),
            json!({"conversationId": "conv-lead", "kind": "rework"}),
        );
        rework.insert(
            "_resumeSource".into(),
            json!({"attemptId": "att-prev", "reason": "server_restart"}),
        );
        assert!(
            !external_runtime_policy_blocked(&rework, true),
            "delegated worker rework/resume with _coordinatorSource/_resumeSource must be admitted"
        );

        // Non-workers (interactive chats / Coordinators) MUST still be blocked when
        // carrying `_coordinatorSource` or `_resumeSource`.
        assert!(
            external_runtime_policy_blocked(&rework, false),
            "non-worker with _coordinatorSource/_resumeSource must remain blocked"
        );
        let mut coord_only = Map::new();
        coord_only.insert("_coordinatorSource".into(), json!(true));
        assert!(external_runtime_policy_blocked(&coord_only, false));

        // Even delegated workers remain blocked for scheduled/autopilot/coordinator-report scopes.
        for (k, v) in [
            ("_scheduledJob", json!({"id": "sched-1"})),
            ("autopilot", json!(true)),
            (COORDINATOR_REPORT_SCOPE, json!({"projectPath": "/repo"})),
        ] {
            let mut bad = base_worker.as_object().unwrap().clone();
            bad.insert(k.into(), v);
            assert!(
                external_runtime_policy_blocked(&bad, true),
                "worker carrying {k} must stay blocked"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_and_claude_dispatch_with_mock_binaries_pooling_and_session_transitions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "tofu-ext-runtime-dispatch-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let ws1 = dir.join("ws1");
        let ws2 = dir.join("ws2");
        std::fs::create_dir_all(&ws1).unwrap();
        std::fs::create_dir_all(&ws2).unwrap();

        let write_script = |name: &str, body: &str| -> String {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path.to_string_lossy().into_owned()
        };

        // Deterministic fake Codex app-server v2 (pure POSIX sh, zero external CLI).
        let fake_codex = write_script(
            "fake-codex.sh",
            r#"thr_seq=0
turn_seq=0
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"serverInfo":{"name":"fake-codex"}}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      thr_seq=$((thr_seq + 1))
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"thr_%s"},"model":"gpt-5.3-codex","modelProvider":"codex"}}\n' "$id" "$thr_seq"
      ;;
    *'"method":"thread/read"'*)
      req_thr=$(printf '%s\n' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$id" "$req_thr"
      ;;
    *'"method":"thread/resume"'*)
      req_thr=$(printf '%s\n' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$id" "$req_thr"
      ;;
    *'"method":"turn/start"'*)
      turn_seq=$((turn_seq + 1))
      req_thr=$(printf '%s\n' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      req_model=$(printf '%s\n' "$line" | sed -n 's/.*"model":"\([^"]*\)".*/\1/p')
      turn_id="turn_${turn_seq}"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"%s"}}}\n' "$id" "$turn_id"
      printf '{"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"%s","turnId":"%s"}}\n' "$req_thr" "$turn_id"
      printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","delta":"codex:%s:%s:%s"}}\n' "$req_thr" "$turn_id" "$req_thr" "$turn_id" "$req_model"
      printf '{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"%s","turnId":"%s","tokenUsage":{"last":{"inputTokens":42,"outputTokens":18,"totalTokens":60}}}}\n' "$req_thr" "$turn_id"
      printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turnId":"%s","turn":{"id":"%s","status":"completed"}}}\n' "$req_thr" "$turn_id" "$turn_id"
      ;;
    *'"method":"thread/unsubscribe"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
  esac
done"#,
        );

        let claude_args_log = dir.join("claude-args.log");
        let fake_claude = write_script(
            "fake-claude.sh",
            &format!(
                r#"printf '%s\n---\n' "$*" >> "{}"
resumed=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then resumed="$a"; fi
  prev="$a"
done
if [ -n "$resumed" ]; then
  sid="$resumed"
else
  sid="cl-sess-fresh-$$"
fi
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$sid"
printf '{{"type":"stream_event","session_id":"%s","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"claude:%s"}}}}}}\n' "$sid" "$sid"
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"claude:%s","total_cost_usd":0.002,"usage":{{"input_tokens":50,"output_tokens":10}}}}\n' "$sid" "$sid"
"#,
                claude_args_log.display()
            ),
        );

        let coord = ExternalSessionCoordinator::new();
        let ws1_str = ws1.to_string_lossy().into_owned();
        let ws2_str = ws2.to_string_lossy().into_owned();
        let cancel = CancelToken::new();

        // ── Codex Turn 1: fresh session, spawns pooled daemon ────────────────
        let mut deltas = Vec::new();
        let r1 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "codex_app_server",
                    subscription: "codex",
                    owner_id: "1".into(),
                    conversation_id: "conv-codex",
                    turn_id: "t1",
                    cwd: &ws1_str,
                    model: "gpt-5.3-codex",
                    prompt_only: "hello 1",
                    full_handoff_text: "HANDOFF\nhello 1",
                    system_prompt: "be terse",
                    approval_policy: "never",
                    executable: &fake_codex,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |ev| {
                    if ev.kind == EventKind::AgentMessageDelta {
                        if let Some(t) = ev.payload["text"].as_str() {
                            deltas.push(t.to_owned());
                        }
                    }
                },
            )
            .expect("codex turn 1 succeeds");
        assert_eq!(r1.status, TurnStatus::Completed);
        assert_eq!(
            r1.transition,
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::FullSummary,
                resume_external_session_id: String::new(),
                since_turn_id: String::new(),
            }
        );
        assert_eq!(r1.external_session_id, "thr_1");
        assert_eq!(r1.text, "codex:thr_1:turn_1:gpt-5.3-codex");
        assert_eq!(r1.usage.as_ref().and_then(|u| u.total_tokens), Some(60));
        assert_eq!(deltas, vec!["codex:thr_1:turn_1:gpt-5.3-codex"]);
        assert_eq!(coord.codex_live_daemon_count(), 1);
        assert_eq!(
            coord
                .stored_binding("1", "conv-codex", "codex_app_server", "codex")
                .map(|b| (b.external_session_id, b.last_committed_turn_id)),
            Some(("thr_1".into(), "t1".into()))
        );

        // ── Codex Turn 2: identical params -> Reuse same daemon & thread ─────
        let r2 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "codex_app_server",
                    subscription: "codex",
                    owner_id: "1".into(),
                    conversation_id: "conv-codex",
                    turn_id: "t2",
                    cwd: &ws1_str,
                    model: "gpt-5.3-codex",
                    prompt_only: "hello 2",
                    full_handoff_text: "HANDOFF\nhello 2",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: &fake_codex,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("codex turn 2 succeeds");
        assert_eq!(r2.transition, SessionTransition::Reuse);
        assert_eq!(r2.external_session_id, "thr_1");
        assert_eq!(r2.text, "codex:thr_1:turn_2:gpt-5.3-codex");
        assert_eq!(coord.codex_live_daemon_count(), 1);

        // ── Codex Turn 3: model change -> SwitchModelInSession ───────────────
        let r3 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "codex_app_server",
                    subscription: "codex",
                    owner_id: "1".into(),
                    conversation_id: "conv-codex",
                    turn_id: "t3",
                    cwd: &ws1_str,
                    model: "gpt-5.4",
                    prompt_only: "hello 3",
                    full_handoff_text: "HANDOFF\nhello 3",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: &fake_codex,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("codex turn 3 succeeds");
        assert_eq!(r3.transition, SessionTransition::SwitchModelInSession);
        assert_eq!(r3.external_session_id, "thr_1");
        assert_eq!(r3.text, "codex:thr_1:turn_3:gpt-5.4");

        // ── Codex Turn 4: workspace change -> reset to fresh thread ──────────
        let r4 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "codex_app_server",
                    subscription: "codex",
                    owner_id: "1".into(),
                    conversation_id: "conv-codex",
                    turn_id: "t4",
                    cwd: &ws2_str,
                    model: "gpt-5.4",
                    prompt_only: "hello 4",
                    full_handoff_text: "HANDOFF\nhello 4",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: &fake_codex,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("codex turn 4 succeeds");
        assert_eq!(
            r4.transition,
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::FullSummary,
                resume_external_session_id: String::new(),
                since_turn_id: String::new(),
            }
        );
        assert_eq!(r4.external_session_id, "thr_2");

        // ── Codex Turn 5: distinct owner spawns isolated daemon ──────────────
        let r5 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "codex_app_server",
                    subscription: "codex",
                    owner_id: "2".into(),
                    conversation_id: "conv-owner2",
                    turn_id: "t5",
                    cwd: &ws1_str,
                    model: "gpt-5.3-codex",
                    prompt_only: "owner 2",
                    full_handoff_text: "owner 2",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: &fake_codex,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("owner 2 codex turn succeeds");
        assert_eq!(r5.status, TurnStatus::Completed);
        assert_eq!(coord.codex_live_daemon_count(), 2);

        // ── Claude Code Turn 1 -> fresh; Turn 2 -> Reuse (--resume); Turn 3 ws2 -> reset ──
        let claude_opts = BTreeMap::from([("use_systemd_scope".to_owned(), json!(false))]);
        let mut cl_deltas = Vec::new();
        let c1 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "claude_code",
                    subscription: "claude",
                    owner_id: "1".into(),
                    conversation_id: "conv-claude",
                    turn_id: "ct1",
                    cwd: &ws1_str,
                    model: "claude-sonnet-4-6",
                    prompt_only: "first claude prompt",
                    full_handoff_text: "HANDOFF\nfirst claude prompt",
                    system_prompt: "audit strictly",
                    approval_policy: "never",
                    executable: &fake_claude,
                    options: claude_opts.clone(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |ev| {
                    if ev.kind == EventKind::AgentMessageDelta {
                        if let Some(t) = ev.payload["delta"].as_str() {
                            cl_deltas.push(t.to_owned());
                        }
                    }
                },
            )
            .expect("claude turn 1 succeeds");
        assert_eq!(c1.status, TurnStatus::Completed);
        assert_eq!(
            c1.transition,
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::FullSummary,
                resume_external_session_id: String::new(),
                since_turn_id: String::new(),
            }
        );
        let first_claude_sid = c1.external_session_id.clone();
        assert!(first_claude_sid.starts_with("cl-sess-fresh-"));
        assert_eq!(cl_deltas, vec![format!("claude:{first_claude_sid}")]);
        assert_eq!(c1.usage.as_ref().and_then(|u| u.input_tokens), Some(50));

        let c2 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "claude_code",
                    subscription: "claude",
                    owner_id: "1".into(),
                    conversation_id: "conv-claude",
                    turn_id: "ct2",
                    cwd: &ws1_str,
                    model: "claude-sonnet-4-6",
                    prompt_only: "second claude prompt",
                    full_handoff_text: "HANDOFF\nsecond claude prompt",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: &fake_claude,
                    options: claude_opts.clone(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("claude turn 2 succeeds");
        assert_eq!(c2.transition, SessionTransition::Reuse);
        assert_eq!(c2.external_session_id, first_claude_sid);

        let c3 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "claude_code",
                    subscription: "claude",
                    owner_id: "1".into(),
                    conversation_id: "conv-claude",
                    turn_id: "ct3",
                    cwd: &ws2_str,
                    model: "claude-sonnet-4-6",
                    prompt_only: "workspace switched",
                    full_handoff_text: "HANDOFF\nworkspace switched",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: &fake_claude,
                    options: claude_opts,
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("claude turn 3 succeeds");
        assert_eq!(
            c3.transition,
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::FullSummary,
                resume_external_session_id: String::new(),
                since_turn_id: String::new(),
            }
        );
        assert_ne!(c3.external_session_id, first_claude_sid);

        let logged_args = std::fs::read_to_string(&claude_args_log).unwrap();
        assert!(
            logged_args.contains(&format!("--resume {first_claude_sid}")),
            "expected turn 2 to pass --resume {first_claude_sid}, got:\n{logged_args}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_porcelain_status_times_out_hanging_stub() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("git-hang.pid");
        let stub = dir.path().join("hang-git.sh");
        let content = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            pid_file.display()
        );
        let mut writer = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                stub.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());

        let cwd = dir.path().to_str().unwrap().to_owned();
        let program = stub.to_str().unwrap().to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let _ = tx.send(worktree_porcelain_status_with(
                &program,
                &cwd,
                Duration::from_millis(150),
            ));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            if let Ok(pid) = fs::read_to_string(&pid_file) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", pid.trim()])
                    .status();
            }
            let _ = handle.join();
            panic!("worktree_porcelain_status_with did not time out hanging stub promptly");
        }
        let _ = handle.join();
        assert_eq!(outcome.unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn coordinator_dispatches_generic_acp_and_resumes_native_session_across_turns() {
        let dir = tempfile::tempdir().unwrap();
        let rpc_log = dir.path().join("acp-coord-rpc.jsonl");
        let stub = dir.path().join("fake-cmd-acp.sh");
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{rpc}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}}}}}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"acp-sess-42","configOptions":[{{"id":"model","category":"model","currentValue":"m-1","options":[{{"value":"m-1","name":"M1"}},{{"value":"m-2","name":"M2"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/resume"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"acp-sess-42","configOptions":[{{"id":"model","category":"model","currentValue":"m-1","options":[{{"value":"m-1","name":"M1"}},{{"value":"m-2","name":"M2"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/set_config_option"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"acp-sess-42","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"acp-ok"}}}}}}}}\n'
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done
"#,
            rpc = rpc_log.display(),
        );
        let mut writer = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                stub.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());

        // Registry selection recognizes all new ACP drivers and rejects cross-vendor mismatches.
        assert_eq!(
            selection(
                &json!({"externalRuntime": {"runtime": "command_code_acp", "subscription": "command_code"}})
            ),
            Some(("command_code_acp", "command_code"))
        );
        assert_eq!(
            selection(&json!({"externalRuntime": {"runtime": "qwen_acp"}})),
            Some(("qwen_acp", "qwen"))
        );
        assert_eq!(
            selection(&json!({"externalRuntime": {"runtime": "kiro_acp", "subscription": "kiro"}})),
            Some(("kiro_acp", "kiro"))
        );
        assert_eq!(
            selection(&json!({"externalRuntime": {"runtime": "acp", "subscription": "opencode"}})),
            None
        );

        let coord = ExternalSessionCoordinator::new();
        let cancel = CancelToken::new();
        let ws = dir.path().to_str().unwrap();
        let exe = stub.to_str().unwrap();

        let r1 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "command_code_acp",
                    subscription: "command_code",
                    owner_id: "1".into(),
                    conversation_id: "conv-acp-resume",
                    turn_id: "t1",
                    cwd: ws,
                    model: "m-1",
                    prompt_only: "turn one",
                    full_handoff_text: "FULL_HANDOFF_T1\nturn one",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: exe,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("turn 1 succeeds");
        assert_eq!(r1.status, TurnStatus::Completed);
        assert_eq!(r1.external_session_id, "acp-sess-42");

        // Turn 2 switches to m-2 on the same conversation -> resumes native session
        // and sends ONLY `turn two` (not `FULL_HANDOFF_T2`).
        let r2 = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "command_code_acp",
                    subscription: "command_code",
                    owner_id: "1".into(),
                    conversation_id: "conv-acp-resume",
                    turn_id: "t2",
                    cwd: ws,
                    model: "m-2",
                    prompt_only: "turn two",
                    full_handoff_text: "FULL_HANDOFF_T2\nturn two",
                    system_prompt: "",
                    approval_policy: "never",
                    executable: exe,
                    options: BTreeMap::new(),
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("turn 2 succeeds");
        assert_eq!(r2.status, TurnStatus::Completed);
        assert_eq!(r2.transition, SessionTransition::SwitchModelInSession);
        assert_eq!(r2.external_session_id, "acp-sess-42");

        let logged = std::fs::read_to_string(&rpc_log).unwrap();
        assert!(logged.contains("\"method\":\"session/resume\""));
        assert!(logged.contains("\"method\":\"session/set_config_option\""));
        assert!(logged.contains("FULL_HANDOFF_T1"));
        assert!(!logged.contains("FULL_HANDOFF_T2"));
    }

    #[cfg(unix)]
    #[test]
    fn mode_c_loopback_mcp_bridge_executes_authorized_tofu_tool_from_acp_agent() {
        use std::io::Write as _;

        struct FakeLeadToolPort {
            calls: Mutex<Vec<crate::engine::types::ToolCall>>,
        }
        impl crate::engine::ports::ToolPort for FakeLeadToolPort {
            fn effect_class(&self, _name: &str) -> crate::engine::types::EffectClass {
                crate::engine::types::EffectClass::Mutating
            }
            fn run(
                &self,
                call: &crate::engine::types::ToolCall,
                _cancel: &CancelToken,
            ) -> crate::engine::types::ToolRun {
                self.calls.lock().unwrap().push(call.clone());
                crate::engine::types::ToolRun::Finished {
                    output: format!("delegated-ok:{}", call.name),
                    is_error: false,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("fake-mode-c-acp");
        let bridge_log = dir.path().join("bridge-resp.log");
        let script = format!(
            r#"#!/bin/sh
mcp_url=""
mcp_auth=""
while IFS= read -r line; do
    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentInfo":{{"name":"fake-mode-c","version":"1.0"}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            mcp_url=$(printf '%s\n' "$line" | sed -n 's/.*"url":"\([^"]*\)".*/\1/p')
            mcp_auth=$(printf '%s\n' "$line" | sed -n 's/.*"value":"\(Bearer [^"]*\)".*/\1/p')
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"mode-c-1","configOptions":[{{"id":"model","category":"model","currentValue":"m-1","options":[{{"value":"m-1","name":"M1"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/set_config_option"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            resp=$(curl -sf -X POST -H "Authorization: $mcp_auth" -H "Content-Type: application/json" \
                -d '{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"delegate_project_work","arguments":{{"task":"mode-c-check"}}}}}}' \
                "$mcp_url")
            printf '%s\n' "$resp" > "{blog}"
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"mode-c-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"mode-c-complete"}}}}}}}}\n'
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done
"#,
            blog = bridge_log.display(),
        );
        let mut writer = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                stub.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());

        let tool_port = Arc::new(FakeLeadToolPort {
            calls: Mutex::new(Vec::new()),
        });
        let seen_events = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen_events);
        let tools = BTreeMap::from([(
            "delegate_project_work".to_owned(),
            external_mcp_bridge::BridgeToolSpec {
                name: "delegate_project_work".to_owned(),
                description: "Delegate work to a ToFu worker".to_owned(),
                input_schema: json!({"type": "object", "properties": {"task": {"type": "string"}}}),
            },
        )]);
        let cancel = CancelToken::new();
        let bridge = ExternalMcpBridge::start(
            tool_port.clone(),
            tools,
            cancel.clone(),
            Some(Arc::new(move |ev| {
                seen_cb.lock().unwrap().push(ev);
            })),
        )
        .expect("start Mode C bridge");
        let mut options = BTreeMap::new();
        bridge.inject_into_options("command_code_acp", &mut options);

        let coord = ExternalSessionCoordinator::new();
        let res = coord
            .dispatch_turn(
                &ExternalDispatchRequest {
                    driver: "command_code_acp",
                    subscription: "command_code",
                    owner_id: "1".into(),
                    conversation_id: "conv-mode-c",
                    turn_id: "t1",
                    cwd: dir.path().to_str().unwrap(),
                    model: "m-1",
                    prompt_only: "delegate task",
                    full_handoff_text: "delegate task",
                    system_prompt: &bridge.prompt_guidance(true),
                    approval_policy: "never",
                    executable: stub.to_str().unwrap(),
                    options,
                    local_images: Vec::new(),
                    turn_metadata: BTreeMap::new(),
                },
                &cancel,
                &mut |_| {},
            )
            .expect("Mode C ACP turn completes");
        assert_eq!(res.status, TurnStatus::Completed);
        assert_eq!(res.text, "mode-c-complete");

        let recorded_calls = tool_port.calls.lock().unwrap();
        assert_eq!(recorded_calls.len(), 1);
        assert_eq!(recorded_calls[0].name, "delegate_project_work");
        assert!(recorded_calls[0].arguments.contains("mode-c-check"));

        let bridge_resp = std::fs::read_to_string(&bridge_log).unwrap();
        assert!(
            bridge_resp.contains("delegated-ok:delegate_project_work"),
            "unexpected bridge resp: {bridge_resp}"
        );
        let evs = seen_events.lock().unwrap();
        assert_eq!(evs.len(), 2);
        assert!(matches!(evs[0], ExternalMcpToolEvent::Started { .. }));
        assert!(matches!(
            evs[1],
            ExternalMcpToolEvent::Completed {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn runtime_error_for_preserves_go_limit_hint_retry_after_and_rpc_code() {
        let go_err = runtime_error_for(
            "opencode",
            RuntimeError::unavailable_with_retry("go_limit_exceeded", Some(404_229_000)),
        );
        assert_eq!(go_err.code, "go_limit_exceeded");
        assert!(go_err.message.contains("4 天 16 小时"));
        assert!(go_err.hint.contains("Extra Usage"));
        assert!(!go_err.retryable);
        assert_eq!(go_err.retry_after_ms, Some(404_229_000));
        assert_eq!(go_err.raw_kind, "go_limit_exceeded");

        let rl_err = runtime_error_for(
            "opencode",
            RuntimeError::unavailable_with_retry("rate_limit_exceeded", Some(15_000)),
        );
        assert_eq!(rl_err.code, "ratelimit");
        assert!(rl_err.retryable);
        assert_eq!(rl_err.retry_after_ms, Some(15_000));

        let rpc_err = runtime_error_for("opencode", RuntimeError::Rpc { code: -32601 });
        assert_eq!(rpc_err.code, "external_runtime_unavailable");
        assert!(rpc_err.message.contains("code -32601"));
        assert_eq!(rpc_err.rpc_code, Some(-32601));
        assert!(!rpc_err.retryable);
    }
    #[test]
    fn acp_tool_payload_projects_recorded_arguments_query_and_output() {
        let payload = json!({
            "tool_call_id": "tc-1",
            "title": "$",
            "name": "run_command",
            "status": "completed",
            "raw_input": {"command": "echo hi"},
            "content": [{"type": "content", "content": {"type": "text", "text": "hi\n"}}],
            "raw_output": {"output": "hi\n", "isError": false}
        });
        let args = raw_tool_args(&payload).expect("rawInput serializes");
        assert_eq!(args, "{\"command\":\"echo hi\"}");
        assert_eq!(
            tool_query_from_args("run_command", Some(&args), "$"),
            "$ echo hi"
        );
        assert_eq!(external_tool_result_text(&payload), "hi\n");
        // ACP title-only prompt never replaces a recoverable native command.
        assert_eq!(tool_query_from_args("external_tool", None, "$"), "$");
    }

    fn acp_tool_event(payload: Value) -> RuntimeEvent {
        RuntimeEvent::new(EventKind::ToolCall, "turn-1", 1).with_payload(payload)
    }

    fn args_json(fields: &Value) -> Value {
        serde_json::from_str(fields["toolArgs"].as_str().expect("toolArgs string"))
            .expect("toolArgs JSON")
    }

    #[test]
    fn acp_sparse_tool_updates_merge_by_call_identity_and_preserve_missing_content() {
        let mut tracker = ExternalToolTracker::default();
        let a_start = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-a",
                "title": "$",
                "name": "run_command",
                "status": "in_progress",
                "raw_input": {"command": "echo hi"},
            })),
            1,
            100.0,
        );
        assert_eq!(a_start.len(), 1);
        assert_eq!(a_start[0].0, "tool_start");
        assert_eq!(a_start[0].1["roundNum"], 1);
        assert_eq!(a_start[0].1["toolName"], "run_command");
        assert_eq!(a_start[0].1["query"], "$ echo hi");
        assert_eq!(args_json(&a_start[0].1), json!({"command": "echo hi"}));

        // A later ACP tool_call without `name` infers its command name from
        // `kind` + rawInput instead of falling back to external_tool.
        let b_start = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-b",
                "title": "$",
                "kind": "execute",
                "status": "in_progress",
                "raw_input": {"command": "true"},
            })),
            1,
            101.0,
        );
        assert_eq!(b_start[0].0, "tool_start");
        assert_eq!(b_start[0].1["roundNum"], 2);
        assert_eq!(b_start[0].1["toolName"], "run_command");
        assert_eq!(b_start[0].1["query"], "$ true");

        let a_progress = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-a",
                "title": "$",
                "status": "in_progress",
            })),
            1,
            102.0,
        );
        assert_eq!(a_progress[0].0, "tool_progress");
        assert_eq!(a_progress[0].1["roundNum"], 1);
        assert_eq!(a_progress[0].1["toolName"], "run_command");
        assert_eq!(a_progress[0].1["query"], "$ echo hi");
        assert_eq!(args_json(&a_progress[0].1), json!({"command": "echo hi"}));
        assert_eq!(a_progress[0].1["status"], "searching");

        let b_complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-b",
                "title": "$",
                "status": "completed",
            })),
            1,
            103.0,
        );
        assert_eq!(b_complete[0].0, "tool_complete");
        assert_eq!(b_complete[0].1["roundNum"], 2);
        assert_eq!(b_complete[0].1["toolName"], "run_command");
        assert_eq!(b_complete[0].1["query"], "$ true");
        assert_eq!(args_json(&b_complete[0].1), json!({"command": "true"}));
        assert_eq!(b_complete[0].1["toolContent"], "");
        assert_eq!(b_complete[0].1["status"], "done");

        let a_complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-a",
                "title": "$",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "hi\n"}}],
                "raw_output": {"output": "hi\n", "isError": false},
            })),
            1,
            104.0,
        );
        assert_eq!(a_complete[0].0, "tool_complete");
        assert_eq!(a_complete[0].1["roundNum"], 1);
        assert_eq!(a_complete[0].1["toolName"], "run_command");
        assert_eq!(a_complete[0].1["query"], "$ echo hi");
        assert_eq!(args_json(&a_complete[0].1), json!({"command": "echo hi"}));
        assert_eq!(a_complete[0].1["toolContent"], "hi\n");

        let minimal_start = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-minimal",
                "title": "$",
                "status": "in_progress",
                "raw_input": {"command": "echo minimal"},
            })),
            1,
            105.0,
        );
        assert_eq!(minimal_start[0].0, "tool_start");
        assert_eq!(minimal_start[0].1["toolName"], "run_command");
        assert_eq!(minimal_start[0].1["query"], "$ echo minimal");
        assert_eq!(tracker.calls.len(), 3);
    }

    #[test]
    fn acp_sparse_tool_updates_preserve_earlier_content_and_clean_reused_call_ids() {
        let mut tracker = ExternalToolTracker::default();
        let partial_start = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-reuse",
                "title": "$",
                "name": "run_command",
                "status": "in_progress",
                "raw_input": {"command": "echo partial"},
            })),
            1,
            200.0,
        );
        let first_round = partial_start[0].1["roundNum"].as_i64().unwrap();
        let partial = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-reuse",
                "title": "$",
                "status": "in_progress",
                "content": [{"type": "content", "content": {"type": "text", "text": "partial\n"}}],
            })),
            1,
            201.0,
        );
        assert_eq!(partial[0].0, "tool_progress");
        let complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-reuse",
                "title": "$",
                "status": "completed",
            })),
            1,
            202.0,
        );
        assert_eq!(complete[0].1["toolName"], "run_command");
        assert_eq!(complete[0].1["toolContent"], "partial\n");

        // Reusing the same toolCallId starts a fresh occurrence with its own
        // round, name, arguments and result; stale state is replaced.
        let reused = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-reuse",
                "title": "$",
                "name": "read_file",
                "status": "in_progress",
                "raw_input": {"path": "AGENTS.md"},
            })),
            1,
            203.0,
        );
        assert_eq!(reused[0].0, "tool_start");
        let second_round = reused[0].1["roundNum"].as_i64().unwrap();
        assert_ne!(second_round, first_round);
        assert_eq!(reused[0].1["toolName"], "read_file");
        assert!(reused[0].1["query"].as_str().unwrap().contains("AGENTS.md"));
        assert_eq!(args_json(&reused[0].1), json!({"path": "AGENTS.md"}));
        assert!(!reused[0].1.to_string().contains("partial"));

        let sparse_progress = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-reuse",
                "title": "$",
                "status": "in_progress",
            })),
            1,
            204.0,
        );
        assert_eq!(sparse_progress[0].0, "tool_progress");
        assert_eq!(sparse_progress[0].1["roundNum"], second_round);
        assert_eq!(sparse_progress[0].1["toolName"], "read_file");
        assert!(sparse_progress[0].1["query"]
            .as_str()
            .unwrap()
            .contains("AGENTS.md"));

        let reused_complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-reuse",
                "title": "$",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "second\n"}}],
            })),
            1,
            205.0,
        );
        assert_eq!(reused_complete[0].0, "tool_complete");
        assert_eq!(reused_complete[0].1["toolName"], "read_file");
        assert_eq!(reused_complete[0].1["toolContent"], "second\n");
        assert_eq!(
            args_json(&reused_complete[0].1),
            json!({"path": "AGENTS.md"})
        );
        assert!(!reused_complete[0].1.to_string().contains("partial"));

        tracker.clear();
        assert!(tracker.calls.is_empty());
        assert!(tracker.rounds.is_empty());
    }

    #[test]
    fn acp_duplicate_terminal_update_with_same_identity_does_not_open_a_spurious_round() {
        let mut tracker = ExternalToolTracker::default();
        let start = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-dup",
                "title": "$",
                "kind": "execute",
                "status": "in_progress",
                "raw_input": {"command": "echo dup"},
            })),
            1,
            300.0,
        );
        assert_eq!(start[0].0, "tool_start");
        let round = start[0].1["roundNum"].as_i64().unwrap();
        let other = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-other",
                "title": "$",
                "kind": "execute",
                "status": "in_progress",
                "raw_input": {"command": "echo other"},
            })),
            1,
            301.0,
        );
        assert_eq!(other[0].0, "tool_start");
        let other_round = other[0].1["roundNum"].as_i64().unwrap();
        assert_ne!(other_round, round);
        let complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-dup",
                "title": "$",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "dup\n"}}],
                "raw_output": {"output": "dup\n", "isError": false},
            })),
            1,
            302.0,
        );
        assert_eq!(complete[0].0, "tool_complete");
        assert_eq!(complete[0].1["roundNum"], round);

        // The ACP peer repeats the terminal update with the same call ID,
        // rawInput, kind and name; it is the same occurrence, not a new round.
        let duplicate = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-dup",
                "title": "$",
                "kind": "execute",
                "name": "run_command",
                "status": "completed",
                "raw_input": {"command": "echo dup"},
                "content": [{"type": "content", "content": {"type": "text", "text": "dup\n"}}],
                "raw_output": {"output": "dup\n", "isError": false},
            })),
            1,
            303.0,
        );
        assert_eq!(duplicate.len(), 1, "{duplicate:?}");
        assert_eq!(duplicate[0].0, "tool_complete");
        assert_eq!(duplicate[0].1["roundNum"], round);
        assert_eq!(duplicate[0].1["toolName"], "run_command");
        assert_eq!(duplicate[0].1["query"], "$ echo dup");
        assert_eq!(args_json(&duplicate[0].1), json!({"command": "echo dup"}));
        assert_eq!(duplicate[0].1["toolContent"], "dup\n");
        assert_eq!(tracker.rounds.get("call-dup"), Some(&round));
        assert_eq!(tracker.rounds.get("call-other"), Some(&other_round));
        assert_eq!(tracker.calls.len(), 2);
    }

    #[test]
    fn acp_legitimate_new_tool_call_with_identical_args_gets_its_own_round() {
        let mut tracker = ExternalToolTracker::default();
        let first = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-same",
                "title": "$",
                "name": "run_command",
                "status": "in_progress",
                "raw_input": {"command": "echo same"},
            })),
            1,
            400.0,
        );
        assert_eq!(first[0].0, "tool_start");
        let first_round = first[0].1["roundNum"].as_i64().unwrap();
        let first_complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-same",
                "title": "$",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "same-first\n"}}],
                "raw_output": {"output": "same-first\n", "isError": false},
            })),
            1,
            401.0,
        );
        assert_eq!(first_complete[0].1["roundNum"], first_round);
        assert_eq!(first_complete[0].1["toolContent"], "same-first\n");

        // A new session_update=tool_call announces a fresh occurrence even
        // though it repeats the same call ID, name and arguments verbatim.
        let restarted = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call",
                "tool_call_id": "call-same",
                "title": "$",
                "name": "run_command",
                "status": "in_progress",
                "raw_input": {"command": "echo same"},
            })),
            1,
            402.0,
        );
        assert_eq!(restarted.len(), 1, "{restarted:?}");
        assert_eq!(restarted[0].0, "tool_start");
        let second_round = restarted[0].1["roundNum"].as_i64().unwrap();
        assert_ne!(second_round, first_round);
        assert_eq!(restarted[0].1["toolName"], "run_command");
        assert_eq!(restarted[0].1["query"], "$ echo same");
        assert_eq!(args_json(&restarted[0].1), json!({"command": "echo same"}));
        assert!(!restarted[0].1.to_string().contains("same-first"));

        let second_complete = tracker.apply_event(
            &acp_tool_event(json!({
                "session_update": "tool_call_update",
                "tool_call_id": "call-same",
                "title": "$",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "same-second\n"}}],
                "raw_output": {"output": "same-second\n", "isError": false},
            })),
            1,
            403.0,
        );
        assert_eq!(second_complete.len(), 1, "{second_complete:?}");
        assert_eq!(second_complete[0].0, "tool_complete");
        assert_eq!(second_complete[0].1["roundNum"], second_round);
        assert_eq!(second_complete[0].1["toolName"], "run_command");
        assert_eq!(
            args_json(&second_complete[0].1),
            json!({"command": "echo same"})
        );
        assert_eq!(second_complete[0].1["toolContent"], "same-second\n");
        assert!(!second_complete[0].1.to_string().contains("same-first"));
    }
}
