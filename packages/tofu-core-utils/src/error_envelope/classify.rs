//! Exception -> `kind` classification rules for typed error envelopes.

use serde_json::Value;

use crate::error::CoreUtilsResult;

/// CPython's `Thread.start()` text when `pthread_create` fails with `EAGAIN`.
pub const CPYTHON_THREAD_START_REFUSAL: &str = "can't start new thread";

const PROGRAMMING_BUILTIN_QUALNAMES: &[&str] = &[
    "builtins.TypeError",
    "builtins.AttributeError",
    "builtins.KeyError",
    "builtins.IndexError",
    "builtins.NameError",
    "builtins.UnboundLocalError",
    "builtins.ValueError",
    "builtins.AssertionError",
    "builtins.ZeroDivisionError",
];

#[derive(Debug, Default)]
pub struct CauseInfo {
    pub type_name: String,
    pub message: String,
    pub mro_qualnames: Vec<String>,
    pub reason: Option<String>,
    pub credential_source: Option<String>,
    pub transient: Option<bool>,
}

#[derive(Debug, Default)]
pub struct ExcInfo {
    pub type_name: String,
    pub mro_names: Vec<String>,
    pub mro_qualnames: Vec<String>,
    pub message: String,
    pub status_code: Option<i64>,
    pub is_gateway: bool,
    pub is_quota: bool,
    pub error_kind: Option<String>,
    pub stage: Option<String>,
    pub code: String,
    pub cause: Option<CauseInfo>,
    pub retryable: Option<bool>,
    pub billing_stop: Option<Value>,
    pub failure_stage: Option<Value>,
    pub transport_reason: Option<Value>,
    pub cause_type: Option<Value>,
    pub request_bytes: Option<Value>,
    pub timeout_seconds: Option<Value>,
    pub origin: Option<String>,
    pub reason: Option<String>,
    pub credential_source: Option<String>,
    pub transient: Option<bool>,
    pub tool_schema_tokens: Option<Value>,
    pub prompt_budget_tokens: Option<Value>,
    pub total_tokens: Option<Value>,
    pub context_window_tokens: Option<Value>,
    pub count: Option<Value>,
    pub limit: Option<Value>,
    pub tool_call_evidence: Option<Value>,
    pub raw_archive_ref: Option<Value>,
}

fn str_list_field(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn opt_string_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(ToString::to_string)
}

fn opt_value_field(v: &Value, key: &str) -> Option<Value> {
    v.get(key).filter(|val| !val.is_null()).cloned()
}

impl ExcInfo {
    pub fn from_value(v: &Value) -> Self {
        let cause = v.get("cause").filter(|c| c.is_object()).map(|c| CauseInfo {
            type_name: opt_string_field(c, "type_name").unwrap_or_default(),
            message: opt_string_field(c, "message").unwrap_or_default(),
            mro_qualnames: str_list_field(c, "mro_qualnames"),
            reason: opt_string_field(c, "reason"),
            credential_source: opt_string_field(c, "credential_source"),
            transient: c.get("transient").and_then(Value::as_bool),
        });
        Self {
            type_name: opt_string_field(v, "type_name").unwrap_or_default(),
            mro_names: str_list_field(v, "mro_names"),
            mro_qualnames: str_list_field(v, "mro_qualnames"),
            message: opt_string_field(v, "message").unwrap_or_default(),
            status_code: v.get("status_code").and_then(Value::as_i64),
            is_gateway: v
                .get("is_gateway")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_quota: v.get("is_quota").and_then(Value::as_bool).unwrap_or(false),
            error_kind: opt_string_field(v, "error_kind"),
            stage: opt_string_field(v, "stage"),
            code: opt_string_field(v, "code").unwrap_or_default(),
            cause,
            retryable: v.get("retryable").and_then(Value::as_bool),
            billing_stop: opt_value_field(v, "billing_stop"),
            failure_stage: opt_value_field(v, "failure_stage"),
            transport_reason: opt_value_field(v, "transport_reason"),
            cause_type: opt_value_field(v, "cause_type"),
            request_bytes: opt_value_field(v, "request_bytes"),
            timeout_seconds: opt_value_field(v, "timeout_seconds"),
            origin: opt_string_field(v, "origin"),
            reason: opt_string_field(v, "reason"),
            credential_source: opt_string_field(v, "credential_source"),
            transient: v.get("transient").and_then(Value::as_bool),
            tool_schema_tokens: opt_value_field(v, "tool_schema_tokens"),
            prompt_budget_tokens: opt_value_field(v, "prompt_budget_tokens"),
            total_tokens: opt_value_field(v, "total_tokens"),
            context_window_tokens: opt_value_field(v, "context_window_tokens"),
            count: opt_value_field(v, "count"),
            limit: opt_value_field(v, "limit"),
            tool_call_evidence: opt_value_field(v, "tool_call_evidence"),
            raw_archive_ref: opt_value_field(v, "raw_archive_ref"),
        }
    }

    pub fn has_mro_name(&self, name: &str) -> bool {
        self.mro_names.iter().any(|n| n == name)
    }

    pub fn has_mro_qualname(&self, qualname: &str) -> bool {
        self.mro_qualnames.iter().any(|q| q == qualname)
    }

    pub fn cause_has_mro_qualname(&self, qualname: &str) -> bool {
        self.cause
            .as_ref()
            .is_some_and(|c| c.mro_qualnames.iter().any(|q| q == qualname))
    }
}

pub fn is_host_thread_refusal_info(info: &ExcInfo) -> bool {
    if info.has_mro_qualname("lib.llm.llm_errors.LocalRequestPreparationError") {
        return info.stage.as_deref() == Some("thread_start");
    }
    info.has_mro_qualname("builtins.RuntimeError") && info.message == CPYTHON_THREAD_START_REFUSAL
}

pub fn classify_exc_info(info: &ExcInfo) -> String {
    if info.has_mro_qualname("lib.agent_core.context_errors.MessageInputScopeError") {
        return "internal".to_string();
    }
    if info.has_mro_qualname("lib.agent_core.context_errors.TurnRequirementsDeadlineError") {
        return "timeout".to_string();
    }

    // Local durability failures must win before upstream timeout heuristics.
    if info.has_mro_name("EventDeliveryCancelled") || info.has_mro_name("EventDeliveryRevoked") {
        return "aborted".to_string();
    }
    if info.has_mro_name("EventDeliveryError") {
        return "event_delivery_failed".to_string();
    }

    // Typed exceptions from `lib.llm.llm_errors`.
    if info.has_mro_qualname("lib.llm.llm_errors.AbortedError") {
        return "aborted".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.ProviderToolCallFloodError") {
        return "tool_loop".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.SubscriptionCredentialUnavailableError") {
        return "generic".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.SubscriptionLoginRequiredError") {
        return "oauth_reauth".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.RequestTransportError") {
        if let Some(ref ek) = info.error_kind {
            return ek.clone();
        }
        return "network".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.EndpointUnreachableError") {
        return "endpoint_unreachable".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.RateLimitError") {
        if info.is_gateway {
            return "upstream_error".to_string();
        }
        return if info.is_quota {
            "quota".to_string()
        } else {
            "ratelimit".to_string()
        };
    }
    if info.has_mro_qualname("lib.llm.llm_errors.RetryableAPIError") {
        return "upstream_error".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.RequestScopedError") {
        if info.status_code == Some(404) {
            return "not_found".to_string();
        }
        return "bad_request".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.BadRequestError") {
        if info.status_code == Some(404) {
            return "not_found".to_string();
        }
        return "bad_request".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.PermissionError_") {
        return "permission".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.ContentFilterError") {
        return "content_filter".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.InvalidImageError") {
        return "invalid_image".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.LocalRequestPreparationError") {
        if info.cause_has_mro_qualname("lib.llm.llm_errors.SubscriptionCredentialUnavailableError")
        {
            return "generic".to_string();
        }
        if info.cause_has_mro_qualname("lib.llm.llm_errors.SubscriptionLoginRequiredError") {
            return "oauth_reauth".to_string();
        }
        return "internal".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.ContextCompactionError") {
        return "context_compaction".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.PromptTooLongError") {
        return "prompt_too_long".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.StreamOnlyError") {
        return "stream_only".to_string();
    }
    if info.has_mro_qualname("lib.llm.llm_errors.ModelLimitError") {
        return "model_limit".to_string();
    }

    // Type identity outranks name/message heuristics below.
    if info.has_mro_qualname("builtins.TimeoutError") {
        return "timeout".to_string();
    }
    if is_host_thread_refusal_info(info) {
        return "internal".to_string();
    }
    if PROGRAMMING_BUILTIN_QUALNAMES
        .iter()
        .any(|q| info.has_mro_qualname(q))
    {
        return "internal".to_string();
    }

    let msg = info.message.to_lowercase();
    let tn = info.type_name.to_lowercase();

    if tn.contains("storageerror") {
        return match info.code.as_str() {
            "database_busy" | "database_unavailable" => "storage_unavailable".to_string(),
            "database_timeout" => "timeout".to_string(),
            _ => "internal".to_string(),
        };
    }

    if msg.contains("all ") && msg.contains("dispatch") && msg.contains("attempts failed") {
        return "dispatch_exhausted".to_string();
    }
    if msg.contains("not logged in")
        || msg.contains("sign-in required")
        || msg.contains("sign in required")
        || msg.contains("sign in again")
        || msg.contains("refresh is unavailable")
        || msg.contains("refresh_invalidated")
        || msg.contains("no valid oauth token")
        || (msg.contains("oauth") && msg.contains("expired"))
    {
        return "oauth_reauth".to_string();
    }
    if msg.contains("no slot") || msg.contains("no_slot") {
        return "no_slot".to_string();
    }
    if tn.contains("endpointunreachable")
        || msg.contains("endpoint unreachable")
        || msg.contains("are unreachable")
    {
        return "endpoint_unreachable".to_string();
    }
    if (msg.contains("insufficient") && (msg.contains("quota") || msg.contains("balance")))
        || msg.contains("insufficient_quota")
        || msg.contains("credit_balance_too_low")
        || msg.contains("exceeded your current quota")
    {
        return "quota".to_string();
    }
    if msg.contains("timed out") || tn.contains("timeout") || msg.contains("timeout") {
        return "timeout".to_string();
    }
    if msg.contains("429")
        || msg.contains("rate limit")
        || msg.contains("rate-limit")
        || msg.contains("too many requests")
    {
        return "ratelimit".to_string();
    }
    if msg.contains("401")
        || msg.contains("403")
        || msg.contains("unauthorized")
        || msg.contains("forbidden")
    {
        return "permission".to_string();
    }
    if tn.contains("connectionerror")
        || msg.contains("connection reset")
        || msg.contains("connection aborted")
    {
        return "network".to_string();
    }

    "generic".to_string()
}

pub fn op_is_host_thread_refusal(payload: &Value) -> CoreUtilsResult<Value> {
    let exc_val = payload.get("exc").unwrap_or(payload);
    let info = ExcInfo::from_value(exc_val);
    Ok(Value::Bool(is_host_thread_refusal_info(&info)))
}

pub fn op_classify_exception(payload: &Value) -> CoreUtilsResult<Value> {
    let exc_val = payload.get("exc").unwrap_or(payload);
    let info = ExcInfo::from_value(exc_val);
    Ok(Value::String(classify_exc_info(&info)))
}
