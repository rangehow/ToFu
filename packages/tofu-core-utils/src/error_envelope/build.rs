//! Envelope construction (`make_envelope`, `from_exception`,
//! `normalize_envelope`, and `BadRequest.to_envelope`).

use std::fmt::Write as _;

use serde_json::{Map, Value};

use crate::error::CoreUtilsResult;
use crate::error_envelope::classify::{classify_exc_info, is_host_thread_refusal_info, ExcInfo};
use crate::error_envelope::constants::{
    is_core_field, is_retryable_kind, is_valid_kind, is_warning_kind, lookup_title, SEVERITIES,
};
use crate::error_envelope::schema::{is_complete_envelope_map, is_envelope_map};

const FLOOD_MESSAGE: &str = concat!(
    "⚠️ 响应中重复工具调用超限，已主动停止\n",
    "Repeated tool calls exceeded the response limit; stopped locally"
);

const FLOOD_HINT: &str = concat!(
    "同一响应包含过多同参数调用，未采纳该工具批次。",
    "可手动重试；若再次发生，可切换模型或供应商。",
    "这不表示服务宕机，重复来源请查看请求溯源。\n",
    "The repeated tool batch was not adopted. Retry manually, or ",
    "switch model/provider if it recurs. This does not indicate an ",
    "outage; inspect request evidence for the repetition source."
);

const UPLOAD_TIMEOUT_MESSAGE: &str = "⚠️ 请求正文上传超时\nRequest upload timed out";

const UPLOAD_TIMEOUT_HINT: &str = concat!(
    "请求正文没有完整送达模型网关，上传途中的连接停滞了；",
    "同一请求已在新建连接上重试。可直接重新发送；只有同一请求",
    "反复停滞时才需要缩减上下文或图片。\n",
    "The request body did not finish uploading — the connection ",
    "stalled mid-transfer. The unchanged request was already ",
    "resent on a fresh connection; retrying is safe. Reduce ",
    "context or images only if the same request keeps stalling."
);

const CODEX_STORAGE_FULL_MESSAGE: &str = concat!(
    "⚠️ Codex 主目录空间或 inode 不足，无法读取共享登录凭据\n",
    "Codex home storage is full; shared sign-in credentials unavailable"
);

const CODEX_STORAGE_FULL_HINT: &str = concat!(
    "尚未向模型发送请求，无需重新登录。请释放 Codex 主目录所在卷的空间或 inode 后重试；",
    "若持续失败，请检查「设置 → 订阅登录」中的共享登录来源，并查看错误详情中的原因。\n",
    "The model request was not sent and no re-login is needed. Free space ",
    "or inodes on the Codex home volume and retry; if it persists, check the shared ",
    "sign-in source in Settings → Subscription sign-in and the reason in ",
    "error details."
);

const CODEX_CRED_UNAVAILABLE_MESSAGE: &str = concat!(
    "⚠️ 无法读取 Codex 共享登录凭据\n",
    "Codex shared sign-in credentials unavailable"
);

const CODEX_CRED_UNAVAILABLE_HINT: &str = concat!(
    "尚未向模型发送请求。可重试；若持续失败，请检查「设置 → 订阅登录」中的",
    "共享登录来源，并查看错误详情中的原因。无需仅凭此提示重新登录。\n",
    "The model request was not sent. Retry; if it persists, check the shared ",
    "sign-in source in Settings → Subscription sign-in and the reason in ",
    "error details. This failure alone does not establish session expiry."
);

const LOCAL_PROMPT_ADMISSION_MESSAGE: &str =
    "⚠️ 本地提示词准入检查未通过，未发送模型请求\nLocal prompt admission refused; no model request sent";

const LOCAL_PROMPT_SCHEMA_FLOOR_HINT: &str = concat!(
    "所选工具的定义已超过本地提示词预算；仅压缩对话历史无法解决。",
    "请检查提示词预算配置或减少本轮启用的工具。\n",
    "The selected tool schemas alone exceed the local prompt budget; ",
    "compacting conversation history alone cannot fix this. ",
    "Check prompt-budget configuration or enable fewer tools for this round."
);

const LOCAL_PROMPT_SUMMARY_ROUTE_HINT: &str = concat!(
    "本轮需要上下文摘要，但没有可用的已授权摘要路由。请检查摘要路由配置。\n",
    "This round requires a context summary, but no owned summary route ",
    "is available. Check summary-route configuration."
);

const LOCAL_PROMPT_BUDGET_HINT: &str = concat!(
    "必要上下文超过本地提示词预算。请检查提示词预算配置及本轮所需上下文。\n",
    "Required context exceeds the local prompt budget. Check prompt-budget ",
    "configuration and the context required for this round."
);

const MESSAGE_INPUT_SCOPE_MESSAGE: &str = concat!(
    "⚠️ 本地输入上下文校验失败，本次模型请求未发送\n",
    "Local input context validation failed; this model request was not sent"
);

const MESSAGE_INPUT_SCOPE_HINT: &str = concat!(
    "请检查会话所属项目、消息来源及当前执行权限，确认有效后重新发起任务。",
    "若持续失败，请检查 logs/error.log。\n",
    "Check the conversation project, message source and current execution ",
    "authority before starting a new turn. If this persists, inspect logs/error.log."
);

const TURN_REQUIREMENTS_DEADLINE_MESSAGE: &str = concat!(
    "⚠️ 本地任务要求读取超时，尚未发送本轮模型请求\n",
    "Local task requirements read timed out; this model request was not sent"
);

const TURN_REQUIREMENTS_DEADLINE_HINT: &str = concat!(
    "当前任务要求无法及时读取，本轮已在模型调用前停止，未使用旧要求继续执行。",
    "可重试；若持续发生，请检查本地存储健康与上下文读取日志。更换模型不能解决此读取故障。\n",
    "The current requirements were not available in time. This round stopped ",
    "before the model call and did not use stale requirements. Retry; if it ",
    "persists, inspect local storage health and context-read logs. ",
    "Switching models cannot fix this local read failure."
);

const HOST_THREAD_REFUSAL_MESSAGE: &str = concat!(
    "⚠️ 服务器无法创建新线程，本轮已停止\n",
    "The server could not start a new thread; this turn stopped"
);

const HOST_THREAD_REFUSAL_HINT: &str = concat!(
    "主机线程/进程数已达上限（例如容器 pids 限制或 ulimit -u），",
    "与模型和 API Key 无关。请在主机负载下降后重试；若反复出现，",
    "请检查主机上的线程/进程占用与 pids 限制。\n",
    "The host reached its thread/process limit (for example a ",
    "container pids limit or ulimit -u); the model and API keys ",
    "are not at fault. Retry once host load drops; if it recurs, ",
    "inspect thread/process usage and the pids limit on the host."
);

pub fn py_slice_prefix(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn py_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn py_str_or(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(val) if py_is_truthy(val) => match val {
            Value::String(s) => s.clone(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            other => other.to_string(),
        },
        _ => default.to_string(),
    }
}

#[derive(Default)]
pub struct MakeEnvelopeParams<'a> {
    pub kind: Option<&'a str>,
    pub message: &'a str,
    pub detail: &'a str,
    pub model: &'a str,
    pub context: &'a str,
    pub source: &'a str,
    pub raw: &'a str,
    pub severity: Option<&'a str>,
    pub retryable: Option<bool>,
    pub hint: Option<&'a str>,
    pub title_key: Option<&'a str>,
    pub hint_key: Option<&'a str>,
    pub extensions: Option<&'a Map<String, Value>>,
}

/// Build a canonical envelope map and report whether `kind` was unknown.
pub fn build_make_envelope(params: &MakeEnvelopeParams<'_>) -> (Map<String, Value>, bool) {
    let (kind, unknown_kind) = match params.kind {
        Some(k) if is_valid_kind(k) => (k, false),
        _ => ("generic", true),
    };

    let message_overridden = !params.message.is_empty();
    let hint_overridden = params.hint.is_some();

    let title_entry = lookup_title(kind);

    let message = if message_overridden {
        params.message.to_string()
    } else if !params.model.is_empty() {
        format!(
            "{}（模型：{}）\n{} (model: {})",
            title_entry.cn_title, params.model, title_entry.en_title, params.model
        )
    } else {
        format!("{}\n{}", title_entry.cn_title, title_entry.en_title)
    };

    let hint = match params.hint {
        Some(custom) => custom.to_string(),
        None => {
            if !title_entry.cn_hint.is_empty() && !title_entry.en_hint.is_empty() {
                format!(
                    "解决办法 / How to fix:\n{}\n\n{}",
                    title_entry.cn_hint, title_entry.en_hint
                )
            } else if !title_entry.cn_hint.is_empty() {
                title_entry.cn_hint.to_string()
            } else {
                title_entry.en_hint.to_string()
            }
        }
    };

    let severity = params.severity.unwrap_or_else(|| {
        if is_warning_kind(kind) {
            "warning"
        } else {
            "error"
        }
    });
    let retryable = params.retryable.unwrap_or_else(|| is_retryable_kind(kind));

    let raw = py_slice_prefix(params.raw, 300);
    let detail = py_slice_prefix(params.detail, 300);

    let mut env = Map::new();
    env.insert("kind".into(), Value::String(kind.to_string()));
    env.insert("severity".into(), Value::String(severity.to_string()));
    env.insert("retryable".into(), Value::Bool(retryable));
    env.insert("message".into(), Value::String(message));
    env.insert("hint".into(), Value::String(hint));
    env.insert("detail".into(), Value::String(detail));
    env.insert("model".into(), Value::String(params.model.to_string()));
    env.insert("context".into(), Value::String(params.context.to_string()));
    env.insert("source".into(), Value::String(params.source.to_string()));
    env.insert("raw".into(), Value::String(raw));

    if !message_overridden {
        let tk = params
            .title_key
            .filter(|k| !k.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("err.k.{kind}.title"));
        env.insert("titleKey".into(), Value::String(tk));
    }

    let resolved_hint_key = match params.hint_key {
        None if !hint_overridden => Some(format!("err.k.{kind}.hint")),
        Some(k) if !k.is_empty() => Some(k.to_string()),
        _ => None,
    };
    if let Some(hk) = resolved_hint_key {
        env.insert("hintKey".into(), Value::String(hk));
    }

    if let Some(ext) = params.extensions {
        for (k, v) in ext {
            if !is_core_field(k) {
                env.insert(k.clone(), v.clone());
            }
        }
    }

    (env, unknown_kind)
}

/// Normalize a dict into a valid envelope. Returns `None` when the dict is
/// already valid and should pass through untouched (preserving Python object identity).
pub fn normalize_dict_envelope(
    dict: &Map<String, Value>,
    fallback_raw: &str,
    context: &str,
    source: &str,
    require_complete: bool,
) -> Option<Map<String, Value>> {
    if is_envelope_map(dict) && (!require_complete || is_complete_envelope_map(dict)) {
        return None;
    }

    let kind = dict
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| is_valid_kind(k))
        .unwrap_or("generic");
    let message = dict
        .get("message")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .unwrap_or("");
    let detail = py_slice_prefix(&py_str_or(dict.get("detail"), ""), 300);
    let model = py_str_or(dict.get("model"), "");
    let ctx = py_str_or(dict.get("context"), context);
    let src = py_str_or(dict.get("source"), source);

    let raw_source = match dict.get("raw") {
        Some(v) if py_is_truthy(v) => py_str_or(Some(v), ""),
        _ if !fallback_raw.is_empty() => fallback_raw.to_string(),
        _ => serde_json::to_string(dict).unwrap_or_default(),
    };
    let raw = py_slice_prefix(&raw_source, 300);

    let severity = dict
        .get("severity")
        .and_then(Value::as_str)
        .filter(|s| SEVERITIES.contains(s));
    let retryable = dict.get("retryable").and_then(Value::as_bool);
    let hint = dict.get("hint").and_then(Value::as_str);

    let (mut normalized, _) = build_make_envelope(&MakeEnvelopeParams {
        kind: Some(kind),
        message,
        detail: &detail,
        model: &model,
        context: &ctx,
        source: &src,
        raw: &raw,
        severity,
        retryable,
        hint,
        title_key: None,
        hint_key: None,
        extensions: None,
    });

    for (k, v) in dict {
        if !is_core_field(k) {
            normalized.insert(k.clone(), v.clone());
        }
    }

    Some(normalized)
}

pub fn normalize_str_envelope(s: &str, context: &str, source: &str) -> Map<String, Value> {
    if is_valid_kind(s) {
        let (env, _) = build_make_envelope(&MakeEnvelopeParams {
            kind: Some(s),
            context,
            source,
            ..Default::default()
        });
        env
    } else {
        let (env, _) = build_make_envelope(&MakeEnvelopeParams {
            kind: Some("generic"),
            detail: s,
            context,
            source,
            raw: s,
            ..Default::default()
        });
        env
    }
}

pub fn normalize_other_envelope(raw_text: &str, context: &str, source: &str) -> Map<String, Value> {
    let clipped = py_slice_prefix(raw_text, 300);
    let (env, _) = build_make_envelope(&MakeEnvelopeParams {
        kind: Some("generic"),
        detail: &clipped,
        context,
        source,
        raw: &clipped,
        ..Default::default()
    });
    env
}

pub fn op_make_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str);
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let context = payload.get("context").and_then(Value::as_str).unwrap_or("");
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let severity = payload.get("severity").and_then(Value::as_str);
    let retryable = payload.get("retryable").and_then(Value::as_bool);
    let hint = payload.get("hint").and_then(Value::as_str);
    let title_key = payload.get("title_key").and_then(Value::as_str);
    let hint_key = payload.get("hint_key").and_then(Value::as_str);
    let extensions = payload.get("extensions").and_then(Value::as_object);

    let (env, unknown_kind) = build_make_envelope(&MakeEnvelopeParams {
        kind,
        message,
        detail,
        model,
        context,
        source,
        raw,
        severity,
        retryable,
        hint,
        title_key,
        hint_key,
        extensions,
    });

    let mut out = Map::new();
    out.insert("envelope".into(), Value::Object(env));
    out.insert("unknown_kind".into(), Value::Bool(unknown_kind));
    Ok(Value::Object(out))
}

pub fn op_from_exception(payload: &Value) -> CoreUtilsResult<Value> {
    let exc_val = payload.get("exc").unwrap_or(&Value::Null);
    let info = ExcInfo::from_value(exc_val);

    let explicit_kind = payload.get("kind").filter(|v| !v.is_null());
    let kind_str: Option<String> = match explicit_kind {
        Some(v) => v.as_str().map(ToString::to_string),
        None => Some(classify_exc_info(&info)),
    };

    let mut raw = info.message.clone();
    let mut model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let context = payload.get("context").and_then(Value::as_str).unwrap_or("");
    let mut source = payload
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("llm")
        .to_string();

    if info.has_mro_name("EventDeliveryError") || info.has_mro_name("EventDeliveryRevoked") {
        source = "task-event-delivery".to_string();
        model.clear();
        if let Some(ref cause) = info.cause {
            raw = format!("{raw}: {}: {}", cause.type_name, cause.message);
        }
    }

    let mut message = payload
        .get("flood_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut hint: Option<String> = payload
        .get("flood_hint")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut extensions: Option<Map<String, Value>> = payload
        .get("flood_extensions")
        .and_then(Value::as_object)
        .cloned();

    // Also support direct Rust calls for ProviderToolCallFloodError without Python anchor overrides.
    if extensions.is_none()
        && info.has_mro_qualname("lib.llm.llm_errors.ProviderToolCallFloodError")
    {
        message = FLOOD_MESSAGE.to_string();
        hint = Some(FLOOD_HINT.to_string());
        let mut ext = Map::new();
        ext.insert(
            "failureStage".into(),
            info.failure_stage
                .clone()
                .unwrap_or_else(|| Value::String("provider_response".into())),
        );
        ext.insert(
            "providerErrorCode".into(),
            Value::String("tool_call_flood".into()),
        );
        ext.insert(
            "identicalToolCalls".into(),
            info.count.clone().unwrap_or(Value::Null),
        );
        ext.insert(
            "identicalToolCallLimit".into(),
            info.limit.clone().unwrap_or(Value::Null),
        );
        ext.insert("autoRetryExhausted".into(), Value::Bool(true));
        if let Some(Value::Object(ref ev)) = info.tool_call_evidence {
            ext.insert("toolCallEvidence".into(), Value::Object(ev.clone()));
        }
        if let Some(Value::Object(ref ar)) = info.raw_archive_ref {
            ext.insert("rawArchiveRef".into(), Value::Object(ar.clone()));
        }
        extensions = Some(ext);
    }

    if info.has_mro_qualname("lib.llm.llm_errors.RequestTransportError") {
        let mut ext = Map::new();
        ext.insert(
            "failureStage".into(),
            info.failure_stage.clone().unwrap_or(Value::Null),
        );
        ext.insert(
            "transportReason".into(),
            info.transport_reason.clone().unwrap_or(Value::Null),
        );
        ext.insert(
            "transportCause".into(),
            info.cause_type.clone().unwrap_or(Value::Null),
        );
        if let Some(ref rb) = info.request_bytes {
            ext.insert("requestBytes".into(), rb.clone());
        }
        if let Some(ref ts) = info.timeout_seconds {
            ext.insert("timeoutSeconds".into(), ts.clone());
        }
        extensions = Some(ext);
        if info.failure_stage.as_ref().and_then(Value::as_str) == Some("upload") {
            message = UPLOAD_TIMEOUT_MESSAGE.to_string();
            hint = Some(UPLOAD_TIMEOUT_HINT.to_string());
        }
    }

    if let Some(sc) = info.status_code.filter(|&code| (100..=599).contains(&code)) {
        let mut ext = Map::new();
        ext.insert("statusCode".into(), Value::Number(sc.into()));
        extensions = Some(ext);
    }

    if let Some(Value::Object(ref bs)) = info.billing_stop {
        let ext = extensions.get_or_insert_with(Map::new);
        ext.insert("billingStop".into(), Value::Object(bs.clone()));
    }

    let mut severity: Option<&str> = None;
    let mut retryable: Option<bool> = None;

    if info.type_name.contains("StorageError") {
        retryable = Some(info.retryable.unwrap_or(true));
    }

    let is_local_prep = info.has_mro_qualname("lib.llm.llm_errors.LocalRequestPreparationError");
    let cred_error = if is_local_prep {
        info.cause.as_ref().and_then(|c| {
            if c.mro_qualnames
                .iter()
                .any(|q| q == "lib.llm.llm_errors.SubscriptionCredentialUnavailableError")
            {
                Some((
                    c.reason.as_deref().unwrap_or(""),
                    c.credential_source.as_deref().unwrap_or(""),
                    c.transient.unwrap_or(false),
                ))
            } else {
                None
            }
        })
    } else if info.has_mro_qualname("lib.llm.llm_errors.SubscriptionCredentialUnavailableError") {
        Some((
            info.reason.as_deref().unwrap_or(""),
            info.credential_source.as_deref().unwrap_or(""),
            info.transient.unwrap_or(false),
        ))
    } else {
        None
    };

    if let Some((reason, cred_source, transient)) = cred_error {
        if reason == "codex_home_storage_full" {
            message = CODEX_STORAGE_FULL_MESSAGE.to_string();
            hint = Some(CODEX_STORAGE_FULL_HINT.to_string());
        } else {
            message = CODEX_CRED_UNAVAILABLE_MESSAGE.to_string();
            hint = Some(CODEX_CRED_UNAVAILABLE_HINT.to_string());
        }
        severity = Some("warning");
        retryable = Some(transient);
        let mut ext = Map::new();
        ext.insert(
            "credentialSource".into(),
            Value::String(cred_source.to_string()),
        );
        ext.insert("authIssue".into(), Value::String(reason.to_string()));
        ext.insert(
            "failureStage".into(),
            Value::String("subscription_credentials".into()),
        );
        ext.insert("providerReached".into(), Value::Bool(false));
        extensions = Some(ext);
    }

    if info.has_mro_qualname("lib.llm.llm_errors.PromptTooLongError")
        && info.origin.as_deref() == Some("local")
    {
        let reason = info.reason.as_deref().unwrap_or("");
        message = LOCAL_PROMPT_ADMISSION_MESSAGE.to_string();
        hint = Some(
            match reason {
                "tool_schema_floor" => LOCAL_PROMPT_SCHEMA_FLOOR_HINT,
                "summary_route_unavailable" => LOCAL_PROMPT_SUMMARY_ROUTE_HINT,
                _ => LOCAL_PROMPT_BUDGET_HINT,
            }
            .to_string(),
        );
        let mut ext = Map::new();
        ext.insert("origin".into(), Value::String("local".into()));
        ext.insert("providerReached".into(), Value::Bool(false));
        ext.insert("reason".into(), Value::String(reason.to_string()));
        ext.insert(
            "failureStage".into(),
            Value::String("prompt_admission".into()),
        );

        let mut new_raw = format!("Local prompt admission refused: {reason}");
        for (val_opt, field) in [
            (&info.tool_schema_tokens, "toolSchemaTokens"),
            (&info.prompt_budget_tokens, "promptBudgetTokens"),
            (&info.total_tokens, "totalTokens"),
            (&info.context_window_tokens, "contextWindowTokens"),
        ] {
            if let Some(v) = val_opt {
                ext.insert(field.into(), v.clone());
                if let Some(n) = v.as_i64() {
                    let _ = write!(new_raw, "; {field}={n}");
                } else if let Some(n) = v.as_u64() {
                    let _ = write!(new_raw, "; {field}={n}");
                } else {
                    let _ = write!(new_raw, "; {field}={v}");
                }
            }
        }
        extensions = Some(ext);
        raw = new_raw;
        source = "prompt-admission".to_string();
        retryable = Some(false);
    }

    if info.has_mro_qualname("lib.llm.llm_errors.ContextCompactionError") {
        let mut ext = Map::new();
        ext.insert("origin".into(), Value::String("local".into()));
        ext.insert("providerReached".into(), Value::Bool(false));
        ext.insert(
            "failureStage".into(),
            Value::String("context_compaction".into()),
        );
        if let Some(r) = info.reason.as_deref().filter(|r| !r.is_empty()) {
            ext.insert("reason".into(), Value::String(r.to_string()));
        }
        extensions = Some(ext);
        if source.is_empty() {
            source = "prompt-admission".to_string();
        }
    }

    if info.has_mro_qualname("lib.agent_core.context_errors.MessageInputScopeError") {
        source = "context-admission".to_string();
        model.clear();
        message = MESSAGE_INPUT_SCOPE_MESSAGE.to_string();
        hint = Some(MESSAGE_INPUT_SCOPE_HINT.to_string());
        retryable = Some(false);
        let mut ext = Map::new();
        ext.insert("origin".into(), Value::String("local".into()));
        ext.insert("providerReached".into(), Value::Bool(false));
        ext.insert(
            "failureStage".into(),
            info.failure_stage.clone().unwrap_or(Value::Null),
        );
        extensions = Some(ext);
    }

    if info.has_mro_qualname("lib.agent_core.context_errors.TurnRequirementsDeadlineError") {
        source = "context-acquisition".to_string();
        model.clear();
        message = TURN_REQUIREMENTS_DEADLINE_MESSAGE.to_string();
        hint = Some(TURN_REQUIREMENTS_DEADLINE_HINT.to_string());
        retryable = Some(true);
        let mut ext = Map::new();
        ext.insert("origin".into(), Value::String("local".into()));
        ext.insert("providerReached".into(), Value::Bool(false));
        ext.insert(
            "failureStage".into(),
            info.failure_stage.clone().unwrap_or(Value::Null),
        );
        ext.insert(
            "timeoutSeconds".into(),
            info.timeout_seconds.clone().unwrap_or(Value::Null),
        );
        extensions = Some(ext);
    }

    if is_host_thread_refusal_info(&info) {
        model.clear();
        message = HOST_THREAD_REFUSAL_MESSAGE.to_string();
        hint = Some(HOST_THREAD_REFUSAL_HINT.to_string());
        retryable = Some(true);
        let mut ext = Map::new();
        ext.insert("origin".into(), Value::String("local".into()));
        ext.insert("failureStage".into(), Value::String("thread_start".into()));
        if is_local_prep {
            ext.insert("providerReached".into(), Value::Bool(false));
        }
        extensions = Some(ext);
    }

    let detail = py_slice_prefix(&raw, 200);
    let (env, unknown_kind) = build_make_envelope(&MakeEnvelopeParams {
        kind: kind_str.as_deref(),
        message: &message,
        detail: &detail,
        model: &model,
        context,
        source: &source,
        raw: &raw,
        severity,
        retryable,
        hint: hint.as_deref(),
        title_key: None,
        hint_key: None,
        extensions: extensions.as_ref(),
    });

    let mut out = Map::new();
    out.insert("envelope".into(), Value::Object(env));
    out.insert("unknown_kind".into(), Value::Bool(unknown_kind));
    Ok(Value::Object(out))
}

pub fn op_normalize_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let value_type = payload
        .get("value_type")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let context = payload.get("context").and_then(Value::as_str).unwrap_or("");
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    let require_complete = payload
        .get("require_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out = Map::new();
    match value_type {
        "dict" => {
            let fallback_raw = payload
                .get("fallback_raw")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(dict) = payload.get("dict_value").and_then(Value::as_object) {
                match normalize_dict_envelope(dict, fallback_raw, context, source, require_complete)
                {
                    None => {
                        out.insert("passthrough".into(), Value::Bool(true));
                        out.insert("envelope".into(), Value::Null);
                    }
                    Some(env) => {
                        out.insert("passthrough".into(), Value::Bool(false));
                        out.insert("envelope".into(), Value::Object(env));
                    }
                }
            } else {
                out.insert("passthrough".into(), Value::Bool(false));
                out.insert("envelope".into(), Value::Null);
            }
        }
        "str" => {
            let s = payload
                .get("str_value")
                .and_then(Value::as_str)
                .unwrap_or("");
            let env = normalize_str_envelope(s, context, source);
            out.insert("passthrough".into(), Value::Bool(false));
            out.insert("envelope".into(), Value::Object(env));
        }
        "other" => {
            let s = payload
                .get("str_value")
                .and_then(Value::as_str)
                .unwrap_or("");
            let env = normalize_other_envelope(s, context, source);
            out.insert("passthrough".into(), Value::Bool(false));
            out.insert("envelope".into(), Value::Object(env));
        }
        _ => {
            out.insert("passthrough".into(), Value::Bool(false));
            out.insert("envelope".into(), Value::Null);
        }
    }
    Ok(Value::Object(out))
}

pub fn op_bad_request_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
    let mut env = Map::new();
    env.insert("kind".into(), Value::String("bad_request".into()));
    env.insert("detail".into(), Value::String(detail.to_string()));
    if let Some(field) = payload.get("field").filter(|v| py_is_truthy(v)) {
        env.insert("field".into(), field.clone());
    }
    Ok(Value::Object(env))
}
