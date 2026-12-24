//! Prepare one conversational question and bind its answer to the owned Turn.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tofu_contracts::conversation_supervision::{hex_prefix_16, WatchEvent};
use tofu_contracts::live_guidance::LiveGuidanceTarget;
use tofu_storage_client::{StorageBackend, StorageV2Client};

use super::super::cancel::CancelToken;
use super::super::ports::PreparedHumanGuidance;
use super::super::resident::PendingHumanGateRegistry;
use super::super::storage_v2::commit_human_guidance_answer;
use super::super::types::{ToolCall, ToolRun};
use super::coordination_runtime::{
    now_iso, now_unix_ms, record_list_all, record_put, QUESTIONS_NAMESPACE,
};
use super::tool_role_policy::SessionRole;
use super::ProductionToolPort;

/// Receipt returned after persisting or deduplicating a non-blocking /
/// Lead-yielded `ask_human` card in `router.proactive.questions.v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedProactiveQuestion {
    pub storage_key: String,
    pub guidance_id: String,
    pub topic_key: String,
    pub deduplicated: bool,
    pub created_at_ms: u64,
    pub dedup_count: u64,
}

fn is_lead_or_watchdog_non_blocking_role(role: SessionRole) -> bool {
    matches!(
        role,
        SessionRole::GlobalRouterL0 | SessionRole::ProjectCoordinatorL1 | SessionRole::Watchdog
    )
}

/// Derive a deterministic fallback `topicKey` from normalized question text
/// when the caller did not specify an explicit `topic_key` / `topicKey`.
pub(crate) fn derive_question_topic_key(
    explicit_topic_key: Option<&str>,
    question: &str,
) -> String {
    if let Some(topic) = explicit_topic_key.map(str::trim).filter(|s| !s.is_empty()) {
        return topic.to_owned();
    }
    let normalized = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    format!("auto:{}", hex_prefix_16(&normalized))
}

/// Persist or deduplicate one `ask_human` question into `router.proactive.questions.v1`.
///
/// Guarantees:
/// - `createdAtMs` and `updatedAtMs` are always integer Unix milliseconds.
/// - If an `"open"` question with the same `(owner, conversation_id, topicKey)`
///   already exists, it is updated/superseded in place via versioned CAS
///   instead of creating duplicate cards.
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_proactive_human_question(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    project_path: &str,
    turn_id: &str,
    tool_name: &str,
    fallback_guidance_id: &str,
    question: &str,
    response_type: &str,
    options: &[Value],
    default_action: Option<&str>,
    recommendation: Option<&str>,
    explicit_topic_key: Option<&str>,
    blocking: bool,
    blocking_requested: bool,
) -> Result<PersistedProactiveQuestion, String> {
    let topic_key = derive_question_topic_key(explicit_topic_key, question);
    let prefix = format!("{owner}:{conversation_id}:");
    let now_ms = now_unix_ms();
    let now_rfc3339 = now_iso();

    const MAX_CAS_ATTEMPTS: usize = 4;
    let mut last_err = String::new();
    for attempt in 0..MAX_CAS_ATTEMPTS {
        let existing_rows =
            record_list_all(client, owner, QUESTIONS_NAMESPACE, Some(&prefix)).unwrap_or_default();
        let existing_match = existing_rows.into_iter().find(|row| {
            let val = &row["value"];
            let closed_by_ts = ["answeredAt", "withdrawnAt", "defaultAcceptedAt"]
                .iter()
                .any(|k| {
                    val.get(*k).is_some_and(|v| {
                        !v.is_null() && *v != json!(false) && *v != json!(0) && *v != json!("")
                    })
                });
            if closed_by_ts
                || !matches!(
                    val.get("status").and_then(Value::as_str).unwrap_or("open"),
                    "" | "open" | "pending"
                )
            {
                return false;
            }
            let same_conv = val
                .get("coordinatorId")
                .or_else(|| val.get("conversationId"))
                .and_then(Value::as_str)
                == Some(conversation_id);
            if !same_conv {
                return false;
            }
            if let Some(existing_topic) = val
                .get("topicKey")
                .or_else(|| val.get("topic_key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                existing_topic == topic_key
            } else {
                // Legacy records without `topicKey` still deduplicate when their
                // normalized question matches the derived topic key.
                val.get("question")
                    .and_then(Value::as_str)
                    .is_some_and(|q| derive_question_topic_key(None, q) == topic_key)
            }
        });

        let (
            storage_key,
            guidance_id,
            expected_version,
            deduplicated,
            created_at_ms,
            dedup_count,
            record,
        ) = if let Some(row) = existing_match {
            let key = row
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{owner}:{conversation_id}:{fallback_guidance_id}"));
            let version = row.get("version").and_then(Value::as_u64);
            let mut rec = row["value"].clone();
            let gid = rec
                .get("guidanceId")
                .or_else(|| rec.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_guidance_id)
                .to_owned();
            let prev_created_ms = rec
                .get("createdAtMs")
                .and_then(Value::as_u64)
                .unwrap_or(now_ms);
            let prev_dedup = rec.get("dedupCount").and_then(Value::as_u64).unwrap_or(1);
            let next_dedup = prev_dedup.saturating_add(1);
            rec["owner"] = json!(owner);
            rec["guidanceId"] = json!(gid);
            rec["questionId"] = json!(gid);
            rec["coordinatorId"] = json!(conversation_id);
            rec["conversationId"] = json!(conversation_id);
            if !project_path.is_empty() {
                rec["projectPath"] = json!(project_path);
            }
            if !turn_id.is_empty() {
                rec["turnId"] = json!(turn_id);
            }
            rec["toolName"] = json!(tool_name);
            rec["topicKey"] = json!(topic_key);
            rec["question"] = json!(question);
            rec["responseType"] = json!(response_type);
            rec["options"] = Value::Array(options.to_vec());
            rec["defaultAction"] = default_action.map_or(Value::Null, |s| json!(s));
            rec["defaultText"] = json!(default_action.unwrap_or(""));
            rec["recommendation"] = recommendation.map_or(Value::Null, |s| json!(s));
            rec["blocking"] = json!(blocking);
            rec["blockingRequested"] = json!(blocking_requested);
            rec["status"] = json!("open");
            rec["createdAtMs"] = json!(prev_created_ms);
            rec["updatedAt"] = json!(now_rfc3339);
            rec["updatedAtMs"] = json!(now_ms);
            rec["dedupCount"] = json!(next_dedup);
            (key, gid, version, true, prev_created_ms, next_dedup, rec)
        } else {
            let key = format!("{owner}:{conversation_id}:{fallback_guidance_id}");
            let gid = fallback_guidance_id.to_owned();
            let rec = json!({
                "owner": owner,
                "guidanceId": gid,
                "questionId": gid,
                "coordinatorId": conversation_id,
                "conversationId": conversation_id,
                "projectPath": project_path,
                "turnId": turn_id,
                "toolName": tool_name,
                "topicKey": topic_key,
                "question": question,
                "responseType": response_type,
                "options": options,
                "defaultAction": default_action,
                "defaultText": default_action.unwrap_or(""),
                "recommendation": recommendation,
                "blocking": blocking,
                "blockingRequested": blocking_requested,
                "status": "open",
                "createdAt": now_rfc3339,
                "createdAtMs": now_ms,
                "updatedAt": now_rfc3339,
                "updatedAtMs": now_ms,
                "dedupCount": 1u64,
            });
            (key, gid, Some(0), false, now_ms, 1u64, rec)
        };

        let cmd_id = format!("ask-human-proactive:{guidance_id}:a{attempt}");
        match record_put(
            client,
            owner,
            QUESTIONS_NAMESPACE,
            &storage_key,
            record,
            expected_version,
            &cmd_id,
        ) {
            Ok(_) => {
                return Ok(PersistedProactiveQuestion {
                    storage_key,
                    guidance_id,
                    topic_key,
                    deduplicated,
                    created_at_ms,
                    dedup_count,
                });
            }
            Err(err)
                if attempt + 1 < MAX_CAS_ATTEMPTS
                    && (err.to_ascii_lowercase().contains("version")
                        || err.to_ascii_lowercase().contains("conflict")) =>
            {
                last_err = err;
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(format!(
        "failed persisting proactive human question after CAS retries: {last_err}"
    ))
}

impl ProductionToolPort {
    /// Delegated actors use the project decision gate for human interaction.
    pub fn permits_conversation_input(context: Option<&Map<String, Value>>) -> bool {
        let Some(context) = context else { return true };
        let delegated = ["dagNodeId", "dag_node_id"].iter().any(|key| {
            context
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        });
        let role = context
            .get("sessionRole")
            .or_else(|| context.get("session_role"))
            .and_then(Value::as_str)
            .map(|role| role.trim().to_ascii_lowercase());
        !delegated
            && role.as_deref().is_none_or(|role| {
                matches!(
                    role,
                    "" | "unspecified"
                        | "global_router_l0"
                        | "l0"
                        | "global_router"
                        | "attended_project_coordinator"
                        | "attended_coordinator"
                )
            })
    }

    /// Persist a `blocking=false` `ask_human` question so it surfaces as a non-blocking
    /// owner question card and answers arrive later as a normal user message.
    pub(super) fn record_nonblocking_question(
        &self,
        call: &ToolCall,
        args: &Value,
    ) -> Result<Value, String> {
        let question = args
            .get("question")
            .or_else(|| args.get("prompt"))
            .or_else(|| args.get("detail"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|question| !question.is_empty())
            .ok_or("ask_human requires a question")?
            .to_owned();
        let response_type = args
            .get("response_type")
            .and_then(Value::as_str)
            .unwrap_or("free_text")
            .to_owned();
        let options = args
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if response_type == "choice" && options.is_empty() {
            return Err("ask_human choice requires options".to_owned());
        }
        let Some(client) = self.storage_client.as_ref() else {
            return Err(
                "ask_human blocking=false requires durable storage to surface the question"
                    .to_owned(),
            );
        };
        let guidance_id = args
            .get("guidance_id")
            .or_else(|| args.get("guidanceId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let seed = format!(
                    "{}:{}:{}",
                    self.owner_user_id, self.conversation_id, call.id
                );
                format!("hg_{}", &tofu_bytes_util::sha256_hex(seed.as_bytes())[..12])
            });
        let now_ms = super::coordination_runtime::now_unix_ms();
        let key = format!(
            "{}:{}:{}",
            self.owner_user_id, self.conversation_id, guidance_id
        );
        let record = json!({
            "owner": self.owner_user_id,
            "guidanceId": guidance_id,
            "coordinatorId": self.conversation_id,
            "turnId": self.guidance_turn_id.clone().unwrap_or_default(),
            "question": question,
            "recommendation": Value::Null,
            "options": options,
            "blocking": false,
            "status": "open",
            "toolName": call.name,
            "source": "ask_human_nonblocking",
            "createdAt": super::coordination_runtime::now_iso(),
            "createdAtMs": now_ms,
        });
        super::coordination_runtime::record_put(
            client,
            self.owner_user_id,
            super::coordination_runtime::QUESTIONS_NAMESPACE,
            &key,
            record,
            None,
            &format!("ask-human-open:{guidance_id}"),
        )?;
        Ok(json!({
            "ok": true,
            "guidance_id": guidance_id,
            "question": question,
            "response_type": response_type,
            "options": options,
            "blocking": false,
            "status": "awaiting_answer",
            "continued": true,
            "note": "Question shown to the owner; continue independent work. The owner's answer arrives later as a normal user message quoting this question.",
        }))
    }

    pub(super) fn permits_owner_conversation_tools(context: &Map<String, Value>) -> bool {
        Self::permits_conversation_input(Some(context))
            && context
                .get("sessionRole")
                .or_else(|| context.get("session_role"))
                .and_then(Value::as_str)
                .is_none_or(|role| {
                    role.trim().is_empty() || role.eq_ignore_ascii_case("unspecified")
                })
    }

    pub fn with_command_stdin(mut self) -> Self {
        self.command_stdin = true;
        self
    }

    pub(crate) fn with_owner_command_background(
        mut self,
        context: &Map<String, Value>,
        data_root: &std::path::Path,
        attempt_id: &str,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.command_background_root =
            Self::permits_owner_conversation_tools(context).then(|| data_root.to_path_buf());
        self.command_stop_allowed = super::command_background::permits_stop(context);
        self.command_poll_allowed = super::command_background::permits_poll(context);
        #[cfg(target_os = "linux")]
        if self.command_background_root.is_some()
            && context
                .get("_projectDispatchAdmission")
                .is_none_or(Value::is_null)
        {
            self.command_background_wake = Some((attempt_id.to_owned(), shutdown));
        }
        #[cfg(target_os = "linux")]
        if let (Some(registry), Ok(delivery)) = (
            &self.registry,
            super::command_background::Delivery::owned(&self),
        ) {
            let stop_scope = self
                .storage_client
                .as_ref()
                .filter(|_| self.command_stop_allowed)
                .and_then(|storage| {
                    crate::engine::resident::BackgroundCommandScope::from_storage(storage)
                });
            registry.bind_handoff_delivery(
                self.owner_user_id,
                &self.task_id,
                &self.conversation_id,
                delivery,
                stop_scope,
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (attempt_id, shutdown);
        self
    }

    pub fn with_conversation_human_gates(
        mut self,
        gates: Arc<PendingHumanGateRegistry>,
        turn_id: impl Into<String>,
    ) -> Self {
        self.human_gates = Some(gates);
        self.guidance_turn_id = Some(turn_id.into());
        self
    }

    pub(in crate::engine) fn with_managed_owner_guidance(mut self, admitted: bool) -> Self {
        self.managed_owner_guidance = admitted;
        self
    }

    pub(super) fn prepare_conversation_question<'a>(
        &'a self,
        call: &ToolCall,
        guidance_id: &str,
        cancel: &'a CancelToken,
    ) -> Result<Option<PreparedHumanGuidance<'a>>, String> {
        if !matches!(
            call.name.as_str(),
            "ask_human" | "ask_user_question" | "request_approval"
        ) {
            return Ok(None);
        }
        let Some(client) = &self.storage_client else {
            return Ok(None);
        };
        let args: Value =
            serde_json::from_str(&call.arguments).map_err(|error| error.to_string())?;
        let question = args["question"]
            .as_str()
            .or_else(|| args["prompt"].as_str())
            .or_else(|| args["detail"].as_str())
            .filter(|value| !value.trim().is_empty())
            .ok_or("ask_human requires a question")?
            .to_owned();
        let response_type = args["response_type"]
            .as_str()
            .unwrap_or("free_text")
            .to_owned();
        let options = match response_type.as_str() {
            "free_text" => args
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .filter_map(|(index, value)| {
                            let label = value
                                .as_str()
                                .or_else(|| value["label"].as_str())
                                .filter(|label| !label.trim().is_empty())?;
                            let id = value["id"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| (index + 1).to_string());
                            Some(json!({"id": id, "label": label}))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            "choice" => {
                let options = args["options"]
                    .as_array()
                    .filter(|options| !options.is_empty())
                    .ok_or("ask_human choice requires options")?;
                options
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        let label = value
                            .as_str()
                            .or_else(|| value["label"].as_str())
                            .filter(|label| !label.trim().is_empty())
                            .ok_or("ask_human choice options require labels")?;
                        let id = value["id"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| (index + 1).to_string());
                        Ok(json!({"id": id, "label": label}))
                    })
                    .collect::<Result<Vec<_>, &str>>()?
            }
            _ => return Err("ask_human response_type must be free_text or choice".into()),
        };

        let blocking_requested = args
            .get("blocking")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let explicit_topic_key = args
            .get("topic_key")
            .or_else(|| args.get("topicKey"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let default_action = args
            .get("default_action")
            .or_else(|| args.get("defaultAction"))
            .or_else(|| args.get("default"))
            .or_else(|| args.get("defaultText"))
            .or_else(|| args.get("recommendation"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let recommendation = args
            .get("recommendation")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let is_lead_or_watchdog = is_lead_or_watchdog_non_blocking_role(self.session_role);

        // Non-blocking `ask_human(blocking=false)` OR any Lead/Router/Watchdog
        // call NEVER blocks an OS thread on `wait_timeout`: it persists a
        // deduplicated durable card in `router.proactive.questions.v1` with
        // integer `createdAtMs`, emits `WatchEvent::WaitingForUser`, and
        // returns immediately so `lane=main` is never frozen.
        if !blocking_requested || is_lead_or_watchdog {
            let owner = self.owner_user_id;
            let conversation = self.conversation_id.clone();
            let turn = self.guidance_turn_id.clone().unwrap_or_default();
            let project_path = self.workspace.to_string_lossy().into_owned();
            let tool_name = call.name.clone();
            let fallback_gid = guidance_id.to_owned();
            let client = Arc::clone(client);
            let data_root = self.data_root.clone();
            let prompt_question = question.clone();
            let prompt_response_type = response_type.clone();
            let prompt_options = options.clone();
            let record_blocking = is_lead_or_watchdog && blocking_requested;

            return Ok(Some(PreparedHumanGuidance {
                question,
                response_type,
                options,
                wait: Box::new(move || {
                    if cancel.is_cancelled() {
                        return ToolRun::Cancelled { entered: true };
                    }
                    let persisted = match persist_proactive_human_question(
                        &client,
                        owner,
                        &conversation,
                        &project_path,
                        &turn,
                        &tool_name,
                        &fallback_gid,
                        &prompt_question,
                        &prompt_response_type,
                        &prompt_options,
                        default_action.as_deref(),
                        recommendation.as_deref(),
                        explicit_topic_key.as_deref(),
                        record_blocking,
                        blocking_requested,
                    ) {
                        Ok(receipt) => receipt,
                        Err(err) => {
                            return ToolRun::Finished {
                                output: format!(
                                    "Error persisting non-blocking human question: {err}"
                                ),
                                is_error: true,
                            };
                        }
                    };

                    let _ = super::conversation_supervision::dispatch_conversation_watch_transition(
                        &client,
                        owner,
                        &conversation,
                        WatchEvent::WaitingForUser,
                        (!turn.is_empty()).then_some(turn.as_str()),
                        Some(&persisted.guidance_id),
                        json!({
                            "guidance_id": persisted.guidance_id,
                            "question_id": persisted.guidance_id,
                            "topic_key": persisted.topic_key,
                            "source": "decision_question",
                            "tool_name": tool_name,
                            "question": prompt_question,
                            "response_type": prompt_response_type,
                            "options": prompt_options,
                            "default_action": default_action,
                            "blocking": record_blocking,
                            "blocking_requested": blocking_requested,
                        }),
                        data_root.as_deref(),
                    );

                    if !blocking_requested {
                        ToolRun::Finished {
                            output: json!({
                                "status": "recorded_non_blocking",
                                "guidanceId": persisted.guidance_id,
                                "guidance_id": persisted.guidance_id,
                                "questionId": persisted.guidance_id,
                                "question_id": persisted.guidance_id,
                                "topicKey": persisted.topic_key,
                                "deduplicated": persisted.deduplicated,
                                "dedupCount": persisted.dedup_count,
                                "createdAtMs": persisted.created_at_ms,
                                "blocking": false,
                                "blockingRequested": false,
                                "question": prompt_question,
                                "defaultAction": default_action,
                                "options": prompt_options,
                            })
                            .to_string(),
                            is_error: false,
                        }
                    } else {
                        ToolRun::Finished {
                            output: json!({
                                "status": "awaiting_human",
                                "non_blocking_yield": true,
                                "guidanceId": persisted.guidance_id,
                                "guidance_id": persisted.guidance_id,
                                "questionId": persisted.guidance_id,
                                "question_id": persisted.guidance_id,
                                "topicKey": persisted.topic_key,
                                "deduplicated": persisted.deduplicated,
                                "dedupCount": persisted.dedup_count,
                                "createdAtMs": persisted.created_at_ms,
                                "blocking": true,
                                "blockingRequested": true,
                                "question": prompt_question,
                                "defaultAction": default_action,
                                "options": prompt_options,
                                "instruction": "Question recorded as a durable decision card without freezing this Lead lane. End this Turn now (with `[END_TURN: awaiting_human]` if pausing for the owner) so incoming human answers, steers, and high-priority wakes are delivered immediately.",
                            })
                            .to_string(),
                            is_error: false,
                        }
                    }
                }),
            }));
        }

        // Ordinary interactive user chats keep blocking `ask_human` untouched.
        let (Some(gates), Some(turn_id)) = (&self.human_gates, &self.guidance_turn_id) else {
            return Ok(None);
        };
        let guidance_id = guidance_id.to_owned();
        let answer_guidance_id = guidance_id.clone();
        let owner = self.owner_user_id;
        let conversation = self.conversation_id.clone();
        let turn = turn_id.clone();
        let client = Arc::clone(client);
        let watch_client = Arc::clone(&client);
        let tenant_id = client.tenant_id();
        let target = self
            .task_id
            .strip_prefix("conversation-attempt:")
            .filter(|_| {
                tenant_id.is_some()
                    || (matches!(
                        client.backend(),
                        StorageBackend::Sqlite | StorageBackend::TofuDb
                    ) && (self.coordinator_report.is_some() || self.managed_owner_guidance))
            })
            .map(|attempt| LiveGuidanceTarget {
                tenant_id,
                conversation_id: conversation.clone(),
                turn_id: turn.clone(),
                attempt_id: attempt.to_owned(),
            });
        let waiter = gates
            .open_scoped_gate(
                owner,
                guidance_id.clone(),
                cancel,
                target,
                Box::new(move |response, command| {
                    commit_human_guidance_answer(
                        &client,
                        owner,
                        &conversation,
                        &turn,
                        &answer_guidance_id,
                        response,
                        command,
                    )
                }),
            )
            .ok_or("human guidance ID is already pending")?;

        let prompt_question = question.clone();
        let watch_conv = self.conversation_id.clone();
        let watch_turn = turn_id.clone();
        let watch_gid = guidance_id.clone();
        let watch_question = question.clone();
        let watch_response_type = response_type.clone();
        let watch_options = options.clone();
        let watch_tool_name = call.name.clone();
        let watch_data_root = self.data_root.clone();
        Ok(Some(PreparedHumanGuidance {
            question,
            response_type,
            options,
            wait: Box::new(move || {
                // `session.rs` enters `wait` only after `human_guidance_request` is committed
                // to durable storage, so firing watch dispatch here has zero race condition:
                // subscribers immediately observe the open question and can wake the live gate.
                let _ = super::conversation_supervision::dispatch_conversation_watch_transition(
                    &watch_client,
                    owner,
                    &watch_conv,
                    tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
                    Some(&watch_turn),
                    Some(&watch_gid),
                    json!({
                        "guidance_id": watch_gid,
                        "source": "turn_gate",
                        "tool_name": watch_tool_name,
                        "question": watch_question,
                        "response_type": watch_response_type,
                        "options": watch_options,
                    }),
                    watch_data_root.as_deref(),
                );
                loop {
                    if cancel.is_cancelled() {
                        return ToolRun::Cancelled { entered: true };
                    }
                    if let Some(response) = waiter.wait_timeout(Duration::from_millis(50)) {
                        return ToolRun::Finished {
                            output: json!({
                                "guidance_id": guidance_id,
                                "question": prompt_question,
                                "response": response,
                            })
                            .to_string(),
                            is_error: false,
                        };
                    }
                }
            }),
        }))
    }
}

/// Validate form-mode MCP elicitation JSON content against `requestedSchema`
/// before returning `"accept"` to the MCP server.
pub fn validate_mcp_elicitation_content(schema: &Value, content: &Value) -> Result<(), String> {
    let Some(obj) = content.as_object() else {
        return Err("elicitation response content must be a JSON object".into());
    };
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        for req in required.iter().filter_map(Value::as_str) {
            if !obj.get(req).is_some_and(|v| !v.is_null()) {
                return Err(format!("missing required field {req:?}"));
            }
        }
    }
    let properties = schema_obj.get("properties").and_then(Value::as_object);
    let forbid_additional = schema_obj.get("additionalProperties") == Some(&Value::Bool(false));
    for (key, val) in obj {
        let Some(prop) = properties.and_then(|props| props.get(key)) else {
            if forbid_additional {
                return Err(format!("unexpected field {key:?}"));
            }
            continue;
        };
        match prop.get("type").and_then(Value::as_str) {
            Some("string") => {
                let Some(s) = val.as_str() else {
                    return Err(format!("field {key:?} must be a string"));
                };
                if let Some(allowed) = prop.get("enum").and_then(Value::as_array) {
                    if !allowed.iter().any(|entry| entry.as_str() == Some(s)) {
                        return Err(format!("field {key:?} value {s:?} is not in allowed enum"));
                    }
                }
                if let Some(one_of) = prop.get("oneOf").and_then(Value::as_array) {
                    if !one_of
                        .iter()
                        .any(|entry| entry.get("const").and_then(Value::as_str) == Some(s))
                    {
                        return Err(format!(
                            "field {key:?} value {s:?} is not in allowed options"
                        ));
                    }
                }
            }
            Some("integer") => {
                let Some(n) = val.as_i64() else {
                    return Err(format!("field {key:?} must be an integer"));
                };
                if let Some(min) = prop.get("minimum").and_then(Value::as_f64) {
                    if (n as f64) < min {
                        return Err(format!("field {key:?} must be >= {min}"));
                    }
                }
                if let Some(max) = prop.get("maximum").and_then(Value::as_f64) {
                    if (n as f64) > max {
                        return Err(format!("field {key:?} must be <= {max}"));
                    }
                }
            }
            Some("number") => {
                let Some(n) = val.as_f64() else {
                    return Err(format!("field {key:?} must be a number"));
                };
                if let Some(min) = prop.get("minimum").and_then(Value::as_f64) {
                    if n < min {
                        return Err(format!("field {key:?} must be >= {min}"));
                    }
                }
                if let Some(max) = prop.get("maximum").and_then(Value::as_f64) {
                    if n > max {
                        return Err(format!("field {key:?} must be <= {max}"));
                    }
                }
            }
            Some("boolean") if !val.is_boolean() => {
                return Err(format!("field {key:?} must be a boolean"));
            }
            Some("array") if !val.is_array() => {
                return Err(format!("field {key:?} must be an array"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Convert a human guidance answer string into a schema-validated MCP
/// `ElicitResult` JSON payload (`accept` / `decline` / `cancel`).
pub fn parse_mcp_elicitation_answer(
    mode: &str,
    requested_schema: Option<&Value>,
    raw_answer: &str,
) -> Value {
    let trimmed = raw_answer.trim();
    if trimmed.is_empty() {
        return json!({"action": "decline"});
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if let Some(obj) = parsed.as_object() {
            if let Some(action) = obj.get("action").and_then(Value::as_str) {
                return match action.to_ascii_lowercase().as_str() {
                    "accept" => {
                        if mode == "form" {
                            let content = obj.get("content").cloned().unwrap_or(Value::Null);
                            if let Some(schema) = requested_schema {
                                if let Err(err) = validate_mcp_elicitation_content(schema, &content)
                                {
                                    return json!({"action": "decline", "validationError": err});
                                }
                            }
                            json!({"action": "accept", "content": content})
                        } else {
                            json!({"action": "accept"})
                        }
                    }
                    "cancel" => json!({"action": "cancel"}),
                    _ => json!({"action": "decline"}),
                };
            }
            if mode == "form" {
                if let Some(schema) = requested_schema {
                    if let Err(err) = validate_mcp_elicitation_content(schema, &parsed) {
                        return json!({"action": "decline", "validationError": err});
                    }
                }
                return json!({"action": "accept", "content": parsed});
            }
        }
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "decline" | "deny" | "reject" | "no" => return json!({"action": "decline"}),
        "cancel" | "abort" => return json!({"action": "cancel"}),
        "accept" | "approve" | "yes" | "ok" | "done" if mode == "url" => {
            return json!({"action": "accept"});
        }
        _ => {}
    }
    if mode == "form" {
        if let Some(props) = requested_schema
            .and_then(|s| s.get("properties"))
            .and_then(Value::as_object)
        {
            if props.len() == 1 {
                let (key, prop) = props.iter().next().expect("len == 1");
                let coerced = match prop.get("type").and_then(Value::as_str) {
                    Some("integer") => trimmed.parse::<i64>().ok().map(Value::from),
                    Some("number") => trimmed
                        .parse::<f64>()
                        .ok()
                        .and_then(|n| serde_json::Number::from_f64(n).map(Value::Number)),
                    Some("boolean") => match trimmed.to_ascii_lowercase().as_str() {
                        "true" | "yes" | "1" => Some(Value::Bool(true)),
                        "false" | "no" | "0" => Some(Value::Bool(false)),
                        _ => None,
                    },
                    _ => Some(Value::String(trimmed.to_owned())),
                };
                if let Some(val) = coerced {
                    let mut map = Map::new();
                    map.insert(key.clone(), val);
                    let content = Value::Object(map);
                    if let Some(schema) = requested_schema {
                        if let Err(err) = validate_mcp_elicitation_content(schema, &content) {
                            return json!({"action": "decline", "validationError": err});
                        }
                    }
                    return json!({"action": "accept", "content": content});
                }
            }
        }
    }
    json!({"action": "decline"})
}

/// Relay an MCP `elicitation/create` request to the Turn's active
/// [`PendingHumanGateRegistry`], returning a schema-validated `accept` /
/// `decline` / `cancel` reply (or `cancel` if the Turn cancels while waiting).
impl ProductionToolPort {
    #[allow(clippy::too_many_arguments)]
    pub fn relay_mcp_elicitation_via_gate(
        gates: &Arc<PendingHumanGateRegistry>,
        owner_user_id: u64,
        storage_client: Option<&Arc<tofu_storage_client::StorageV2Client>>,
        conversation_id: Option<&str>,
        turn_id: Option<&str>,
        data_root: Option<&std::path::Path>,
        params: &Value,
        cancel: &CancelToken,
    ) -> Value {
        relay_mcp_elicitation_via_gate(
            gates,
            owner_user_id,
            storage_client,
            conversation_id,
            turn_id,
            data_root,
            params,
            cancel,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn relay_mcp_elicitation_via_gate(
    gates: &Arc<PendingHumanGateRegistry>,
    owner_user_id: u64,
    storage_client: Option<&Arc<tofu_storage_client::StorageV2Client>>,
    conversation_id: Option<&str>,
    turn_id: Option<&str>,
    data_root: Option<&std::path::Path>,
    params: &Value,
    cancel: &CancelToken,
) -> Value {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ELICIT_ID: AtomicU64 = AtomicU64::new(1);

    if cancel.is_cancelled() {
        return json!({"action": "cancel"});
    }
    let server = params
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or("mcp");
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("MCP server requested input");
    let requested_schema = params.get("requestedSchema");
    let url = params.get("url").and_then(Value::as_str);

    let seq = NEXT_ELICIT_ID.fetch_add(1, Ordering::Relaxed);
    let guidance_id = params
        .get("guidanceId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("mcp-elicit:{server}:{seq}"));
    let waiter = match (storage_client, conversation_id, turn_id) {
        (Some(client), Some(conv), Some(turn)) if !conv.is_empty() && !turn.is_empty() => {
            let commit_client = Arc::clone(client);
            let commit_conv = conv.to_owned();
            let commit_turn = turn.to_owned();
            let commit_gid = guidance_id.clone();
            let Some(waiter) = gates.open_scoped_gate(
                owner_user_id,
                guidance_id.clone(),
                cancel,
                None,
                Box::new(move |response, command| {
                    commit_human_guidance_answer(
                        &commit_client,
                        owner_user_id,
                        &commit_conv,
                        &commit_turn,
                        &commit_gid,
                        response,
                        command,
                    )
                }),
            ) else {
                return json!({"action": "decline"});
            };
            let mut prompt_text = format!("[MCP:{server}] {message}");
            if let Some(u) = url {
                prompt_text.push_str(&format!("\nURL: {u}"));
            }
            let _ = super::conversation_supervision::dispatch_conversation_watch_transition(
                client,
                owner_user_id,
                conv,
                tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
                Some(turn),
                Some(&guidance_id),
                json!({
                    "guidance_id": guidance_id,
                    "source": "mcp_elicitation",
                    "server": server,
                    "mode": mode,
                    "question": prompt_text,
                    "requested_schema": requested_schema,
                    "url": url,
                }),
                data_root,
            );
            waiter
        }
        _ => match gates.open_gate(owner_user_id, guidance_id, cancel) {
            Some(waiter) => waiter,
            None => return json!({"action": "decline"}),
        },
    };

    loop {
        if cancel.is_cancelled() {
            return json!({"action": "cancel"});
        }
        if let Some(response) = waiter.wait_timeout(Duration::from_millis(50)) {
            return parse_mcp_elicitation_answer(mode, requested_schema, &response);
        }
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;

    #[test]
    fn delegated_actors_cannot_request_conversation_input() {
        for context in [
            json!({"sessionRole": "project_coordinator_l1"}),
            json!({"session_role": "task_worker_l2"}),
            json!({"dag_node_id": "actual-node", "sessionRole": "l0"}),
        ] {
            assert!(!ProductionToolPort::permits_conversation_input(
                context.as_object()
            ));
        }
        assert!(ProductionToolPort::permits_conversation_input(
            json!({"sessionRole":"l0"}).as_object()
        ));
    }

    #[test]
    fn parse_mcp_elicitation_answer_validates_schema_and_handles_all_actions() {
        let schema = json!({
            "type": "object",
            "properties": {
                "env": {"type": "string", "enum": ["dev", "prod"]},
                "count": {"type": "integer", "minimum": 1, "maximum": 10}
            },
            "required": ["env"]
        });
        assert_eq!(
            parse_mcp_elicitation_answer("form", Some(&schema), r#"{"env":"prod","count":3}"#),
            json!({"action": "accept", "content": {"env": "prod", "count": 3}})
        );
        assert_eq!(
            parse_mcp_elicitation_answer("form", Some(&schema), "decline"),
            json!({"action": "decline"})
        );
        assert_eq!(
            parse_mcp_elicitation_answer("form", Some(&schema), "cancel"),
            json!({"action": "cancel"})
        );
        let invalid = parse_mcp_elicitation_answer("form", Some(&schema), r#"{"env":"bad"}"#);
        assert_eq!(invalid["action"], "decline");
        assert!(invalid["validationError"].is_string());

        let single_prop = json!({
            "type": "object",
            "properties": {"reason": {"type": "string"}},
            "required": ["reason"]
        });
        assert_eq!(
            parse_mcp_elicitation_answer("form", Some(&single_prop), "deploy hotfix"),
            json!({"action": "accept", "content": {"reason": "deploy hotfix"}})
        );
        assert_eq!(
            parse_mcp_elicitation_answer("url", None, "done"),
            json!({"action": "accept"})
        );
    }
}
