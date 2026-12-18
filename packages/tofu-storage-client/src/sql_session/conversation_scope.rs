use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report;
use tofu_contracts::live_guidance::{SQLITE_COORDINATOR_SCOPE, SQLITE_MANAGED_SCOPE};

use crate::session::WireResponse;

use super::connector::SqlSession;
use super::{
    refusal, COMPACTION_REQUEST_PREFIX, COMPACTION_RESPONSE_NAMESPACE,
    SCHEDULED_COMPACTION_NAMESPACE,
};

pub(super) fn ordinary_checkpoint_attempt(owner: u64, payload: &Map<String, Value>) -> bool {
    let (Some(config), Some(principal)) =
        (payload.get("config"), payload.get("dispatch_principal"))
    else {
        return false;
    };
    let identity = &config["_conversationExecutionIdentity"];
    let workspace = &config["_conversationWorkspace"];
    let Some(path) = workspace["path"].as_str().filter(|path| !path.is_empty()) else {
        return false;
    };
    let Some(conversation) = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("dispatch_mode").and_then(Value::as_str) == Some("conversation_executor")
        && payload.get("resume_anchor").is_some_and(Value::is_object)
        && identity["version"] == 1
        && identity["attended"] == true
        && identity["principal"] == *principal
        && principal["kind"] == "user"
        && principal["owner_user_id"].as_u64() == Some(owner)
        && principal["tenant_id"].is_null()
        && *workspace
            == json!({
                "version":1, "kind":"managed", "ownerUserId":owner, "conversationId":conversation, "path":path,
            })
        && config["projectPath"] == path
        && config["projectPaths"] == json!([path])
        && config["readOnlyPaths"] == json!([])
        && [
            coordinator_report::ATTEMPT_SCOPE,
            "_projectDispatchAdmission",
            "tools",
            "_explicitToolSchemas",
            "providerRoute",
            "externalRuntime",
            "workspace",
            "workingDir",
            "working_dir",
        ]
        .iter()
        .all(|key| config.get(*key).is_none())
}

pub(super) fn coordinator_checkpoint_attempt(owner: u64, payload: &Map<String, Value>) -> bool {
    payload
        .get("config")
        .and_then(|config| config.get(coordinator_report::ATTEMPT_SCOPE))
        .and_then(|scope| {
            serde_json::from_value::<coordinator_report::ReportScope>(scope.clone()).ok()
        })
        .is_some_and(|scope| {
            scope.owner == owner
                && scope.binding_revision > 0
                && payload.get("conversation_id").and_then(Value::as_str)
                    == Some(scope.coordinator_id.as_str())
        })
}

pub(super) fn owned_settled_projection_edit(owner: u64, payload: &Map<String, Value>) -> bool {
    payload.len() == 6
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && [("conversation_id", 256), ("turn_id", 128)]
            .into_iter()
            .all(|(key, max_chars)| {
                payload
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty() && id.chars().count() <= max_chars)
            })
        && payload
            .get("expected_projection_revision")
            .and_then(Value::as_i64)
            .is_some_and(|revision| revision >= 0)
        && payload.get("projection").is_some_and(Value::is_object)
        && payload.get("preserve_activity") == Some(&Value::Bool(false))
}

pub(super) fn attended_live_guidance(owner: u64, payload: &Map<String, Value>) -> bool {
    let Some(answer) = payload
        .get("human_guidance_answer")
        .and_then(Value::as_object)
    else {
        return false;
    };
    payload.len() == 5
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && ["conversation_id", "turn_id"].into_iter().all(|key| {
            payload
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        })
        && answer.len() == 5
        && ["guidanceId", "response", "commandId", "expectedAttemptId"]
            .into_iter()
            .all(|key| {
                answer
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            })
        && payload
            .get("expected_projection_revision")
            .and_then(Value::as_u64)
            .is_some_and(|revision| {
                answer
                    .get("expectedProjectionRevision")
                    .and_then(Value::as_u64)
                    == Some(revision)
            })
}

pub(super) fn background_receipt_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    command_id: Option<&str>,
) -> Option<&'static str> {
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || !payload
            .get("conv_id")
            .and_then(Value::as_str)
            .is_some_and(|conversation| !conversation.trim().is_empty())
    {
        return None;
    }
    match operation {
        "queue.list" if payload.get("mode").and_then(Value::as_str) == Some("background_page") => {
            Some("query")
        }
        "queue.enqueue" => {
            let queue_id = payload.get("queue_id")?.as_str()?;
            let background_id = queue_id.strip_prefix("background:")?;
            let suffix = background_id.strip_prefix("bg_")?;
            let message = payload.get("message")?.as_object()?;
            let completion = message.get("_backgroundCommandCompletion")?.as_object()?;
            (command_id == Some(queue_id)
                && suffix.len() == 12
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                && payload.get("kind").and_then(Value::as_str) == Some("background_receipt")
                && message.get("_backgroundCommand").and_then(Value::as_str) == Some(background_id)
                && completion.get("commandId").and_then(Value::as_str) == Some(background_id)
                && completion.get("status").and_then(Value::as_str) == Some("completed"))
            .then_some("command")
        }
        _ => None,
    }
}

pub(super) fn scheduled_compaction_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    let conversation = payload.get("conversation_id")?.as_str()?;
    if conversation.is_empty()
        || conversation.chars().count() > 256
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("key")?.as_str()?
            != format!("{owner}:{:x}", Sha256::digest(conversation.as_bytes()))
    {
        return None;
    }
    if operation == "record.get" {
        return Some("query");
    }
    if payload.contains_key(tofu_contracts::scheduled_compaction::CLAIM) {
        return (operation == "record.put"
            && tofu_contracts::scheduled_compaction::MarkerClaim::parse(payload).is_some())
        .then_some("command");
    }
    let version = payload.get("expected_version")?.as_u64()?;
    let marker = match operation {
        "record.put" if version == 0 => {
            let value = payload.get("value")?.as_object()?;
            if value.contains_key("claim") {
                return None;
            }
            value
        }
        "record.delete" if version > 0 => payload.get("expected_value")?.as_object()?,
        _ => return None,
    };
    let request = marker.get("requestId")?.as_str()?;
    if marker.get("owner").and_then(Value::as_u64) == Some(owner)
        && marker.get("conversationId").and_then(Value::as_str) == Some(conversation)
        && (1..=128).contains(&request.len())
        && request
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Some("command")
    } else {
        None
    }
}

pub(super) struct WatchScope {
    pub(super) timer_watch: bool,
    pub(super) conversation_watch: bool,
    pub(super) worker_watch: bool,
    pub(super) swarm_watch: bool,
}

pub(super) struct ConversationSyncReadScope {
    pub(super) conversation_diagnostic: bool,
    pub(super) daily_cost_read: bool,
}

pub(super) struct ConversationTaskReadScope {
    pub(super) conversation_attempt_scope: Option<&'static str>,
    pub(super) conversation_attempt_timing_list: bool,
    pub(super) conversation_wire_read: bool,
    pub(super) owned_task_replay: bool,
    pub(super) conversation_result_list: bool,
    pub(super) cost_experiment_report: bool,
}

pub(super) struct ConversationGuidanceScope {
    pub(super) settled_edit: bool,
    pub(super) live_guidance: Option<&'static str>,
    pub(super) managed_late_guidance: bool,
    pub(super) resume_plan_read: bool,
}

pub(super) struct CompactionScope {
    pub(super) scheduled_compaction: Option<&'static str>,
    pub(super) conversation_queue_kind: Option<&'static str>,
}

impl SqlSession {
    pub(super) fn evaluate_watch_scope(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<WatchScope, WireResponse> {
        let timer_watch = self.worker_owner_scope
            && operation == crate::contract::contract().worker_watch_operation
            && command_id.is_none()
            && payload.len() == 2
            && payload.contains_key("cursor")
            && payload.get("timer_schedule") == Some(&Value::Bool(true));
        let conversation_watch = operation
            == crate::contract::contract().conversation_watch_operation
            && command_id.is_none()
            && payload.len() == 1
            && payload.contains_key("cursor");
        let worker_watch = self.worker_owner_scope
            && operation == crate::contract::contract().worker_watch_operation
            && command_id.is_none()
            && payload.len() == 1
            && payload.contains_key("cursor");
        let swarm_watch = operation == tofu_contracts::swarm_result_watch::OPERATION;
        if swarm_watch
            && (!self.worker_owner_scope
                || command_id.is_some()
                || payload.len() != 2
                || !payload.contains_key("cursor")
                || payload
                    .get("scope")
                    .and_then(|scope| scope["user_id"].as_u64())
                    != Some(self.owner))
        {
            return Err(refusal(
                "database_forbidden",
                "Swarm watch escaped the configured SQLite scope",
            ));
        }
        Ok(WatchScope {
            timer_watch,
            conversation_watch,
            worker_watch,
            swarm_watch,
        })
    }

    pub(super) fn evaluate_timer_kind(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<&'static str>, WireResponse> {
        let timer_kind = match operation {
            "timer.get" if payload.contains_key("model_transport") && !self.worker_owner_scope => {
                return Err(refusal(
                    "database_forbidden",
                    "Timer model observations require the Worker owner",
                ));
            }
            "timer.active.count" | "timer.history" | "timer.list" | "timer.get"
            | "timer.poll.log" => Some("query"),
            "timer.cancel" => Some("command"),
            "timer.create"
                if self.worker_owner_scope
                    && payload
                        .get("literal_creation")
                        .is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            "timer.poll.commit"
                if self.worker_owner_scope
                    && payload.get("evaluation").is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            "timer.update"
                if self.worker_owner_scope
                    && [
                        "evaluation",
                        "literal_check",
                        "workspace_check",
                        "model_transport",
                        "paid_check",
                        "paid_recover",
                    ]
                    .iter()
                    .any(|key| payload.get(*key).is_some_and(Value::is_object)) =>
            {
                Some("command")
            }
            "timer.update" if payload.get("delivery").is_some_and(Value::is_object) => {
                Some("command")
            }
            "timer.update" => {
                return Err(refusal(
                    "database_forbidden",
                    "SQLite timer updates require owned delivery",
                ));
            }
            _ => None,
        };
        if timer_kind.is_some()
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Timer request escaped the configured owner",
            ));
        }
        Ok(timer_kind)
    }

    pub(super) fn evaluate_scheduler_kind(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<&'static str>, WireResponse> {
        let scheduler_kind = match operation {
            "scheduler.task.get" | "scheduler.task.list" | "scheduler.poll.log" => Some("query"),
            "scheduler.task.delete"
                if payload.get("owner_delete").and_then(Value::as_bool) == Some(true) =>
            {
                Some("command")
            }
            "scheduler.task.update"
                if payload.get("manual_delivery").is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            "scheduler.task.update"
                if payload.get("owner_control").is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            _ => None,
        };
        if scheduler_kind.is_some()
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Scheduled task request escaped the configured owner",
            ));
        }
        Ok(scheduler_kind)
    }

    pub(super) fn evaluate_conversation_sync_reads(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<ConversationSyncReadScope, WireResponse> {
        if matches!(
            operation,
            "turn.sync.changes"
                | "turn.sync.page"
                | "turn.sync.round_directory"
                | "turn.sync.snapshot"
        ) && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
            || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Conversation sync read escaped the configured owner",
            ));
        }
        let conversation_diagnostic =
            self.capabilities.supports_native_execution && operation == "conversation.diagnostic";
        if conversation_diagnostic
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.contains_key("tenant_id"))
        {
            return Err(refusal(
                "database_forbidden",
                "Conversation diagnostic escaped the configured owner",
            ));
        }
        let daily_cost_read =
            self.capabilities.supports_native_execution && operation == "daily_cost.latest";
        if daily_cost_read
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.len() != 1)
        {
            return Err(refusal(
                "database_forbidden",
                "Daily cost read escaped the configured owner",
            ));
        }
        Ok(ConversationSyncReadScope {
            conversation_diagnostic,
            daily_cost_read,
        })
    }

    pub(super) fn evaluate_conversation_task_reads(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<ConversationTaskReadScope, WireResponse> {
        use tofu_contracts::conversation_task_read::{
            attempt_id, NATIVE_BOUNDS_SCOPE, NATIVE_EVENTS_SCOPE, NATIVE_ROUND_RECEIPTS_SCOPE,
            ROUND_RECEIPT_TYPES,
        };
        let conversation_attempt_scope = match operation {
            "event.bounds"
                if self.conversation_attempt_bounds
                    && payload
                        .keys()
                        .all(|key| matches!(key.as_str(), "task_id" | "user_id")) =>
            {
                Some(NATIVE_BOUNDS_SCOPE)
            }
            "event.list"
                if self.conversation_attempt_round_receipts
                    && payload.get("types") == Some(&json!(ROUND_RECEIPT_TYPES))
                    && payload.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "task_id" | "user_id" | "after_sequence" | "limit" | "types"
                        )
                    }) =>
            {
                Some(NATIVE_ROUND_RECEIPTS_SCOPE)
            }
            "event.list"
                if self.conversation_attempt_events
                    && payload.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "task_id" | "user_id" | "after_sequence" | "limit"
                        )
                    }) =>
            {
                Some(NATIVE_EVENTS_SCOPE)
            }
            _ => None,
        }
        .filter(|_| {
            payload
                .get("task_id")
                .and_then(Value::as_str)
                .and_then(attempt_id)
                .is_some()
        });
        let conversation_attempt_timing_list = self.conversation_attempt_timing_list
            && operation == "turn.timing_trace.list"
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("include_request_counts")
                .is_none_or(Value::is_boolean)
            && payload.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "conversation_id"
                        | "user_id"
                        | "limit"
                        | "before_created_at"
                        | "include_request_counts"
                )
            });
        let conversation_wire_read = match operation {
            "event.inspector_summary" => payload
                .keys()
                .all(|field| matches!(field.as_str(), "conversation_id" | "user_id" | "task_ids")),
            "event.list" => {
                payload.get("types")
                    == Some(&json!(
                        tofu_contracts::conversation_task_read::WIRE_SNAPSHOT_TYPES
                    ))
                    && payload.keys().all(|field| {
                        matches!(
                            field.as_str(),
                            "conversation_id"
                                | "user_id"
                                | "task_id"
                                | "types"
                                | "after_sequence"
                                | "limit"
                        )
                    })
            }
            _ => false,
        } && payload.get("user_id").and_then(Value::as_u64)
            == Some(self.owner)
            && payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .is_some();
        let owned_task_replay = operation == "task_results.replay_get"
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload.keys().all(|field| {
                matches!(
                    field.as_str(),
                    "key" | "user_id" | "include_terminal_payload" | "include_metadata"
                )
            });
        let conversation_result_list = operation == "task_results.summary_list"
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("conv_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
            && payload.keys().all(|field| {
                matches!(
                    field.as_str(),
                    "conv_id" | "user_id" | "limit" | "scan_limit" | "order_by"
                )
            });
        let cost_experiment_report = operation == "task_results.cost_experiment_scan";
        if cost_experiment_report
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || !payload.keys().all(|field| {
                    matches!(
                        field.as_str(),
                        "user_id"
                            | "completed_at_gte"
                            | "experiment_id"
                            | "limit"
                            | "scan_limit"
                            | "after_key"
                    )
                }))
        {
            return Err(refusal(
                "database_forbidden",
                "Cost experiment scan escaped its configured owner",
            ));
        }
        Ok(ConversationTaskReadScope {
            conversation_attempt_scope,
            conversation_attempt_timing_list,
            conversation_wire_read,
            owned_task_replay,
            conversation_result_list,
            cost_experiment_report,
        })
    }

    pub(super) fn evaluate_conversation_guidance(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> ConversationGuidanceScope {
        let settled_edit = self.settled_turn_edit
            && operation == "turn.projection.update"
            && owned_settled_projection_edit(self.owner, payload);
        let live_guidance = (operation == "turn.projection.update"
            && attended_live_guidance(self.owner, payload))
        .then_some(
            match (self.managed_live_guidance, self.coordinator_live_guidance) {
                (true, _) => Some(SQLITE_MANAGED_SCOPE),
                (false, true) => Some(SQLITE_COORDINATOR_SCOPE),
                _ => None,
            },
        )
        .flatten();
        let managed_late_guidance = self.managed_late_guidance
            && operation == "turn.attempt.create"
            && payload.get("operation").and_then(Value::as_str) == Some("answer_guidance")
            && payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .is_some_and(|conversation| {
                    payload
                        .get("config")
                        .and_then(Value::as_object)
                        .is_some_and(|config| {
                            tofu_contracts::live_guidance::managed_source(
                                config,
                                self.owner,
                                conversation,
                            )
                        })
                });
        let resume_plan_read = self.turn_event_owner_scope
            && operation == "turn.resume.plan.read"
            && payload.len() == 5
            && payload.get("user_id").and_then(Value::as_u64).is_some()
            && payload
                .get("projection_revision")
                .and_then(Value::as_i64)
                .is_some_and(|revision| revision >= 0)
            && ["conversation_id", "turn_id", "attempt_id"]
                .into_iter()
                .all(|field| {
                    payload
                        .get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                });
        ConversationGuidanceScope {
            settled_edit,
            live_guidance,
            managed_late_guidance,
            resume_plan_read,
        }
    }

    pub(super) fn evaluate_compaction_and_receipts(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<CompactionScope, WireResponse> {
        let scheduled_compaction =
            if matches!(operation, "record.get" | "record.put" | "record.delete")
                && payload.get("namespace").and_then(Value::as_str)
                    == Some(SCHEDULED_COMPACTION_NAMESPACE)
            {
                if payload.contains_key(tofu_contracts::scheduled_compaction::CLAIM)
                    && !self.turn_event_owner_scope
                {
                    return Err(refusal(
                        "database_unsupported",
                        "Scheduled compaction requires the scoped Worker authority",
                    ));
                }
                let Some(kind) = scheduled_compaction_kind(self.owner, operation, payload) else {
                    return Err(refusal(
                        "database_forbidden",
                        "Scheduled compaction record escaped the configured owner",
                    ));
                };
                Some(kind)
            } else {
                None
            };
        let worker_queue_read = self.worker_assignments
            && operation == "queue.list"
            && payload
                .keys()
                .all(|key| matches!(key.as_str(), "user_id" | "conv_id"))
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("conv_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
        let conversation_queue_kind = if worker_queue_read {
            Some("query")
        } else if matches!(operation, "queue.list" | "queue.enqueue") {
            let Some(kind) = background_receipt_kind(self.owner, operation, payload, command_id)
            else {
                return Err(refusal(
                    "database_forbidden",
                    "Background command receipt escaped the configured owner or queue scope",
                ));
            };
            Some(kind)
        } else {
            None
        };
        Ok(CompactionScope {
            scheduled_compaction,
            conversation_queue_kind,
        })
    }

    pub(super) fn evaluate_manual_compaction_record<'a>(
        &self,
        operation: &str,
        payload: &'a Map<String, Value>,
    ) -> (bool, Option<&'a str>) {
        let manual_record = matches!(operation, "record.get" | "record.put")
            && payload.get("namespace").and_then(Value::as_str)
                == Some(COMPACTION_RESPONSE_NAMESPACE);
        let record_digest = if manual_record {
            payload
                .get("key")
                .and_then(Value::as_str)
                .and_then(|key| key.strip_prefix(COMPACTION_REQUEST_PREFIX))
                .filter(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
        } else {
            None
        };
        (manual_record, record_digest)
    }

    pub(super) fn is_turn_attempt_command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        managed_late_guidance: bool,
    ) -> bool {
        self.turn_event_owner_scope
            && operation == "turn.attempt.create"
            && payload
                .get("dispatch_principal")
                .is_some_and(Value::is_object)
            && match payload.get("operation").and_then(Value::as_str) {
                Some("regenerate") => true,
                Some("continue" | "checkpoint_resume") => {
                    ordinary_checkpoint_attempt(self.owner, payload)
                        || coordinator_checkpoint_attempt(self.owner, payload)
                }
                Some("answer_guidance") => {
                    (managed_late_guidance || coordinator_checkpoint_attempt(self.owner, payload))
                        && payload
                            .get("resume_anchor")
                            .is_none_or(|anchor| anchor.is_null() || anchor.is_object())
                        && payload
                            .get("config")
                            .and_then(|config| config.get("_humanGuidanceAnswer"))
                            .is_some_and(Value::is_object)
                }
                _ => false,
            }
    }
}
