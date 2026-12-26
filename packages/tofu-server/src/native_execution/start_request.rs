use crate::execution_host::{Message, ReasoningBlock, Role, StartRequest, TaskIdentity, ToolCall};
use http::StatusCode;
use serde_json::{json, Map, Value};
use tofu_core_rs::engine::fallback::AUTO_TURN_RETRY_MAX;
use tofu_front_host::routes::execution::TaskExecutionFailure;

use super::*;

/// Internal marker stamped ONLY by public HTTP start parsing so downstream
/// composition/port factories never grant server-trusted capabilities
/// (`router_project`, role escalation, DAG settlement, provider URL overrides)
/// to caller-submitted `/api/v4/tasks/start` payloads.
pub(crate) const PUBLIC_HTTP_START_KEY: &str = "_publicHttpStart";

/// Privileged internal keys that public HTTP `/api/v4/tasks/start` callers are
/// strictly forbidden from injecting.
const FORBIDDEN_PUBLIC_KEYS: &[&str] = &[
    "headlessCheckpoint",
    "headlessRoute",
    "sessionRole",
    "session_role",
    "dagNodeId",
    "dag_node_id",
    "dagRevision",
    "dag_revision",
    "dagSpawnAttempt",
    "dag_spawn_attempt",
    "dagCoordinatorWake",
    "dagLaneBranch",
    "dagWorktreeBase",
    "dagIsolation",
    "workerReadOnly",
    "writeScopes",
    "readScopes",
    "acceptanceChecks",
    "worktreePath",
    "worktree_path",
    "isolatedWorktree",
    "workerClaim",
    "projectPath",
    "project_path",
    "desktopEnabled",
    "desktop_enabled",
];

/// Privileged `provider.*` keys that public HTTP callers may never inject
/// (SSRF baseUrl, credential apiKey, raw wire headers/tools).
const FORBIDDEN_PUBLIC_PROVIDER_KEYS: &[&str] = &[
    "baseUrl",
    "base_url",
    "apiKey",
    "api_key",
    "extraHeaders",
    "extra_headers",
    "wireModel",
    "wire_model",
    "tools",
];

/// Safe public `provider.*` subfields permitted in sanitized public HTTP context.
const ALLOWED_PUBLIC_PROVIDER_KEYS: &[&str] = &[
    "protocol",
    "maxTokens",
    "max_tokens",
    "temperature",
    "reasoning",
    "providerId",
    "provider_id",
    "vendor",
    "contextWindow",
    "context_window",
];

/// Safe public top-level fields copied into `StartRequest.context` for
/// `native-turn` HTTP starts (never raw `messages`, `prompt`, or internal keys).
const ALLOWED_NATIVE_TURN_CONTEXT_KEYS: &[&str] = &[
    "workspace",
    "swarmAutoContinue",
    "swarm_autocontinue",
    "swarmId",
    "swarm_id",
    "swarmRunId",
    "swarm_run_id",
    "disabledTools",
    "disabled_tools",
    "searchEnabled",
    "webSearchEnabled",
    "resumed",
    "frameId",
    "frame_id",
    "maxTokens",
    "max_tokens",
    "contextWindow",
    "context_window",
    "thinkingDepth",
    "reasoning",
    "preferredProviderId",
    "providerId",
    "provider_id",
    "supportsVision",
    "supports_vision",
    "lang",
];

/// Safe public top-level fields copied into `StartRequest.context` for
/// standalone deliverable HTTP starts (`longform-report`, `slides-deck`,
/// `research`, `research-action`).
const ALLOWED_DELIVERABLE_CONTEXT_KEYS: &[&str] = &[
    "topic",
    "direction",
    "lang",
    "creative_mode",
    "action",
    "logical_budget",
    "confirm_external_writes",
    "expected_revision",
    "swarmAutoContinue",
    "swarm_autocontinue",
    "swarmId",
    "swarm_id",
    "swarmRunId",
    "swarm_run_id",
    "maxTokens",
    "max_tokens",
    "thinkingDepth",
    "reasoning",
    "preferredProviderId",
    "providerId",
    "provider_id",
];

fn reject_privileged_public_fields(obj: &Map<String, Value>) -> Result<(), TaskExecutionFailure> {
    let paid_scope = tofu_core_rs::engine::storage_v2::PAID_CONTEXT;
    if obj.contains_key("headlessCheckpoint") || obj.contains_key(paid_scope) {
        return Err(invalid(
            "headlessCheckpoint",
            "Only the agent route can admit a headless task.",
        ));
    }
    for key in obj.keys() {
        if key.starts_with('_') || FORBIDDEN_PUBLIC_KEYS.contains(&key.as_str()) {
            return Err(invalid(
                key,
                "Privileged internal execution fields cannot be supplied on public task start.",
            ));
        }
    }
    if let Some(provider_val) = obj.get("provider").filter(|v| !v.is_null()) {
        let Some(provider_obj) = provider_val.as_object() else {
            return Err(invalid("provider", "`provider` must be an object"));
        };
        for key in provider_obj.keys() {
            if key.starts_with('_') || FORBIDDEN_PUBLIC_PROVIDER_KEYS.contains(&key.as_str()) {
                return Err(invalid(
                    &format!("provider.{key}"),
                    "Provider endpoint/credential overrides cannot be supplied on public task start.",
                ));
            }
        }
    }
    Ok(())
}

fn sanitize_public_provider(obj: &Map<String, Value>) -> Option<Value> {
    let provider_obj = obj.get("provider").and_then(Value::as_object)?;
    let mut sanitized = Map::new();
    for &key in ALLOWED_PUBLIC_PROVIDER_KEYS {
        if let Some(val) = provider_obj.get(key) {
            if !val.is_null() {
                sanitized.insert(key.to_owned(), val.clone());
            }
        }
    }
    (!sanitized.is_empty()).then_some(Value::Object(sanitized))
}

fn build_sanitized_public_context(
    obj: &Map<String, Value>,
    kind: &'static str,
    allowed_keys: &[&str],
) -> Map<String, Value> {
    let mut context = Map::new();
    context.insert("kind".to_owned(), json!(kind));
    context.insert("taskKind".to_owned(), json!(kind));
    context.insert(PUBLIC_HTTP_START_KEY.to_owned(), json!(true));
    for &key in allowed_keys {
        if let Some(val) = obj.get(key) {
            if !val.is_null() {
                context.insert(key.to_owned(), val.clone());
            }
        }
    }
    if let Some(provider) = sanitize_public_provider(obj) {
        context.insert("provider".to_owned(), provider);
    }
    context
}

/// Trusted server-side parser used ONLY by `start_headless_client_task_impl`
/// (never exposed to public `POST /api/v4/tasks/start`). Preserves the
/// server-resolved provider/headless route and paid billing scope without
/// cloning `messages` into `StartRequest.context`.
pub(super) fn parse_headless_start_request(
    owner_user_id: u64,
    body: &Value,
) -> Result<StartRequest, TaskExecutionFailure> {
    let Some(obj) = body.as_object() else {
        return Err(invalid("body", "start payload must be a JSON object"));
    };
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
    let paid_scope = tofu_core_rs::engine::storage_v2::PAID_CONTEXT;
    let has_paid = obj.contains_key(paid_scope);
    let auto_turn_retry_max = if has_paid {
        0
    } else {
        obj.get("autoTurnRetryMax")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(AUTO_TURN_RETRY_MAX)
    };
    let checkpoint = obj
        .get("checkpoint")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            invalid(
                "checkpoint",
                "Expected the accepted headless task checkpoint.",
            )
        })?;
    let mut context = Map::new();
    context.insert("kind".to_owned(), json!("native-turn"));
    context.insert("taskKind".to_owned(), json!("native-turn"));
    context.insert("headlessCheckpoint".to_owned(), checkpoint.clone());
    for key in ["provider", "headlessRoute", paid_scope, "workspace"] {
        if let Some(val) = obj.get(key) {
            if !val.is_null() {
                context.insert(key.to_owned(), val.clone());
            }
        }
    }
    Ok(StartRequest {
        identity,
        model: field("model")?,
        fallback_model,
        auto_turn_retry_max,
        messages,
        content,
        base_revision,
        context: Value::Object(context),
    })
}

#[cfg(test)]
pub(super) fn to_start_request(
    owner_user_id: u64,
    body: &Value,
) -> Result<StartRequest, TaskExecutionFailure> {
    parse_start_request(owner_user_id, body, None).map(|(_, request)| request)
}

pub(super) fn parse_start_request(
    owner_user_id: u64,
    body: &Value,
    default_model: Option<&str>,
) -> Result<(&'static str, StartRequest), TaskExecutionFailure> {
    let Some(obj) = body.as_object() else {
        return Err(invalid("body", "start payload must be a JSON object"));
    };
    reject_privileged_public_fields(obj)?;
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
            .unwrap_or(AUTO_TURN_RETRY_MAX);
        let context = build_sanitized_public_context(obj, kind, ALLOWED_NATIVE_TURN_CONTEXT_KEYS);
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
                context: Value::Object(context),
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
        other => {
            return Err(invalid(
                "kind",
                &format!("Unsupported native execution kind: '{other}'"),
            ));
        }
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
        .unwrap_or(AUTO_TURN_RETRY_MAX);

    let mut context = build_sanitized_public_context(obj, kind, ALLOWED_DELIVERABLE_CONTEXT_KEYS);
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

pub(super) fn synthesize_deliverable_messages(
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

pub(super) fn parse_messages(body: &Value) -> Result<Vec<Message>, TaskExecutionFailure> {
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
