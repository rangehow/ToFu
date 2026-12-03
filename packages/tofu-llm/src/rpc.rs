//! Unified stateful JSON-lines RPC dispatcher for `tofu-llm-cli`
//! and in-process Rust callers.

use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::anthropic_inbound;
use crate::anthropic_outbound;
use crate::anthropic_sse::AnthropicSseTranslator;
use crate::cache::{self, MsgMeta, ToolMeta};
use crate::conversion;
use crate::diagnostic_timing::{self, DiagnosticTimingEngine};
use crate::diagnostics::{self, PayloadCaptureEngine, RawSseRing};
use crate::errors::{self, ClassifyHttpErrorInput};
use crate::images;
use crate::json_extract;
use crate::nonstream::{self, NonstreamParseInput};
use crate::reasoning;
use crate::reasoning_legacy::{self, LegacyModelFacts};
use crate::request_repair::{self, RouteFactKind, RouteFactStore, WithdrawnThinkingStore};
use crate::responses_inbound;
use crate::responses_outbound;
use crate::responses_reasoning::ReasoningSummaryReconciler;
use crate::responses_replay;
use crate::responses_sse::ResponsesSseTranslator;
use crate::responses_ws::{self, WsPrepareInput};
use crate::sse_core::{self, SseAccumulatorEngine};
use crate::sse_framer::{SseEvent, SseFramer, MAX_SSE_EVENT_BYTES};
use crate::stream_result;
use crate::tool_call_ids::{self, ToolCallIdContractSpec};
use crate::tool_wire;
use crate::transport_state::{
    self, StreamProgressEngine, TransportErrorInput, WatchdogConfig, WatchdogEngine,
};
use crate::wire_utils;

#[derive(Clone, Debug)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
}

impl RpcError {
    pub fn new(error_type: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: msg.into(),
            code: None,
        }
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".to_owned(),
            message: msg.into(),
            code: None,
        }
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError".to_owned(),
            message: msg.into(),
            code: None,
        }
    }

    pub fn coded(
        error_type: impl Into<String>,
        code: impl Into<String>,
        msg: impl Into<String>,
    ) -> Self {
        Self {
            error_type: error_type.into(),
            message: msg.into(),
            code: Some(code.into()),
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        if let Some(code) = &self.code {
            obj.insert("code".into(), Value::String(code.clone()));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

#[derive(Default)]
pub struct RpcState {
    next_handle: u64,
    sse_framers: HashMap<u64, SseFramer>,
    anthropic_sse: HashMap<u64, AnthropicSseTranslator>,
    responses_reasoning: HashMap<u64, ReasoningSummaryReconciler>,
    responses_sse: HashMap<u64, ResponsesSseTranslator>,
    sse_accumulators: HashMap<u64, SseAccumulatorEngine>,
    diagnostic_timings: HashMap<u64, DiagnosticTimingEngine>,
    stream_progress: HashMap<u64, StreamProgressEngine>,
    watchdogs: HashMap<u64, WatchdogEngine>,
    raw_sse_rings: HashMap<u64, RawSseRing>,
    payload_captures: HashMap<u64, PayloadCaptureEngine>,
    route_fact_stores: HashMap<u64, RouteFactStore>,
    withdrawn_thinking: WithdrawnThinkingStore,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn alloc_handle(&mut self) -> u64 {
        self.next_handle += 1;
        self.next_handle
    }
}

fn p_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn p_opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn p_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn p_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn p_opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

fn p_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn p_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn p_opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(Value::as_f64)
}

fn p_opt_u64(payload: &Value, key: &str) -> Option<u64> {
    payload.get(key).and_then(Value::as_u64)
}

fn p_u64_req(payload: &Value, key: &str) -> Result<u64, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error(format!("missing integer handle '{key}'")))
}

fn p_obj<'a>(payload: &'a Value, key: &str) -> Result<&'a Map<String, Value>, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error(format!("missing object '{key}'")))
}

fn p_obj_or_empty(payload: &Value, key: &str) -> Map<String, Value> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn p_arr<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn p_str_vec(payload: &Value, key: &str) -> Vec<String> {
    p_arr(payload, key)
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

fn p_str_set(payload: &Value, key: &str) -> HashSet<String> {
    p_arr(payload, key)
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

fn p_str_map(payload: &Value, key: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

fn decode_bytes_payload(payload: &Value, key: &str) -> Result<Vec<u8>, RpcError> {
    if let Some(b64) = payload.get(key).and_then(Value::as_str) {
        return BASE64_STANDARD
            .decode(b64)
            .map_err(|e| RpcError::value_error(format!("invalid base64 '{key}': {e}")));
    }
    if let Some(arr) = payload.get(key).and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let b = v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| RpcError::value_error(format!("invalid byte array '{key}'")))?;
            out.push(b);
        }
        return Ok(out);
    }
    Ok(Vec::new())
}

fn parse_tool_call_id_spec(val: &Value) -> Result<ToolCallIdContractSpec, RpcError> {
    let obj = val
        .as_object()
        .ok_or_else(|| RpcError::value_error("spec must be an object"))?;
    Ok(ToolCallIdContractSpec {
        name: obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        invalid_char_pattern: obj
            .get("invalid_char_pattern")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        max_length: obj
            .get("max_length")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        fixed_length: obj
            .get("fixed_length")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn sse_event_to_value(ev: SseEvent) -> Value {
    json!({
        "data": ev.data,
        "event": ev.event,
        "event_id": ev.event_id,
        "retry_ms": ev.retry_ms,
    })
}

fn attach_acc_progress(
    state: &mut RpcState,
    progress_handle: Option<u64>,
    mut eff: Value,
    count_event: bool,
    now: Option<f64>,
) -> Value {
    if let Some(ph) = progress_handle {
        if let Some(prog) = state.stream_progress.get_mut(&ph) {
            let (tool_open_statuses, actionable_fired) = sse_core::apply_step_effects_to_progress(
                &eff,
                prog,
                count_event,
                now.unwrap_or(0.0),
            );
            if let Some(obj) = eff.as_object_mut() {
                obj.insert("progress_updated".to_owned(), Value::Bool(true));
                obj.insert(
                    "tool_open_statuses".to_owned(),
                    Value::Array(tool_open_statuses),
                );
                obj.insert("actionable_fired".to_owned(), Value::Bool(actionable_fired));
            }
        }
    }
    eff
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-llm",
            "version": crate::VERSION,
            "pure_rust": true,
        })),

        // ------------------------------------------------------------------
        // errors.rs
        // ------------------------------------------------------------------
        "error_repairable_parameter_canonical" => Ok(match errors::repairable_parameter_canonical(
            p_str(payload, "wire_name"),
        ) {
            Some(c) => Value::String(c.to_owned()),
            None => Value::Null,
        }),
        "error_repair_mojibake" => Ok(Value::String(errors::repair_mojibake(p_str(
            payload, "text",
        )))),
        "error_decode_body" => {
            let raw = decode_bytes_payload(payload, "raw_b64")?;
            let enc = p_opt_str(payload, "encoding").unwrap_or("utf-8");
            Ok(Value::String(errors::decode_error_body_text(&raw, enc)))
        }
        "error_normalize_invalid_encrypted_param" => Ok(
            match errors::normalize_invalid_encrypted_param(p_opt_str(payload, "param")) {
                Some(s) => Value::String(s),
                None => Value::Null,
            },
        ),
        "error_invalid_encrypted_object" => {
            let err = payload.get("error").unwrap_or(&Value::Null);
            Ok(Value::Bool(errors::invalid_encrypted_content_error_object(
                err,
            )))
        }
        "error_parse_invalid_encrypted" => {
            match errors::parse_invalid_encrypted_content(p_str(payload, "text")) {
                None => Ok(json!({"matched": false, "param": null})),
                Some(param) => Ok(json!({"matched": true, "param": param})),
            }
        }
        "error_project_body" => Ok(Value::String(errors::project_error_body(p_str(
            payload, "text",
        )))),
        "error_summarize_body" => Ok(Value::String(errors::summarize_error_body(p_str(
            payload, "text",
        )))),
        "error_provider_projection" => {
            let (err_obj, summary) = errors::provider_error_projection(p_str(payload, "text"));
            Ok(json!({
                "error_object": err_obj.map(Value::Object).unwrap_or(Value::Null),
                "summary": summary,
            }))
        }
        "error_is_input_policy" => {
            let err = payload.get("error").unwrap_or(&Value::Null);
            Ok(Value::Bool(errors::is_provider_input_policy_error(err)))
        }
        "error_is_plain_input_policy" => Ok(Value::Bool(
            errors::is_plain_provider_input_policy_error(p_str(payload, "text")),
        )),
        "error_provider_http_status" => {
            let err = payload.get("error").unwrap_or(&Value::Null);
            Ok(match errors::provider_error_http_status(err) {
                Some(code) => Value::Number(code.into()),
                None => Value::Null,
            })
        }
        "error_unsupported_parameter" => Ok(
            match errors::unsupported_request_parameter(p_str(payload, "text")) {
                Some((param, code)) => json!({"param": param, "error_code": code}),
                None => Value::Null,
            },
        ),
        "error_safe_header_name" => Ok(Value::String(errors::safe_generated_header_name(p_str(
            payload, "name",
        )))),
        "error_missing_header" => Ok(
            match errors::missing_request_header(p_str(payload, "text")) {
                Some((header, code)) => json!({"header": header, "error_code": code}),
                None => Value::Null,
            },
        ),
        "error_is_thinking_binding_mismatch" => Ok(Value::Bool(
            errors::is_thinking_binding_mismatch(p_str(payload, "text")),
        )),
        "error_is_image" => Ok(Value::Bool(errors::is_image_error(p_str(
            payload, "err_msg",
        )))),
        "error_is_prompt_too_long" => Ok(Value::Bool(errors::is_prompt_too_long(p_str(
            payload, "err_msg",
        )))),
        "error_is_quota_exhausted" => Ok(Value::Bool(errors::is_quota_exhausted(p_str(
            payload, "err_msg",
        )))),
        "error_billing_action_required" => Ok(Value::Bool(errors::billing_action_required(p_str(
            payload, "err_msg",
        )))),
        "error_is_subscription_quota" => Ok(Value::Bool(errors::is_subscription_quota_error(
            p_str(payload, "err_msg"),
        ))),
        "error_natural_reset_seconds" => Ok(
            match errors::natural_reset_seconds(p_str(payload, "err_msg")) {
                Some(s) => json!(s),
                None => Value::Null,
            },
        ),
        "error_parse_subscription_retry_after" => {
            let now = p_f64(payload, "now", 0.0);
            Ok(
                match errors::parse_subscription_retry_after(p_str(payload, "err_msg"), now) {
                    Some(s) => json!(s),
                    None => Value::Null,
                },
            )
        }
        "error_is_shared_project_limit" => Ok(Value::Bool(errors::is_shared_project_limit(p_str(
            payload, "err_msg",
        )))),
        "error_is_wrapped_overload" => Ok(Value::Bool(errors::is_wrapped_overload(p_str(
            payload,
            "error_text",
        )))),
        "error_is_stream_only" => Ok(Value::Bool(errors::is_stream_only_error(p_str(
            payload,
            "error_text",
        )))),
        "error_is_route_missing" => Ok(Value::Bool(errors::is_route_missing_error(p_str(
            payload, "err_msg",
        )))),
        "error_route_unavailable_evidence" => Ok(
            match errors::route_unavailable_evidence(p_str(payload, "err_msg")) {
                Some((reason, detail)) => json!({"reason": reason, "detail": detail}),
                None => Value::Null,
            },
        ),
        "error_has_outbound_credential" => {
            let headers = p_obj_or_empty(payload, "headers");
            Ok(Value::Bool(errors::has_outbound_credential(&headers)))
        }
        "error_claims_credential_missing" => Ok(Value::Bool(errors::claims_credential_missing(
            p_str(payload, "error_text"),
        ))),
        "error_is_credential" => Ok(Value::Bool(errors::is_credential_error(
            p_i64(payload, "status_code", 0),
            p_str(payload, "message"),
        ))),
        "error_is_upstream_vendor_transient" => Ok(Value::Bool(
            errors::is_upstream_vendor_transient(p_str(payload, "err_msg")),
        )),
        "error_is_multimodal_fetch_transient" => Ok(Value::Bool(
            errors::is_multimodal_fetch_transient(p_str(payload, "err_msg")),
        )),
        "error_sanitize_transport_base_url" => Ok(Value::String(
            errors::sanitize_transport_base_url(p_str(payload, "base_url")),
        )),
        "error_classify" => {
            let input = ClassifyHttpErrorInput {
                status_code: p_i64(payload, "status_code", 0),
                err_msg: p_str(payload, "err_msg").to_owned(),
                model: p_str(payload, "model").to_owned(),
                max_tokens: p_i64(payload, "max_tokens", 0),
                credential_present: p_bool(payload, "credential_present", false),
                detected_token_limit: p_opt_i64(payload, "detected_token_limit"),
                now: p_f64(payload, "now", 0.0),
            };
            let classified = errors::classify_http_error(&input);
            Ok(errors::classified_to_value(&classified))
        }

        // ------------------------------------------------------------------
        // json_extract.rs
        // ------------------------------------------------------------------
        "json_strip_code_fences" => Ok(Value::String(json_extract::strip_code_fences(p_str(
            payload, "text",
        )))),
        "json_first_balanced_block" => {
            match json_extract::first_balanced_block(p_str(payload, "text")) {
                Some(v) => Ok(json!({"found": true, "value": v})),
                None => Ok(json!({"found": false, "value": null})),
            }
        }
        "json_repair_truncated" => {
            match json_extract::repair_truncated_json(p_str(payload, "text")) {
                Some(v) => Ok(json!({"found": true, "value": v})),
                None => Ok(json!({"found": false, "value": null})),
            }
        }
        "json_extract" => {
            let repair = p_bool(payload, "repair", true);
            match json_extract::extract_json(p_str(payload, "text"), repair) {
                Some(v) => Ok(json!({"found": true, "value": v})),
                None => Ok(json!({"found": false, "value": null})),
            }
        }
        "json_extract_first_object" => {
            let res = json_extract::extract_first_json_object(p_str(payload, "content"))
                .map_err(RpcError::value_error)?;
            Ok(match res {
                Some(v) => json!({"found": true, "value": v}),
                None => json!({"found": false, "value": null}),
            })
        }

        // ------------------------------------------------------------------
        // tool_call_ids.rs
        // ------------------------------------------------------------------
        "tool_call_ids_accepts" => {
            let spec = parse_tool_call_id_spec(payload.get("spec").unwrap_or(&Value::Null))?;
            let ok = spec
                .accepts(p_str(payload, "value"))
                .map_err(RpcError::value_error)?;
            Ok(Value::Bool(ok))
        }
        "tool_call_ids_digest" => Ok(Value::String(tool_call_ids::id_digest(p_str(
            payload, "text",
        )))),
        "tool_call_ids_portable" => Ok(Value::String(tool_call_ids::portable_tool_call_id(
            p_str(payload, "stem"),
            p_str(payload, "suffix"),
        ))),
        "tool_call_ids_correlation_ids" => {
            let msg = p_obj_or_empty(payload, "message");
            let ids = tool_call_ids::correlation_ids_in_message(&msg);
            Ok(Value::Array(ids.into_iter().map(Value::String).collect()))
        }
        "tool_call_ids_rejects" => {
            let msg = p_obj_or_empty(payload, "message");
            let spec = parse_tool_call_id_spec(payload.get("spec").unwrap_or(&Value::Null))?;
            let rejects =
                tool_call_ids::rejects_an_id(&msg, &spec).map_err(RpcError::value_error)?;
            Ok(Value::Bool(rejects))
        }
        "tool_call_ids_wire_map" => {
            let spec = parse_tool_call_id_spec(payload.get("spec").unwrap_or(&Value::Null))?;
            let messages = p_arr(payload, "messages");
            let map = tool_call_ids::wire_tool_call_ids(messages, &spec)
                .map_err(RpcError::value_error)?;
            Ok(Value::Object(map))
        }
        "tool_call_ids_respell_message" => {
            let msg = p_obj_or_empty(payload, "message");
            let wire_ids = p_str_map(payload, "wire_ids");
            let (changed, respelled) = tool_call_ids::respell_chat_message(&msg, &wire_ids);
            Ok(json!({
                "changed": changed,
                "message": Value::Object(respelled),
            }))
        }

        // ------------------------------------------------------------------
        // wire_utils.rs
        // ------------------------------------------------------------------
        "wire_canonicalize_message" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            Ok(wire_utils::canonicalize_message_order(msg))
        }
        "wire_canonicalize_messages" => {
            let messages = p_arr(payload, "messages");
            Ok(Value::Array(wire_utils::canonicalize_messages(messages)))
        }
        "wire_strip_trailing_assistant_for_claude" => {
            let messages = p_arr(payload, "messages");
            Ok(wire_utils::strip_trailing_assistant_for_claude(messages))
        }
        "wire_inject_claude_reasoning_details" => {
            let messages = p_arr(payload, "messages");
            Ok(wire_utils::inject_claude_reasoning_details(messages))
        }
        "wire_inject_gemini_thought_signatures" => {
            let messages = p_arr(payload, "messages");
            Ok(wire_utils::inject_gemini_thought_signatures(messages))
        }
        "wire_clamp_completion_tokens" => Ok(wire_utils::clamp_completion_tokens(
            p_i64(payload, "window", 0),
            p_i64(payload, "input_tokens", 0),
            p_i64(payload, "max_tokens", 0),
        )),
        "wire_cache_affinity_key_from_scope" => Ok(Value::String(
            wire_utils::cache_affinity_key_from_scope(p_str(payload, "scope")),
        )),
        "wire_affinity_lineage_digest" => Ok(Value::String(wire_utils::affinity_lineage_digest(
            p_str(payload, "key"),
        ))),
        "wire_affinity_selects_cache_domain" => Ok(Value::Bool(
            wire_utils::affinity_selects_cache_domain(p_str(payload, "evidence")),
        )),
        "wire_cache_affinity_evidence" => {
            let headers = p_obj_or_empty(payload, "headers");
            Ok(Value::String(wire_utils::cache_affinity_evidence(
                p_str(payload, "key"),
                &headers,
                p_opt_str(payload, "prompt_cache_key"),
            )))
        }
        "wire_loggable_cache_exchange" => {
            let receipt = payload.get("receipt").unwrap_or(&Value::Null);
            Ok(wire_utils::loggable_cache_exchange(receipt))
        }
        "wire_route_feature" => {
            let profile = payload.get("profile");
            let dialects = payload
                .get("subscription_dialects")
                .and_then(Value::as_object);
            Ok(
                match wire_utils::route_feature_with_dialects(
                    profile,
                    p_str(payload, "feature"),
                    p_str(payload, "protocol"),
                    p_str(payload, "oauth"),
                    dialects,
                ) {
                    Some(b) => Value::Bool(b),
                    None => Value::Null,
                },
            )
        }
        "wire_native_route_tool_profile" => Ok(wire_utils::native_route_tool_profile(
            payload.get("profile"),
        )),
        "wire_cache_affinity_headers" => Ok(Value::Object(wire_utils::cache_affinity_headers(
            payload.get("profile"),
            p_str(payload, "protocol"),
            p_str(payload, "oauth"),
            p_str(payload, "key"),
        ))),
        "wire_apply_gateway_anthropic_shape" => {
            let body = payload.get("body").unwrap_or(&Value::Null);
            Ok(wire_utils::apply_gateway_anthropic_shape(
                body,
                p_str(payload, "identity"),
                p_str(payload, "accepted_prefix"),
            ))
        }
        "wire_compare_request_prefix" => {
            let prev = payload.get("previous").filter(|v| !v.is_null());
            let cur = payload.get("current").unwrap_or(&Value::Null);
            let history_field = p_opt_str(payload, "history_field").unwrap_or("messages");
            let var_fields = p_str_set(payload, "variable_fields");
            Ok(wire_utils::compare_request_prefix(
                prev,
                cur,
                history_field,
                &var_fields,
            ))
        }
        "wire_classify_longcat_tool_text" => Ok(Value::String(
            wire_utils::classify_longcat_tool_text(
                p_opt_str(payload, "content"),
                p_str(payload, "profile"),
                p_str(payload, "model"),
                p_bool(payload, "has_native_tool_calls", false),
            )
            .to_owned(),
        )),
        "wire_request_parameter_receipt" => {
            let req = p_obj_or_empty(payload, "request");
            Ok(wire_utils::request_parameter_receipt(&req))
        }

        // ------------------------------------------------------------------
        // request_repair.rs
        // ------------------------------------------------------------------
        "repair_parameter_body_keys" => {
            let keys = request_repair::parameter_body_keys(p_str(payload, "param"));
            Ok(Value::Array(
                keys.iter()
                    .map(|s| Value::String((*s).to_owned()))
                    .collect(),
            ))
        }
        "repair_is_repairable_parameter" => Ok(Value::Bool(
            request_repair::is_repairable_request_parameter(p_str(payload, "param")),
        )),
        "repair_valid_route_key" => Ok(Value::Bool(request_repair::valid_route_key(p_str(
            payload,
            "route_key",
        )))),
        "repair_route_key" => {
            let body = p_obj_or_empty(payload, "body");
            Ok(Value::String(request_repair::request_fact_route_key(
                &body,
                p_str(payload, "provider_id"),
            )))
        }
        "repair_conversation_key" => {
            let body = p_obj_or_empty(payload, "body");
            Ok(Value::String(request_repair::conversation_key(&body)))
        }
        "repair_valid_error_code" => Ok(Value::String(request_repair::valid_error_code(
            payload.get("code"),
        ))),
        "repair_keep_newest_routes" => {
            let facts = p_obj_or_empty(payload, "facts");
            let max_routes = p_usize(payload, "max_routes", request_repair::MAX_OMISSION_ROUTES);
            Ok(Value::Object(request_repair::keep_newest_routes(
                facts, max_routes,
            )))
        }
        "repair_sanitize_route_omissions" => {
            let now = p_f64(payload, "now", 0.0);
            let max_routes = p_usize(payload, "max_routes", request_repair::MAX_OMISSION_ROUTES);
            let (facts, dirty) =
                request_repair::sanitize_route_omissions(payload.get("raw"), now, max_routes);
            Ok(json!({ "facts": Value::Object(facts), "dirty": dirty }))
        }
        "repair_sanitize_route_headers" => {
            let now = p_f64(payload, "now", 0.0);
            let max_routes = p_usize(payload, "max_routes", request_repair::MAX_HEADER_ROUTES);
            let (facts, dirty) =
                request_repair::sanitize_route_headers(payload.get("raw"), now, max_routes);
            Ok(json!({ "facts": Value::Object(facts), "dirty": dirty }))
        }
        "repair_merge_newest_facts" => {
            let live = p_obj_or_empty(payload, "live");
            let stored = p_obj_or_empty(payload, "stored");
            let max_routes = p_usize(payload, "max_routes", request_repair::MAX_OMISSION_ROUTES);
            Ok(Value::Object(request_repair::merge_newest_facts(
                &live, &stored, max_routes,
            )))
        }
        "repair_next_fact" => {
            let prev = payload.get("previous").filter(|v| !v.is_null());
            let ttl_s = p_f64(payload, "ttl_s", request_repair::OMISSION_TTL_S);
            Ok(request_repair::next_fact(
                prev,
                p_str(payload, "field_name"),
                p_str(payload, "field_val"),
                p_str(payload, "error_code"),
                p_f64(payload, "now", 0.0),
                ttl_s,
            ))
        }
        "repair_withdraw_message_thinking" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            let withdrawn = payload
                .get("withdrawn")
                .filter(|v| !v.is_null())
                .map(|_| p_str_set(payload, "withdrawn"));
            let preserve_plain = p_bool(payload, "preserve_plain_reasoning", true);
            let (updated, digests) =
                request_repair::withdraw_message_thinking(msg, withdrawn.as_ref(), preserve_plain);
            Ok(json!({
                "updated": updated,
                "digests": digests,
            }))
        }
        "repair_withdraw_thinking_messages" => {
            let messages = p_arr(payload, "messages");
            let withdrawn = payload
                .get("withdrawn")
                .filter(|v| !v.is_null())
                .map(|_| p_str_set(payload, "withdrawn"));
            let preserve_plain = p_bool(payload, "preserve_plain_reasoning", true);
            Ok(request_repair::withdraw_thinking_messages(
                messages,
                withdrawn.as_ref(),
                preserve_plain,
            ))
        }
        "repair_omit_request_parameter" => {
            let mut body = p_obj_or_empty(payload, "body");
            let changed =
                request_repair::omit_request_parameter(&mut body, p_str(payload, "param"));
            Ok(json!({
                "changed": changed,
                "body": Value::Object(body),
            }))
        }
        "repair_merge_required_headers" => {
            let headers = p_obj_or_empty(payload, "headers");
            let required = p_obj_or_empty(payload, "required");
            Ok(Value::Object(
                request_repair::merge_required_request_headers(&headers, &required),
            ))
        }
        "repair_withdrawn_clear" => {
            state.withdrawn_thinking.clear();
            Ok(json!({"cleared": true}))
        }
        "repair_withdrawn_remember" => {
            let conv = p_str(payload, "conversation");
            let digests = p_str_vec(payload, "digests");
            let now = p_f64(payload, "now", 0.0);
            state.withdrawn_thinking.remember(conv, &digests, now);
            Ok(json!({"ok": true}))
        }
        "repair_withdrawn_digests" => {
            let conv = p_str(payload, "conversation");
            let now = p_f64(payload, "now", 0.0);
            let digests = state.withdrawn_thinking.digests(conv, now);
            Ok(Value::Array(
                digests.into_iter().map(Value::String).collect(),
            ))
        }

        // ------------------------------------------------------------------
        // reasoning.rs
        // ------------------------------------------------------------------
        "reasoning_native_effort" => {
            let body = p_obj_or_empty(payload, "body");
            let effort = reasoning::native_reasoning_effort(&body)?;
            Ok(effort.map(Value::String).unwrap_or(Value::Null))
        }
        "reasoning_native_intent" => {
            let body = p_obj_or_empty(payload, "body");
            Ok(Value::Object(reasoning::native_intent(&body)?))
        }
        "reasoning_capture_intent" => {
            let extra = payload.get("extra").and_then(Value::as_object);
            let temp = payload.get("temperature").unwrap_or(&Value::Null);
            let intent = reasoning::capture_intent(
                payload.get("thinking_enabled"),
                payload.get("thinking_depth"),
                payload.get("effort"),
                payload.get("preset"),
                temp,
                extra,
            )?;
            Ok(Value::Object(intent))
        }
        "reasoning_validate_intent" => {
            let intent = payload.get("intent").unwrap_or(&Value::Null);
            reasoning::validate_intent(intent)?;
            Ok(json!({"valid": true}))
        }
        "reasoning_clear_fields" => {
            let mut body = p_obj_or_empty(payload, "body");
            reasoning::clear_reasoning_fields(&mut body);
            Ok(Value::Object(body))
        }
        "reasoning_resolve_control" => {
            let r = p_obj_or_empty(payload, "reasoning");
            let (mode, enabled, val, param) = reasoning::resolve_reasoning_control(
                &r,
                p_str(payload, "mode"),
                p_opt_str(payload, "value"),
                p_bool(payload, "plugin_registered", false),
            )?;
            Ok(json!({
                "mode": mode,
                "enabled": enabled,
                "value": val,
                "param": param,
            }))
        }
        "reasoning_clamp_depth" => {
            let selectable = p_str_vec(payload, "selectable");
            Ok(Value::String(reasoning::clamp_reasoning_depth(
                &selectable,
                p_str(payload, "depth"),
            )))
        }
        "reasoning_depth_restoration" => {
            let selectable = p_str_vec(payload, "selectable");
            Ok(reasoning::reasoning_depth_restoration(&selectable))
        }
        "reasoning_apply_sampling" => {
            let mut body = p_obj_or_empty(payload, "body");
            let sampling = p_obj_or_empty(payload, "sampling");
            reasoning::apply_sampling(&mut body, &sampling, p_str(payload, "mode"));
            Ok(Value::Object(body))
        }
        "reasoning_defer_compilation" => {
            let body = p_obj_or_empty(payload, "body");
            Ok(Value::Object(reasoning::defer_reasoning_compilation(
                &body,
            )?))
        }
        "reasoning_compile_configured" => {
            let body = p_obj_or_empty(payload, "body");
            let profile = p_obj_or_empty(payload, "inference_profile");
            Ok(Value::Object(reasoning::compile_configured_reasoning(
                &body, &profile,
            )?))
        }

        // ------------------------------------------------------------------
        // conversion.rs
        // ------------------------------------------------------------------
        "conversion_validate_native_blocks" => {
            let blocks = payload.get("blocks").unwrap_or(&Value::Null);
            conversion::validate_native_blocks(blocks)?;
            Ok(json!({"valid": true}))
        }
        "conversion_validate_message" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            conversion::validate_message(msg, p_str(payload, "protocol"))?;
            Ok(json!({"valid": true}))
        }
        "conversion_validate_request_envelope" => {
            let body = payload.get("body").unwrap_or(&Value::Null);
            conversion::validate_request_envelope(body, p_str(payload, "protocol"))?;
            Ok(json!({"valid": true}))
        }
        "conversion_stop_sequences" => {
            let body = p_obj_or_empty(payload, "body");
            let seqs = conversion::stop_sequences(&body)?;
            Ok(match seqs {
                Some(v) => Value::Array(v.into_iter().map(Value::String).collect()),
                None => Value::Null,
            })
        }
        "conversion_reasoning_omitted" => {
            let msg = p_obj_or_empty(payload, "message");
            Ok(Value::Bool(conversion::reasoning_omitted(
                &msg,
                p_str(payload, "protocol"),
                p_bool(payload, "replay_reasoning", true),
                p_bool(payload, "replay_unsigned_reasoning", false),
            )))
        }
        "conversion_message_losses" => {
            let msg = p_obj_or_empty(payload, "message");
            let replay_types = p_str_set(payload, "replay_types");
            let losses = conversion::message_losses(
                &msg,
                p_str(payload, "protocol"),
                p_bool(payload, "replay_reasoning", true),
                &replay_types,
            )?;
            Ok(Value::Array(
                losses.into_iter().map(Value::String).collect(),
            ))
        }
        "conversion_report" => {
            let messages = p_arr(payload, "messages");
            let replay_types = p_str_set(payload, "replay_types");
            let rep = conversion::conversion_report(
                messages,
                p_str(payload, "protocol"),
                p_bool(payload, "replay_reasoning", true),
                &replay_types,
                p_bool(payload, "replay_unsigned_reasoning", false),
            )?;
            Ok(Value::Object(rep))
        }

        // ------------------------------------------------------------------
        // responses_replay.rs
        // ------------------------------------------------------------------
        "replay_canonical_digest" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(responses_replay::canonical_digest(val)?))
        }
        "replay_custom_arguments" => Ok(Value::String(responses_replay::custom_arguments(p_str(
            payload, "raw",
        )))),
        "replay_is_state_origin_marker" => {
            let item = payload.get("item").unwrap_or(&Value::Null);
            Ok(Value::Bool(responses_replay::is_state_origin_marker(item)))
        }
        "replay_carries_encrypted_state" => Ok(Value::Bool(
            responses_replay::carries_encrypted_state(p_arr(payload, "items")),
        )),
        "replay_stamp_state_origin" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            let (changed, out) = responses_replay::stamp_state_origin(
                msg,
                p_str(payload, "deployment_id"),
                p_str(payload, "lineage"),
            );
            Ok(json!({"changed": changed, "message": out}))
        }
        "replay_responses_state_origins" => {
            let target = payload.get("body_or_messages").unwrap_or(&Value::Null);
            let origins = responses_replay::responses_state_origins(target);
            Ok(Value::Array(
                origins.into_iter().map(Value::String).collect(),
            ))
        }
        "replay_capture_phase_messages" => Ok(Value::Array(
            responses_replay::capture_phase_messages(p_arr(payload, "items")),
        )),
        "replay_phase_messages" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            Ok(Value::Array(responses_replay::replay_phase_messages(msg)))
        }
        "replay_is_commentary_only" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            Ok(Value::Bool(responses_replay::is_commentary_only(msg)))
        }
        "replay_capture_custom_calls" => {
            let output = p_arr(payload, "output");
            let msg = p_obj_or_empty(payload, "message");
            let rev = p_str_map(payload, "reverse");
            Ok(responses_replay::capture_custom_calls(output, &msg, &rev).unwrap_or(Value::Null))
        }
        "replay_custom_call_indices" => {
            let msg = p_obj_or_empty(payload, "message");
            let indices = responses_replay::custom_call_indices(&msg)?;
            Ok(Value::Array(
                indices
                    .into_iter()
                    .map(|i| Value::Number((i as u64).into()))
                    .collect(),
            ))
        }
        "replay_capture_order" => {
            let output = p_arr(payload, "output");
            let msg = p_obj_or_empty(payload, "message");
            let native_items = p_arr(payload, "native_items");
            let rev = p_str_map(payload, "reverse");
            let max_entries = p_usize(
                payload,
                "max_entries",
                responses_replay::MAX_REPLAY_ORDER_ENTRIES,
            );
            let max_text_bytes = p_usize(
                payload,
                "max_text_bytes",
                responses_replay::MAX_REPLAY_MESSAGE_TEXT_BYTES,
            );
            Ok(Value::Array(
                responses_replay::capture_replay_order_with_limits(
                    output,
                    &msg,
                    native_items,
                    &rev,
                    max_entries,
                    max_text_bytes,
                ),
            ))
        }
        "replay_ordered" => {
            let msg = p_obj_or_empty(payload, "message");
            let fc = p_arr(payload, "function_calls");
            let allowed = p_str_set(payload, "allowed_types");
            let omit_unenc = p_bool(payload, "omit_unencrypted_reasoning", false);
            let max_entries = p_usize(
                payload,
                "max_entries",
                responses_replay::MAX_REPLAY_ORDER_ENTRIES,
            );
            let out = responses_replay::ordered_replay_with_limits(
                &msg,
                fc,
                &allowed,
                omit_unenc,
                max_entries,
            )?;
            Ok(match out {
                Some(items) => json!({"matched": true, "items": items}),
                None => json!({"matched": false, "items": null}),
            })
        }
        "replay_retire_foreign_lineage_state" => {
            let messages = p_arr(payload, "messages");
            let (count, updated) =
                responses_replay::retire_foreign_lineage_state(messages, p_str(payload, "lineage"));
            Ok(json!({"count": count, "messages": updated}))
        }
        "replay_retire_rejected_reasoning_state" => {
            let messages = p_arr(payload, "messages");
            let (count, updated) = responses_replay::retire_rejected_reasoning_state(messages);
            Ok(json!({"count": count, "messages": updated}))
        }

        // ------------------------------------------------------------------
        // sse_framer.rs
        // ------------------------------------------------------------------
        "sse_framer_new" => {
            let max_bytes = p_usize(payload, "max_event_bytes", MAX_SSE_EVENT_BYTES);
            let framer = SseFramer::new(max_bytes).map_err(RpcError::value_error)?;
            let h = state.alloc_handle();
            state.sse_framers.insert(h, framer);
            Ok(json!({"handle": h}))
        }
        "sse_framer_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.sse_framers.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "sse_framer_push_chunk" => {
            let h = p_u64_req(payload, "handle")?;
            let bytes = decode_bytes_payload(payload, "chunk_b64")?;
            let framer = state
                .sse_framers
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_framer handle {h}")))?;
            framer.push_chunk(bytes).map_err(RpcError::value_error)?;
            Ok(json!({"ok": true}))
        }
        "sse_framer_next_event" => {
            let h = p_u64_req(payload, "handle")?;
            let framer = state
                .sse_framers
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_framer handle {h}")))?;
            Ok(match framer.next_event() {
                Some(ev) => sse_event_to_value(ev),
                None => Value::Null,
            })
        }
        "sse_framer_feed" => {
            let h = p_u64_req(payload, "handle")?;
            let bytes = decode_bytes_payload(payload, "chunk_b64")?;
            let framer = state
                .sse_framers
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_framer handle {h}")))?;
            let events = framer.feed(bytes).map_err(RpcError::value_error)?;
            Ok(Value::Array(
                events.into_iter().map(sse_event_to_value).collect(),
            ))
        }
        "sse_framer_close" => {
            let h = p_u64_req(payload, "handle")?;
            let framer = state
                .sse_framers
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_framer handle {h}")))?;
            framer.close();
            Ok(json!({"ok": true}))
        }
        "sse_framer_finalize" => {
            let h = p_u64_req(payload, "handle")?;
            let framer = state
                .sse_framers
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_framer handle {h}")))?;
            let events = framer.finalize();
            Ok(Value::Array(
                events.into_iter().map(sse_event_to_value).collect(),
            ))
        }
        "sse_framer_drain_issues" => {
            let h = p_u64_req(payload, "handle")?;
            let framer = state
                .sse_framers
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_framer handle {h}")))?;
            let issues = framer.drain_issues();
            Ok(json!({
                "count": issues.count,
                "diagnostics": issues.diagnostics,
            }))
        }

        // ------------------------------------------------------------------
        // anthropic_inbound.rs
        // ------------------------------------------------------------------
        "anthropic_messages_url" => Ok(Value::String(anthropic_inbound::anthropic_messages_url(
            p_str(payload, "base_url"),
        ))),
        "anthropic_headers" => {
            let extra = payload.get("extra_headers").and_then(Value::as_object);
            Ok(Value::Object(anthropic_inbound::anthropic_headers(
                p_str(payload, "api_key"),
                extra,
            )))
        }
        "anthropic_map_stop_reason" => Ok(
            match anthropic_inbound::map_stop_reason(payload.get("value")) {
                Some(s) => Value::String(s),
                None => Value::Null,
            },
        ),
        "anthropic_model_refusal_details" => Ok(anthropic_inbound::model_refusal_details(
            payload.get("stop_reason"),
            payload.get("stop_details"),
        )
        .unwrap_or(Value::Null)),
        "anthropic_is_replay_state_block" => {
            let block = payload.get("block").unwrap_or(&Value::Null);
            Ok(Value::Bool(anthropic_inbound::is_replay_state_block(block)))
        }
        "anthropic_replayable_content_blocks" => Ok(Value::Array(
            anthropic_inbound::replayable_content_blocks(p_arr(payload, "blocks")),
        )),
        "anthropic_blocks_to_openai_message" => {
            let msg = anthropic_inbound::blocks_to_openai_message(p_arr(payload, "content_blocks"))
                .map_err(RpcError::value_error)?;
            Ok(Value::Object(msg))
        }
        "anthropic_convert_usage" => Ok(Value::Object(anthropic_inbound::convert_anthropic_usage(
            payload.get("usage"),
        ))),
        "anthropic_response_to_openai" => {
            let data = payload.get("data").unwrap_or(&Value::Null);
            Ok(anthropic_inbound::anthropic_response_to_openai(data))
        }

        // ------------------------------------------------------------------
        // anthropic_sse.rs
        // ------------------------------------------------------------------
        "anthropic_sse_new" => {
            let model = p_str(payload, "model").to_owned();
            let tr = AnthropicSseTranslator::new(model);
            let h = state.alloc_handle();
            state.anthropic_sse.insert(h, tr);
            Ok(json!({"handle": h}))
        }
        "anthropic_sse_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.anthropic_sse.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "anthropic_sse_set_tool_name_reverse" => {
            let h = p_u64_req(payload, "handle")?;
            let map = p_str_map(payload, "tool_name_reverse");
            let tr = state.anthropic_sse.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid anthropic_sse handle {h}"))
            })?;
            tr.set_tool_name_reverse(map);
            Ok(json!({"ok": true}))
        }
        "anthropic_sse_translate" => {
            let h = p_u64_req(payload, "handle")?;
            let data_str = p_str(payload, "data_str");
            let tr = state.anthropic_sse.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid anthropic_sse handle {h}"))
            })?;
            Ok(Value::Array(tr.translate(data_str)))
        }
        "anthropic_sse_content_blocks" => {
            let h = p_u64_req(payload, "handle")?;
            let tr = state.anthropic_sse.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid anthropic_sse handle {h}"))
            })?;
            Ok(Value::Array(tr.anthropic_content_blocks()))
        }
        "anthropic_sse_state" => {
            let h = p_u64_req(payload, "handle")?;
            let tr = state.anthropic_sse.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid anthropic_sse handle {h}"))
            })?;
            Ok(json!({
                "model_refusal": tr.model_refusal,
                "anthropic_content_blocks": tr.anthropic_content_blocks(),
            }))
        }
        "anthropic_sse_tool_call_evidence" => {
            let h = p_u64_req(payload, "handle")?;
            let call_ids = p_str_set(payload, "call_ids");
            let tr = state.anthropic_sse.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid anthropic_sse handle {h}"))
            })?;
            Ok(tr.tool_call_evidence(&call_ids))
        }

        // ------------------------------------------------------------------
        // responses_reasoning.rs
        // ------------------------------------------------------------------
        "responses_reasoning_new" => {
            let max_idx = p_usize(
                payload,
                "max_output_index",
                responses_inbound::MAX_RESPONSE_OUTPUT_INDEX,
            );
            let max_id = p_usize(
                payload,
                "max_item_id_chars",
                responses_inbound::MAX_RESPONSE_ITEM_ID_CHARS,
            );
            let rec = ReasoningSummaryReconciler::new(max_idx, max_id);
            let h = state.alloc_handle();
            state.responses_reasoning.insert(h, rec);
            Ok(json!({"handle": h}))
        }
        "responses_reasoning_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.responses_reasoning.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "responses_reasoning_event" => {
            let h = p_u64_req(payload, "handle")?;
            let ev = p_obj(payload, "event")?;
            let rec = state.responses_reasoning.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_reasoning handle {h}"))
            })?;
            let deltas = rec.event(ev).map_err(RpcError::value_error)?;
            Ok(Value::Array(
                deltas.into_iter().map(Value::String).collect(),
            ))
        }
        "responses_reasoning_item" => {
            let h = p_u64_req(payload, "handle")?;
            let item = p_obj(payload, "item")?;
            let output_index = payload.get("output_index").filter(|v| !v.is_null());
            let added = p_bool(payload, "added", false);
            let rec = state.responses_reasoning.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_reasoning handle {h}"))
            })?;
            let deltas = rec
                .item(item, output_index, added)
                .map_err(RpcError::value_error)?;
            Ok(Value::Array(
                deltas.into_iter().map(Value::String).collect(),
            ))
        }
        "responses_reasoning_terminal" => {
            let h = p_u64_req(payload, "handle")?;
            let output = p_arr(payload, "output");
            let rec = state.responses_reasoning.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_reasoning handle {h}"))
            })?;
            let deltas = rec.terminal(output).map_err(RpcError::value_error)?;
            Ok(Value::Array(
                deltas.into_iter().map(Value::String).collect(),
            ))
        }

        // ------------------------------------------------------------------
        // responses_inbound.rs
        // ------------------------------------------------------------------
        "responses_url" => Ok(Value::String(responses_inbound::responses_url(p_str(
            payload, "base_url",
        )))),
        "responses_is_replay_item_type" => Ok(Value::Bool(
            responses_inbound::is_replay_response_item_type(p_str(payload, "item_type")),
        )),
        "responses_is_capture_item_type" => Ok(Value::Bool(
            responses_inbound::is_capture_item_type(p_str(payload, "item_type")),
        )),
        "responses_retained_item" => {
            let item = payload.get("item").unwrap_or(&Value::Null);
            Ok(Value::Bool(responses_inbound::retained_response_item(
                item,
                p_bool(payload, "reasoning_replay", true),
            )))
        }
        "responses_usage_to_openai" => Ok(Value::Object(
            responses_inbound::responses_usage_to_openai(payload.get("usage")),
        )),
        "responses_input_usage_evidence" => Ok(responses_inbound::responses_input_usage_evidence(
            payload.get("response"),
        )),
        "responses_program_needs_followup" => Ok(Value::Bool(
            responses_inbound::program_needs_followup(p_arr(payload, "output")),
        )),
        "responses_multi_agent_user_visible" => {
            let item = p_obj_or_empty(payload, "item");
            Ok(Value::Bool(
                responses_inbound::multi_agent_message_is_user_visible(&item),
            ))
        }
        "responses_response_to_openai" => {
            let data = payload.get("data").unwrap_or(&Value::Null);
            let rev = p_str_map(payload, "tool_name_reverse");
            let reasoning_replay = p_bool(payload, "reasoning_replay", true);
            let allowed_custom = p_str_set(payload, "allowed_custom_names");
            let max_entries = payload
                .get("max_entries")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(responses_replay::MAX_REPLAY_ORDER_ENTRIES);
            let max_text_bytes = payload
                .get("max_text_bytes")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(responses_replay::MAX_REPLAY_MESSAGE_TEXT_BYTES);
            Ok(responses_inbound::responses_response_to_openai_with_limits(
                data,
                &rev,
                reasoning_replay,
                &allowed_custom,
                max_entries,
                max_text_bytes,
            ))
        }

        // ------------------------------------------------------------------
        // responses_sse.rs
        // ------------------------------------------------------------------
        "responses_sse_new" => {
            let model = p_str(payload, "model").to_owned();
            let reasoning_replay = p_bool(payload, "reasoning_replay", true);
            let allowed_custom = p_str_set(payload, "allowed_custom_names");
            let tr = ResponsesSseTranslator::new(model, reasoning_replay, allowed_custom);
            let h = state.alloc_handle();
            state.responses_sse.insert(h, tr);
            Ok(json!({"handle": h}))
        }
        "responses_sse_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.responses_sse.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "responses_sse_set_tool_name_reverse" => {
            let h = p_u64_req(payload, "handle")?;
            let map = p_str_map(payload, "tool_name_reverse");
            let tr = state.responses_sse.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_sse handle {h}"))
            })?;
            tr.set_tool_name_reverse(map);
            Ok(json!({"ok": true}))
        }
        "responses_sse_translate" => {
            let h = p_u64_req(payload, "handle")?;
            let data_str = p_str(payload, "data_str");
            let tr = state.responses_sse.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_sse handle {h}"))
            })?;
            Ok(Value::Array(tr.translate(data_str)))
        }
        "responses_sse_state_snapshot" => {
            let h = p_u64_req(payload, "handle")?;
            let tr = state.responses_sse.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_sse handle {h}"))
            })?;
            Ok(tr.state_snapshot())
        }
        "responses_sse_set_response_id" => {
            let h = p_u64_req(payload, "handle")?;
            let response_id = p_str(payload, "response_id").to_owned();
            let tr = state.responses_sse.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_sse handle {h}"))
            })?;
            tr.set_response_id(response_id);
            Ok(json!({"ok": true}))
        }
        "responses_sse_finalized_response_items" => {
            let h = p_u64_req(payload, "handle")?;
            let msg = p_obj_or_empty(payload, "message");
            let max_entries = payload
                .get("max_entries")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(responses_replay::MAX_REPLAY_ORDER_ENTRIES);
            let max_text_bytes = payload
                .get("max_text_bytes")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(responses_replay::MAX_REPLAY_MESSAGE_TEXT_BYTES);
            let tr = state.responses_sse.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid responses_sse handle {h}"))
            })?;
            Ok(Value::Array(tr.finalized_response_items_with_limits(
                &msg,
                max_entries,
                max_text_bytes,
            )))
        }

        // ------------------------------------------------------------------
        // stream_result.rs
        // ------------------------------------------------------------------
        "stream_is_gateway_limit_response" => {
            Ok(Value::Bool(stream_result::is_gateway_limit_response(
                p_opt_str(payload, "content"),
                p_opt_str(payload, "finish_reason"),
                p_i64(payload, "tool_call_count", 0),
            )))
        }
        "stream_state_from_legacy_usage" => {
            Ok(Value::String(stream_result::state_from_legacy_usage(
                p_opt_str(payload, "finish_reason"),
                payload.get("usage"),
            )))
        }
        "stream_legacy_evidence" => Ok(stream_result::legacy_evidence(
            p_str(payload, "state"),
            payload.get("usage"),
            p_bool(payload, "saw_done", false),
            p_bool(payload, "saw_finish_reason", false),
            p_i64(payload, "malformed_frame_count", 0),
        )),
        "stream_project_legacy_usage" => {
            let evidence = p_obj_or_empty(payload, "evidence");
            let provider_finish_reason = p_opt_str(payload, "provider_finish_reason");
            let include_terminal = p_bool(payload, "include_terminal", false);
            Ok(Value::Object(
                stream_result::project_legacy_stream_usage_with_terminal(
                    payload.get("usage"),
                    p_str(payload, "state"),
                    &evidence,
                    provider_finish_reason,
                    include_terminal,
                ),
            ))
        }
        "stream_validate_evidence" => {
            let evidence = p_obj_or_empty(payload, "evidence");
            stream_result::validate_evidence(&evidence)
        }
        "stream_validate_result" => {
            let evidence = payload.get("evidence").and_then(Value::as_object);
            stream_result::validate_result(
                p_str(payload, "state"),
                payload.get("usage"),
                p_opt_str(payload, "provider_finish_reason"),
                p_bool(payload, "saw_done", false),
                p_bool(payload, "saw_finish_reason", false),
                p_i64(payload, "malformed_frame_count", 0),
                evidence,
            )
        }
        "stream_from_legacy" => Ok(stream_result::from_legacy(
            payload.get("message"),
            p_opt_str(payload, "finish_reason"),
            payload.get("usage"),
        )),

        // ------------------------------------------------------------------
        // sse_core.rs
        // ------------------------------------------------------------------
        "sse_foreign_chat_payload_protocol" => {
            let obj = payload.get("payload").unwrap_or(&Value::Null);
            Ok(Value::String(
                sse_core::foreign_chat_payload_protocol(obj).to_owned(),
            ))
        }
        "sse_classify_error" => {
            let eo = payload.get("eo").unwrap_or(&Value::Null);
            Ok(sse_core::classify_sse_error(
                eo,
                p_str(payload, "model"),
                p_i64(payload, "max_tokens", 0),
                p_bool(payload, "credential_present", false),
                p_bool(payload, "produced_output", false),
                p_opt_i64(payload, "detected_token_limit"),
                p_str(payload, "trace_id"),
                p_f64(payload, "now", 0.0),
            ))
        }
        "sse_native_orchestration_fallback" => Ok(sse_core::sse_native_orchestration_fallback(
            p_i64(payload, "status_code", 0),
            p_str(payload, "error_text"),
            p_str(payload, "programmatic_backend"),
            p_str(payload, "multi_agent_backend"),
            p_bool(payload, "has_programmatic_eligible_tools", false),
            p_bool(payload, "has_spawn_agents", false),
        )),
        "sse_subscription_404_retry" => Ok(sse_core::sse_subscription_404_retry(
            p_i64(payload, "status_code", 0),
            p_str(payload, "oauth"),
            p_i64(payload, "absorbed", 0),
        )),
        "sse_cache_probe_stable_ttls" => Ok(Value::Array(sse_core::sse_cache_probe_stable_ttls(
            payload.get("body").unwrap_or(&Value::Null),
        ))),
        "sse_cache_probe_snapshot" => {
            let hdrs = payload.get("hdrs").and_then(Value::as_object);
            Ok(sse_core::sse_cache_probe_snapshot(
                payload.get("body").unwrap_or(&Value::Null),
                p_i64(payload, "round", 0),
                p_f64(payload, "ts", 0.0),
                p_str(payload, "conv_id"),
                p_str(payload, "task_id"),
                p_str(payload, "url"),
                p_str(payload, "base_url"),
                p_str(payload, "api_key"),
                hdrs,
                p_str(payload, "trace_id"),
                p_i64(payload, "attempt", 0),
                p_str(payload, "api_protocol"),
                payload.get("sticky"),
            ))
        }
        "sse_prepare_transport_plan" => Ok(sse_core::sse_prepare_transport_plan(payload)),
        "sse_acc_new" => {
            let model = p_str(payload, "model").to_owned();
            let trace_id = p_str(payload, "trace_id").to_owned();
            let mm_mode = p_bool(payload, "mm_mode", false);
            let sent_tools = p_str_set(payload, "sent_tool_names");
            let progress_handle = p_opt_u64(payload, "progress_handle");
            let engine = SseAccumulatorEngine::new(model, trace_id, mm_mode, sent_tools)
                .with_progress_handle(progress_handle);
            let h = state.alloc_handle();
            state.sse_accumulators.insert(h, engine);
            Ok(json!({"handle": h}))
        }
        "sse_acc_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.sse_accumulators.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "sse_acc_snapshot" => {
            let h = p_u64_req(payload, "handle")?;
            let eng = state
                .sse_accumulators
                .get(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            Ok(eng.snapshot())
        }
        "sse_acc_set_flags" => {
            let h = p_u64_req(payload, "handle")?;
            let eng = state
                .sse_accumulators
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            if let Some(v) = payload.get("aborted_by_client").and_then(Value::as_bool) {
                eng.aborted_by_client = v;
            }
            if let Some(v) = payload
                .get("protocol_mismatch_stop")
                .and_then(Value::as_bool)
            {
                eng.protocol_mismatch_stop = v;
            }
            if let Some(v) = payload.get("malformed_frame_count").and_then(Value::as_u64) {
                eng.malformed_frame_count = v as usize;
            }
            if let Some(v) = payload.get("add_malformed_frames").and_then(Value::as_u64) {
                eng.malformed_frame_count += v as usize;
            }
            if let Some(v) = payload.get("content").and_then(Value::as_str) {
                eng.content = v.to_owned();
            }
            if let Some(v) = payload.get("thinking_text").and_then(Value::as_str) {
                eng.thinking_text = v.to_owned();
            }
            if let Some(v) = payload.get("thinking_signature").and_then(Value::as_str) {
                eng.thinking_signature = v.to_owned();
            }
            if let Some(v) = payload.get("finish_reason") {
                eng.finish_reason = v.as_str().map(ToOwned::to_owned);
            }
            if let Some(v) = payload.get("usage") {
                eng.usage = if v.is_null() { None } else { Some(v.clone()) };
            }
            if let Some(v) = payload.get("saw_done").and_then(Value::as_bool) {
                eng.saw_done = v;
            }
            if let Some(v) = payload.get("saw_finish_reason").and_then(Value::as_bool) {
                eng.saw_finish_reason = v;
            }
            if let Some(v) = payload.get("chunk_count").and_then(Value::as_u64) {
                eng.chunk_count = v as usize;
            }
            if p_bool(payload, "inc_chunk_count", false) {
                eng.chunk_count += 1;
            }
            if let Some(v) = payload.get("progress_handle") {
                eng.progress_handle = v.as_u64();
            }
            Ok(json!({"ok": true}))
        }
        "sse_acc_feed_openai" => {
            let h = p_u64_req(payload, "handle")?;
            let data_str = p_str(payload, "data_str");
            let count_event = p_bool(payload, "count_sse_event", true);
            let now = p_opt_f64(payload, "now");
            let (eff, ph) = {
                let eng = state.sse_accumulators.get_mut(&h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {h}"))
                })?;
                (eng.feed_openai_payload(data_str), eng.progress_handle)
            };
            Ok(attach_acc_progress(state, ph, eff, count_event, now))
        }
        "sse_acc_process_chunk" => {
            let h = p_u64_req(payload, "handle")?;
            let chunk = payload.get("chunk").unwrap_or(&Value::Null);
            let count_event = p_bool(payload, "count_sse_event", false);
            let now = p_opt_f64(payload, "now");
            let (eff, ph) = {
                let eng = state.sse_accumulators.get_mut(&h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {h}"))
                })?;
                (eng.process_openai_chunk(chunk), eng.progress_handle)
            };
            Ok(attach_acc_progress(state, ph, eff, count_event, now))
        }
        "sse_acc_process_translated" => {
            let h = p_u64_req(payload, "handle")?;
            let items = p_arr(payload, "items");
            let inc = p_bool(payload, "inc_chunk_count", false);
            let count_event = p_bool(payload, "count_sse_event", false);
            let now = p_opt_f64(payload, "now");
            let (eff, ph) = {
                let eng = state.sse_accumulators.get_mut(&h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {h}"))
                })?;
                if inc {
                    eng.chunk_count += 1;
                }
                (eng.process_translated_chunks(items), eng.progress_handle)
            };
            Ok(attach_acc_progress(state, ph, eff, count_event, now))
        }
        "sse_acc_feed_anthropic_handle" => {
            let acc_h = p_u64_req(payload, "acc_handle")?;
            let tr_h = p_u64_req(payload, "translator_handle")?;
            let data_str = p_str(payload, "data_str");
            let count_event = p_bool(payload, "count_sse_event", true);
            let now = p_opt_f64(payload, "now");
            let ph;
            let early: Option<Value> = {
                let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
                })?;
                ph = eng.progress_handle;
                if eng.protocol_mismatch_stop {
                    Some(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    )
                } else if data_str == "[DONE]" {
                    eng.saw_done = true;
                    Some(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": true, "sse_error": null, "parse_error_abort": null}),
                    )
                } else if data_str.trim().is_empty() {
                    Some(
                        json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    )
                } else {
                    eng.chunk_count += 1;
                    match serde_json::from_str::<Value>(data_str) {
                        Err(_) => {
                            eng.malformed_frame_count += 1;
                            Some(
                                json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json: translated provider event error=JSONDecodeError"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                            )
                        }
                        Ok(v) if !v.is_object() => {
                            eng.malformed_frame_count += 1;
                            Some(
                                json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json_shape: translated provider event was not an object"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                            )
                        }
                        Ok(_) => None,
                    }
                }
            };
            if let Some(eff) = early {
                return Ok(attach_acc_progress(state, ph, eff, count_event, now));
            }
            let items = {
                let tr = state.anthropic_sse.get_mut(&tr_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid anthropic_sse handle {tr_h}"))
                })?;
                tr.translate(data_str)
            };
            let eff = {
                let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
                })?;
                eng.process_translated_chunks(&items)
            };
            Ok(attach_acc_progress(state, ph, eff, count_event, now))
        }
        "sse_acc_feed_responses_handle" => {
            let acc_h = p_u64_req(payload, "acc_handle")?;
            let tr_h = p_u64_req(payload, "translator_handle")?;
            let data_str = p_str(payload, "data_str");
            let count_event = p_bool(payload, "count_sse_event", true);
            let now = p_opt_f64(payload, "now");
            let ph;
            let early: Option<Value> = {
                let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
                })?;
                ph = eng.progress_handle;
                if eng.protocol_mismatch_stop {
                    Some(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    )
                } else if data_str == "[DONE]" {
                    eng.saw_done = true;
                    Some(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": true, "sse_error": null, "parse_error_abort": null}),
                    )
                } else if data_str.trim().is_empty() {
                    Some(
                        json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    )
                } else {
                    eng.chunk_count += 1;
                    match serde_json::from_str::<Value>(data_str) {
                        Err(_) => {
                            eng.malformed_frame_count += 1;
                            Some(
                                json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json: translated provider event error=JSONDecodeError"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                            )
                        }
                        Ok(v) if !v.is_object() => {
                            eng.malformed_frame_count += 1;
                            Some(
                                json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json_shape: translated provider event was not an object"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                            )
                        }
                        Ok(_) => None,
                    }
                }
            };
            if let Some(eff) = early {
                return Ok(attach_acc_progress(state, ph, eff, count_event, now));
            }
            let items = {
                let tr = state.responses_sse.get_mut(&tr_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid responses_sse handle {tr_h}"))
                })?;
                tr.translate(data_str)
            };
            let eff = {
                let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
                })?;
                eng.process_translated_chunks(&items)
            };
            Ok(attach_acc_progress(state, ph, eff, count_event, now))
        }
        "sse_acc_last_tool_call" => {
            let h = p_u64_req(payload, "handle")?;
            let eng = state
                .sse_accumulators
                .get(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            Ok(eng.last_tool_call().unwrap_or(Value::Null))
        }
        "sse_acc_finalize_core" => {
            let h = p_u64_req(payload, "handle")?;
            let timeout_s = p_f64(payload, "semantic_progress_timeout_s", 0.0);
            let resp_trace = p_str(payload, "resp_trace");
            let stream_elapsed_s = p_f64(payload, "stream_elapsed_s", 0.0);
            let mut diagnostics = p_str_vec(payload, "diagnostics");
            let mut sem_diag = payload
                .get("semantic_progress_diagnostics")
                .and_then(Value::as_object)
                .cloned();
            let cache_write = p_i64(payload, "cache_write", 0);
            let cache_read = p_i64(payload, "cache_read", 0);
            let prompt_tokens = p_i64(payload, "prompt_tokens", 0);
            let now = p_opt_f64(payload, "now");

            let linked_ph = state
                .sse_accumulators
                .get(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?
                .progress_handle;
            let mut linked_evidence: Option<Value> = None;
            if let (Some(ph), Some(t)) = (linked_ph, now) {
                if let Some(prog) = state.stream_progress.get(&ph) {
                    let ev = prog.evidence(t);
                    if diagnostics.is_empty() {
                        if let Some(arr) = ev.get("diagnostics").and_then(Value::as_array) {
                            diagnostics = arr
                                .iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect();
                        }
                    }
                    if sem_diag.is_none()
                        && ev
                            .get("semantic_progress_timeout")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        let mut m = Map::new();
                        m.insert(
                            "idle_s".to_owned(),
                            json!(
                                ev.get("last_semantic_progress_age_ms")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0) as f64
                                    / 1000.0
                            ),
                        );
                        m.insert(
                            "timeout_s".to_owned(),
                            json!(
                                ev.get("semantic_idle_timeout_ms")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0) as f64
                                    / 1000.0
                            ),
                        );
                        m.insert(
                            "reasoning_chars".to_owned(),
                            ev.get("reasoning_chars").cloned().unwrap_or(json!(0)),
                        );
                        m.insert(
                            "reasoning_chunks".to_owned(),
                            ev.get("reasoning_chunks").cloned().unwrap_or(json!(0)),
                        );
                        sem_diag = Some(m);
                    }
                    linked_evidence = Some(ev);
                }
            }

            let eng = state
                .sse_accumulators
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            let mut out = eng.finalize_core_extended(
                timeout_s,
                resp_trace,
                stream_elapsed_s,
                &diagnostics,
                sem_diag.as_ref(),
                cache_write,
                cache_read,
                prompt_tokens,
            );
            if let (Some(ev), Some(obj)) = (linked_evidence, out.as_object_mut()) {
                obj.insert("progress_evidence".to_owned(), ev);
            }
            Ok(out)
        }

        // ------------------------------------------------------------------
        // Prompt-caching breakpoint planner (`lib/llm/cache.py`)
        // ------------------------------------------------------------------
        "cache_mid_placement_mode" => Ok(Value::String(
            cache::mid_placement_mode(p_str(payload, "raw_env")).to_owned(),
        )),
        "cache_is_prefill_converted" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            let sentinel = p_str(payload, "sentinel");
            Ok(Value::Bool(cache::is_prefill_converted(msg, sentinel)))
        }
        "cache_gateway_honors_markers" => {
            let model = p_str(payload, "model");
            let model_is_claude = p_bool(payload, "model_is_claude", false);
            let profile = payload.get("inference_profile").filter(|v| !v.is_null());
            let protocol = p_str(payload, "protocol");
            let nonclaude_env = p_str(payload, "nonclaude_env");
            Ok(Value::Bool(cache::gateway_honors_cache_markers(
                model,
                model_is_claude,
                profile,
                protocol,
                nonclaude_env,
            )))
        }
        "cache_plan_breakpoints" => {
            let msgs: Vec<MsgMeta> = p_arr(payload, "msgs")
                .iter()
                .map(MsgMeta::from_value)
                .collect();
            let tools: Vec<ToolMeta> = p_arr(payload, "tools")
                .iter()
                .map(ToolMeta::from_value)
                .collect();
            let api_protocol = p_str(payload, "api_protocol");
            let mid_mode_raw = p_str(payload, "mid_mode_raw");
            Ok(cache::plan_cache_breakpoints(
                msgs,
                &tools,
                api_protocol,
                mid_mode_raw,
            ))
        }

        // ------------------------------------------------------------------
        // Diagnostic timing (`lib/llm/diagnostic_timing.py`)
        // ------------------------------------------------------------------
        "diag_timing_fields" => {
            let map = payload
                .get("values")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(diagnostic_timing::sanitize_fields(&map)))
        }
        "diag_timing_new" => {
            let timing_id = p_str(payload, "timing_id").to_owned();
            let kind = p_str(payload, "kind");
            let identity = payload
                .get("identity")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let started = p_f64(payload, "started", 0.0);
            let eng = DiagnosticTimingEngine::new(timing_id, kind, &identity, started);
            let clean_id = Value::Object(eng.identity.clone());
            let h = state.alloc_handle();
            state.diagnostic_timings.insert(h, eng);
            Ok(json!({"handle": h, "identity": clean_id}))
        }
        "diag_timing_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.diagnostic_timings.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "diag_timing_start" => {
            let h = p_u64_req(payload, "handle")?;
            let raw_name = payload.get("name").and_then(Value::as_str);
            let parent = payload.get("parent").and_then(Value::as_u64);
            let started = p_f64(payload, "started", 0.0);
            let fields = payload
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(eng.start(raw_name, parent, started, &fields))
        }
        "diag_timing_annotate" => {
            let h = p_u64_req(payload, "handle")?;
            let ordinal = p_u64_req(payload, "ordinal")?;
            let fields = payload
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(Value::Object(eng.annotate(ordinal, &fields)))
        }
        "diag_timing_observe" => {
            let h = p_u64_req(payload, "handle")?;
            let ordinal = p_u64_req(payload, "ordinal")?;
            let phase_name = p_str(payload, "phase_name");
            let fields = payload
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(eng.observe(ordinal, phase_name, &fields))
        }
        "diag_timing_finish" => {
            let h = p_u64_req(payload, "handle")?;
            let ordinal = p_u64_req(payload, "ordinal")?;
            let outcome = p_str(payload, "outcome");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(eng.finish_phase(ordinal, outcome, now))
        }
        "diag_timing_count" => {
            let h = p_u64_req(payload, "handle")?;
            let name = p_str(payload, "name");
            let delta = p_i64(payload, "delta", 1);
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            eng.count(name, delta);
            Ok(json!({"ok": true}))
        }
        "diag_timing_open_children" => {
            let h = p_u64_req(payload, "handle")?;
            let parent_id = payload.get("parent_id").and_then(Value::as_u64);
            let eng = state.diagnostic_timings.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(json!(eng.open_children(parent_id)))
        }
        "diag_timing_snapshot" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.diagnostic_timings.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(eng.snapshot(now))
        }
        "diag_timing_complete" => {
            let h = p_u64_req(payload, "handle")?;
            let outcome = p_str(payload, "outcome");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(eng.complete(outcome, now))
        }

        // ------------------------------------------------------------------
        // Tool wire helpers (`lib/llm/tool_wire.py`)
        // ------------------------------------------------------------------
        "tool_wire_provider_name" => {
            let tool = payload.get("tool").unwrap_or(&Value::Null);
            Ok(Value::String(tool_wire::provider_tool_name(tool)))
        }
        "tool_wire_name_bytes" => {
            let names: Vec<String> = p_arr(payload, "names")
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            Ok(Value::from(tool_wire::tool_name_bytes(&names)))
        }
        "tool_wire_hides_a_name" => {
            let names: Vec<String> = p_arr(payload, "names")
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            let budget_bytes = p_i64(payload, "budget_bytes", 0).max(0) as usize;
            let floor = p_str_set(payload, "floor");
            Ok(Value::Bool(tool_wire::hides_a_name(
                &names,
                budget_bytes,
                &floor,
            )))
        }
        "tool_wire_fit_budget_indices" => {
            let names: Vec<String> = p_arr(payload, "names")
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            let budget_bytes = p_i64(payload, "budget_bytes", 0).max(0) as usize;
            let required = p_str_set(payload, "required_names");
            match tool_wire::fit_tool_name_budget_indices(&names, budget_bytes, &required) {
                None => Ok(json!({"changed": false, "indices": Value::Null})),
                Some(indices) => Ok(json!({"changed": true, "indices": indices})),
            }
        }
        "tool_wire_mark_execute_freeform_plan" => {
            let entries = p_arr(payload, "entries");
            let enabled = p_bool(payload, "enabled", false);
            Ok(Value::Array(tool_wire::mark_execute_freeform_plan(
                entries, enabled,
            )))
        }
        "tool_wire_compute_allowed_tools_choice" => {
            let wire_names: Vec<String> = p_arr(payload, "wire_names")
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            let soft_revoked = p_str_set(payload, "soft_revoked");
            let existing_choice = payload.get("existing_choice");
            let route_supports = p_bool(payload, "route_supports_allowed_tools", false);
            Ok(tool_wire::compute_allowed_tools_choice(
                &wire_names,
                &soft_revoked,
                existing_choice,
                route_supports,
            )
            .unwrap_or(Value::Null))
        }

        // ------------------------------------------------------------------
        // Legacy reasoning ladder (`lib/llm/_reasoning_legacy.py`)
        // ------------------------------------------------------------------
        "reasoning_apply_legacy" => {
            let model = p_str(payload, "model");
            let thinking_format = p_str(payload, "thinking_format");
            let thinking_enabled = p_bool(payload, "thinking_enabled", false);
            let temperature = payload.get("temperature");
            let effort = payload.get("effort").and_then(Value::as_str);
            let existing_kw = payload.get("existing_chat_template_kwargs");
            let facts = LegacyModelFacts::from_value(payload.get("facts").unwrap_or(&Value::Null));
            Ok(reasoning_legacy::compute_legacy_reasoning(
                model,
                thinking_format,
                thinking_enabled,
                temperature,
                effort,
                existing_kw,
                &facts,
            ))
        }

        // ------------------------------------------------------------------
        // Anthropic outbound converters (`lib/llm/anthropic_outbound/_to_anthropic.py`)
        // ------------------------------------------------------------------
        "anthropic_out_media_type_and_data" => {
            let url = p_str(payload, "url");
            match anthropic_outbound::media_type_and_data(url) {
                None => Ok(Value::Null),
                Some((mt, data, reconciled)) => Ok(json!({
                    "media_type": mt,
                    "data": data,
                    "reconciled_from": reconciled,
                })),
            }
        }
        "anthropic_out_image_block" => {
            let img = payload.get("image_url").unwrap_or(&Value::Null);
            let (block, warn) = anthropic_outbound::image_block(img);
            let warnings: Vec<Value> = warn.into_iter().map(|(a, b)| json!([a, b])).collect();
            Ok(json!({"block": block, "warnings": warnings}))
        }
        "anthropic_out_block_cache_control" => {
            let content = payload.get("content").unwrap_or(&Value::Null);
            Ok(anthropic_outbound::block_cache_control(content).unwrap_or(Value::Null))
        }
        "anthropic_out_strip_cc" => {
            let blocks = p_arr(payload, "blocks");
            Ok(Value::Array(anthropic_outbound::strip_cc(blocks)))
        }
        "anthropic_out_key_sorted_copy" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            Ok(anthropic_outbound::key_sorted_copy(val))
        }
        "anthropic_out_convert_content_blocks" => {
            let content = payload.get("content").unwrap_or(&Value::Null);
            let (blocks, warns) = anthropic_outbound::convert_content_blocks(content);
            let warnings: Vec<Value> = warns.into_iter().map(|(a, b)| json!([a, b])).collect();
            Ok(json!({"blocks": blocks, "warnings": warnings}))
        }
        "anthropic_out_converted_tool" => {
            let tool = payload.get("tool").unwrap_or(&Value::Null);
            match anthropic_outbound::converted_tool(tool) {
                None => Ok(json!({"ok": false, "tool": Value::Null})),
                Some(t) => Ok(json!({"ok": true, "tool": t})),
            }
        }
        "anthropic_out_assistant_blocks" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            let replay_unsigned = p_bool(payload, "replay_unsigned_reasoning", false);
            let wire_ids = payload
                .get("wire_ids")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let parsed_inputs = payload.get("parsed_inputs").and_then(Value::as_array);
            let skip_appended = p_bool(payload, "skip_appended_arg_parse", false);
            anthropic_outbound::build_assistant_blocks(
                msg,
                replay_unsigned,
                &wire_ids,
                parsed_inputs.map(Vec::as_slice),
                skip_appended,
            )
        }
        "anthropic_out_tool_result_block" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            let wire_id = p_str(payload, "wire_id");
            let (block, warns) = anthropic_outbound::tool_result_block(msg, wire_id);
            let warnings: Vec<Value> = warns.into_iter().map(|(a, b)| json!([a, b])).collect();
            Ok(json!({"block": block, "warnings": warnings}))
        }
        "anthropic_out_build_envelope" => {
            let body = payload.get("body").unwrap_or(&Value::Null);
            let stops = payload.get("stops");
            anthropic_outbound::build_anthropic_envelope(body, stops)
        }

        // ------------------------------------------------------------------
        // Responses outbound converters (`lib/llm/responses_outbound/_to_responses.py`)
        // ------------------------------------------------------------------
        "responses_out_stable_prefix_breakpoint_pos" => {
            let items = p_arr(payload, "items");
            match responses_outbound::add_stable_prefix_breakpoint_pos(items) {
                None => Ok(Value::Null),
                Some((i, j)) => Ok(json!([i, j])),
            }
        }
        "responses_out_filter_items" => {
            let items = p_arr(payload, "items");
            let allow_compaction = p_bool(payload, "allow_compaction", false);
            Ok(Value::Array(responses_outbound::filter_response_items(
                items,
                allow_compaction,
            )))
        }
        "responses_out_text_format" => {
            let rf = payload.get("response_format").unwrap_or(&Value::Null);
            Ok(responses_outbound::responses_text_format(rf)?.unwrap_or(Value::Null))
        }
        "responses_out_input_image_part" => {
            let block = payload.get("block").unwrap_or(&Value::Null);
            let default_detail = p_str(payload, "default_image_detail");
            Ok(responses_outbound::input_image_part(block, default_detail))
        }
        "responses_out_custom_execute_tools" => {
            let source = p_arr(payload, "source");
            let converted = p_arr(payload, "converted");
            Ok(Value::Array(responses_outbound::custom_execute_tools(
                source, converted,
            )))
        }
        "responses_out_convert_tool_choice" => {
            let choice = payload.get("choice").unwrap_or(&Value::Null);
            let mut reverse = payload
                .get("reverse")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let custom_execute = p_bool(payload, "custom_execute", false);
            let result =
                responses_outbound::convert_tool_choice(choice, &mut reverse, custom_execute)?;
            Ok(json!({"choice": result, "reverse": Value::Object(reverse)}))
        }
        "responses_out_function_call_items" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            let mut reverse = payload
                .get("reverse")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let wire_ids = payload
                .get("wire_ids")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let custom_execute = p_bool(payload, "custom_execute", false);
            let items = responses_outbound::build_function_call_items(
                msg,
                &mut reverse,
                &wire_ids,
                custom_execute,
            )?;
            Ok(json!({"items": items, "reverse": Value::Object(reverse)}))
        }
        "responses_out_build_envelope" => responses_outbound::build_responses_envelope(payload),

        // ------------------------------------------------------------------
        // Extended error / cache / timing / tool_call_ids / reasoning ops
        // ------------------------------------------------------------------
        "error_format_transport_message" => Ok(errors::format_transport_message(
            p_str(payload, "failure_stage"),
            p_str(payload, "reason"),
            p_str(payload, "base_url"),
            p_opt_f64(payload, "timeout_seconds"),
            p_opt_i64(payload, "request_bytes"),
        )),
        "cache_apply_unsettled" => {
            let messages = p_arr(payload, "messages");
            let tools = payload.get("tools").and_then(Value::as_array);
            Ok(cache::apply_unsettled(
                messages,
                tools.map(Vec::as_slice),
                p_str(payload, "api_protocol"),
                p_str(payload, "mid_mode_raw"),
                p_str(payload, "prefill_sentinel"),
                p_bool(payload, "use_extended_ttl", false),
            ))
        }
        "diag_timing_finish_subtree" => {
            let h = p_u64_req(payload, "handle")?;
            let parent_id = p_opt_u64(payload, "parent_id");
            let error_type = p_opt_str(payload, "error_type");
            let error_code = payload.get("error_code");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.diagnostic_timings.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid diag_timing handle {h}"))
            })?;
            Ok(eng.finish_subtree(parent_id, error_type, error_code, now))
        }
        "tool_call_ids_resolve_contract" => {
            let spec = tool_call_ids::resolve_contract(
                p_str(payload, "protocol"),
                p_str(payload, "creator_family"),
            );
            serde_json::to_value(spec).map_err(|e| RpcError::runtime_error(e.to_string()))
        }
        "reasoning_prune_family_params" => {
            let mut body = p_obj_or_empty(payload, "body");
            let facts = LegacyModelFacts::from_value(payload.get("facts").unwrap_or(&Value::Null));
            let removed = reasoning_legacy::prune_family_params(&mut body, &facts);
            Ok(json!({
                "body": Value::Object(body),
                "removed": removed,
            }))
        }
        "reasoning_compile_legacy_or_plugin" => {
            let body = p_obj(payload, "body")?;
            let model = p_str(payload, "model");
            let profile = payload.get("inference_profile").and_then(Value::as_object);
            let thinking_format = p_str(payload, "thinking_format");
            let plugin_registered = p_bool(payload, "plugin_registered", false);
            let legacy_plugin_registered = p_bool(payload, "legacy_plugin_registered", false);
            let facts = payload
                .get("facts")
                .filter(|v| !v.is_null())
                .map(LegacyModelFacts::from_value);
            reasoning::compile_legacy_or_plugin(
                body,
                model,
                profile,
                thinking_format,
                plugin_registered,
                legacy_plugin_registered,
                facts.as_ref(),
            )
        }
        "reasoning_finalize_plugin" => {
            let body = p_obj(payload, "body")?;
            let ctx = p_obj(payload, "ctx")?;
            let profile = payload.get("inference_profile").and_then(Value::as_object);
            let is_legacy_plugin = p_bool(payload, "is_legacy_plugin", false);
            let facts = payload
                .get("facts")
                .filter(|v| !v.is_null())
                .map(LegacyModelFacts::from_value);
            let compiled =
                reasoning::finalize_plugin(body, ctx, profile, is_legacy_plugin, facts.as_ref())?;
            Ok(Value::Object(compiled))
        }

        // ------------------------------------------------------------------
        // Extended anthropic_outbound / responses_outbound / tool_wire / wire_utils
        // ------------------------------------------------------------------
        "anthropic_out_resumed_report" => {
            let source_messages = p_arr(payload, "source_messages");
            let start = p_usize(payload, "start", 0);
            let resumed_omitted = p_usize(payload, "resumed_omitted", 0);
            let resumed_losses: Vec<(String, usize)> = p_arr(payload, "resumed_losses")
                .iter()
                .filter_map(|v| {
                    let arr = v.as_array()?;
                    if arr.len() == 2 {
                        Some((arr[0].as_str()?.to_owned(), arr[1].as_u64()? as usize))
                    } else {
                        None
                    }
                })
                .collect();
            let replay_unsigned = p_bool(payload, "replay_unsigned_reasoning", false);
            anthropic_outbound::anthropic_out_resumed_report(
                source_messages,
                start,
                resumed_omitted,
                &resumed_losses,
                replay_unsigned,
            )
        }
        "anthropic_out_convert_unsettled_slice" => {
            let messages = p_arr(payload, "messages");
            let start_index = p_usize(payload, "start_index", 0);
            let initial_system_len = p_usize(payload, "initial_system_len", 0);
            let initial_message_len = p_usize(payload, "initial_message_len", 0);
            let initial_open_batch = payload
                .get("initial_open_batch")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let replay_unsigned = p_bool(payload, "replay_unsigned_reasoning", false);
            let wire_ids = p_obj_or_empty(payload, "wire_ids");
            anthropic_outbound::anthropic_out_convert_unsettled_slice(
                messages,
                start_index,
                initial_system_len,
                initial_message_len,
                initial_open_batch,
                replay_unsigned,
                &wire_ids,
            )
        }
        "responses_out_normalize_feature_profile" => Ok(Value::String(
            responses_outbound::normalize_responses_feature_profile(
                p_str(payload, "value"),
                p_str(payload, "protocol"),
                p_str(payload, "base_url"),
                p_str(payload, "oauth"),
            )
            .to_owned(),
        )),
        "responses_out_feature_gates" => {
            Ok(responses_outbound::responses_out_feature_gates(payload))
        }
        "responses_out_enable_programmatic_tools" => {
            let tools = p_arr(payload, "tools");
            let eligible = p_str_set(payload, "eligible");
            Ok(Value::Array(responses_outbound::enable_programmatic_tools(
                tools, &eligible,
            )))
        }
        "responses_out_convert_tools" => {
            let tools = p_arr(payload, "tools");
            let mut reverse = p_obj_or_empty(payload, "reverse");
            let converted = responses_outbound::convert_tools(tools, &mut reverse)?;
            Ok(json!({
                "tools": converted,
                "reverse": Value::Object(reverse),
            }))
        }
        "responses_out_messages_to_input" => {
            let messages = p_arr(payload, "messages");
            let mut reverse = p_obj_or_empty(payload, "reverse");
            let wire_ids = p_obj_or_empty(payload, "wire_ids");
            let replay_response_items = p_bool(payload, "replay_response_items", false);
            let allow_compaction = p_bool(payload, "allow_compaction", false);
            let programmatic_tool_names = p_str_set(payload, "programmatic_tool_names");
            let custom_execute = p_bool(payload, "custom_execute", false);
            let default_image_detail = p_str(payload, "default_image_detail");
            let mut res = responses_outbound::responses_out_messages_to_input(
                messages,
                &mut reverse,
                &wire_ids,
                replay_response_items,
                allow_compaction,
                &programmatic_tool_names,
                custom_execute,
                default_image_detail,
            )?;
            if let Some(obj) = res.as_object_mut() {
                obj.insert("reverse".to_owned(), Value::Object(reverse));
            }
            Ok(res)
        }
        "tool_wire_mark_execute_freeform" => {
            let tools = p_arr(payload, "tools");
            let enabled = p_bool(payload, "enabled", false);
            Ok(tool_wire::mark_execute_freeform(tools, enabled))
        }
        "tool_wire_prepare_catalog_plan" => Ok(tool_wire::prepare_catalog_plan(payload)),
        "tool_wire_ptc_multi_agent_plan" => Ok(tool_wire::ptc_multi_agent_plan(payload)),
        "tool_wire_budget_diff_and_fit" => Ok(tool_wire::budget_diff_and_fit(payload)),
        "wire_build_attempt_headers" => {
            let extra = payload.get("extra_headers").and_then(Value::as_object);
            let gw_anth = payload
                .get("gateway_anthropic_headers")
                .and_then(Value::as_object);
            let profile = payload.get("inference_profile").filter(|v| !v.is_null());
            let req_hdrs = payload.get("required_headers").and_then(Value::as_object);
            Ok(Value::Object(wire_utils::wire_build_attempt_headers(
                p_str(payload, "api_protocol"),
                p_str(payload, "api_key"),
                p_str(payload, "default_api_key"),
                extra,
                p_str(payload, "oauth"),
                gw_anth,
                profile,
                p_str(payload, "cache_affinity_key"),
                req_hdrs,
                p_str(payload, "trace_id"),
                p_str(payload, "content_encoding"),
                p_bool(payload, "multi_agent_enabled", false),
                p_bool(payload, "include_trace_id_for_codex", false),
            )))
        }
        "wire_tool_names" => Ok(json!(wire_utils::wire_tool_names(p_arr(payload, "tools")))),
        "wire_validate_sent_frame" => wire_utils::wire_validate_sent_frame(payload),
        "wire_cache_exchange_receipt" => Ok(wire_utils::wire_cache_exchange_receipt(payload)),
        "wire_request_checkpoint_key" => {
            let headers = p_obj_or_empty(payload, "headers");
            let transient = p_str_set(payload, "transient_headers");
            Ok(Value::String(wire_utils::wire_request_checkpoint_key(
                p_str(payload, "endpoint"),
                &headers,
                p_str(payload, "scope"),
                p_str(payload, "owner"),
                &transient,
            )))
        }
        "wire_openai_body_to_chat" => {
            let body = p_obj(payload, "body")?;
            let preserve_text_parts = p_bool(payload, "preserve_text_parts", false);
            let contract =
                if let Some(spec_val) = payload.get("id_contract").filter(|v| !v.is_null()) {
                    parse_tool_call_id_spec(spec_val)?
                } else {
                    tool_call_ids::resolve_contract(
                        p_opt_str(payload, "protocol").unwrap_or("openai"),
                        p_str(payload, "creator_family"),
                    )
                };
            wire_utils::wire_openai_body_to_chat(body, preserve_text_parts, &contract)
        }

        // ------------------------------------------------------------------
        // Stateful RouteFactStore + repair planners (`src/request_repair.rs`)
        // ------------------------------------------------------------------
        "repair_store_new" => {
            let kind = match p_str(payload, "kind") {
                "headers" => RouteFactKind::Headers,
                _ => RouteFactKind::Omissions,
            };
            let h = state.alloc_handle();
            state.route_fact_stores.insert(h, RouteFactStore::new(kind));
            Ok(json!({"handle": h}))
        }
        "repair_store_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.route_fact_stores.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "repair_store_is_loaded" => {
            let h = p_u64_req(payload, "handle")?;
            let store = state.route_fact_stores.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            Ok(Value::Bool(store.is_loaded()))
        }
        "repair_store_load" => {
            let h = p_u64_req(payload, "handle")?;
            let raw = payload.get("raw").filter(|v| !v.is_null());
            let now = p_f64(payload, "now", 0.0);
            let store = state.route_fact_stores.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            let (count, changed, cleaned) = store.load_raw(raw, now);
            Ok(json!({
                "count": count,
                "changed": changed,
                "cleaned": Value::Object(cleaned),
            }))
        }
        "repair_store_reset" => {
            let h = p_u64_req(payload, "handle")?;
            let store = state.route_fact_stores.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            store.reset();
            Ok(json!({"ok": true}))
        }
        "repair_store_keys_for" => {
            let h = p_u64_req(payload, "handle")?;
            let route_key = p_str(payload, "route_key");
            let now = p_f64(payload, "now", 0.0);
            let store = state.route_fact_stores.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            Ok(json!(store.keys_for(route_key, now)))
        }
        "repair_store_facts_for" => {
            let h = p_u64_req(payload, "handle")?;
            let route_key = p_str(payload, "route_key");
            let now = p_f64(payload, "now", 0.0);
            let store = state.route_fact_stores.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            Ok(Value::Object(store.facts_for(route_key, now)))
        }
        "repair_store_learn" => {
            let h = p_u64_req(payload, "handle")?;
            let route_key = p_str(payload, "route_key");
            let item = p_str(payload, "item");
            let error_code = payload.get("error_code");
            let now = p_f64(payload, "now", 0.0);
            let store = state.route_fact_stores.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            Ok(store.learn(route_key, item, error_code, now))
        }
        "repair_store_mutate_persisted" => {
            let h = p_u64_req(payload, "handle")?;
            let existing = payload.get("existing_section").filter(|v| !v.is_null());
            let route_key = p_str(payload, "route_key");
            let item = p_str(payload, "item");
            let error_code = p_str(payload, "error_code");
            let now = p_f64(payload, "now", 0.0);
            let store = state.route_fact_stores.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            Ok(Value::Object(store.mutate_persisted(
                existing, route_key, item, error_code, now,
            )))
        }
        "repair_store_merge_stored" => {
            let h = p_u64_req(payload, "handle")?;
            let stored_raw = payload.get("stored_raw").filter(|v| !v.is_null());
            let now = p_f64(payload, "now", 0.0);
            let store = state.route_fact_stores.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid repair_store handle {h}"))
            })?;
            store.merge_stored(stored_raw, now);
            Ok(json!({"ok": true}))
        }
        "repair_assign_required_headers" => {
            let existing = payload
                .get("existing_body_headers")
                .and_then(Value::as_object);
            let learned = p_str_vec(payload, "learned_headers");
            let state_hdrs = payload.get("state_headers").and_then(Value::as_object);
            let generated = p_obj_or_empty(payload, "generated_values");
            Ok(request_repair::repair_assign_required_headers(
                existing, &learned, state_hdrs, &generated,
            ))
        }
        "repair_apply_facts_plan" => {
            let body_subset = p_obj_or_empty(payload, "body_subset");
            let provider_id = p_str(payload, "provider_id");
            let learned_omissions = p_str_vec(payload, "learned_omissions");
            let state_omitted = p_str_vec(payload, "state_omitted");
            let learned_headers = p_str_vec(payload, "learned_headers");
            let state_headers = payload.get("state_headers").and_then(Value::as_object);
            let state_thinking_withdrawn = p_bool(payload, "state_thinking_withdrawn", false);
            let withdrawn_digests = p_str_vec(payload, "withdrawn_digests");
            let generated_values = p_obj_or_empty(payload, "generated_values");
            Ok(request_repair::repair_apply_facts_plan(
                &body_subset,
                provider_id,
                &learned_omissions,
                &state_omitted,
                &learned_headers,
                state_headers,
                state_thinking_withdrawn,
                &withdrawn_digests,
                &generated_values,
            ))
        }
        "repair_rejected_plan" => {
            let body_subset = p_obj_or_empty(payload, "body_subset");
            let state_omitted = p_str_set(payload, "state_omitted");
            let state_headers = p_obj_or_empty(payload, "state_headers");
            Ok(request_repair::repair_rejected_plan(
                p_str(payload, "error_kind"),
                p_str(payload, "param"),
                p_str(payload, "header"),
                p_str(payload, "error_code"),
                &body_subset,
                &state_omitted,
                &state_headers,
                p_bool(payload, "state_thinking_withdrawn", false),
                p_str(payload, "state_route_key"),
                p_str(payload, "state_conversation_key"),
                p_str(payload, "provider_id"),
                p_str(payload, "generated_uuid"),
            ))
        }

        // ------------------------------------------------------------------
        // Transport state: StreamProgressEngine, WatchdogEngine, stateless plans
        // ------------------------------------------------------------------
        "stream_progress_new" => {
            let timeout_s = p_f64(payload, "timeout_s", 0.0);
            let started_at = p_f64(payload, "started_at", 0.0);
            let h = state.alloc_handle();
            state
                .stream_progress
                .insert(h, StreamProgressEngine::new(timeout_s, started_at));
            Ok(json!({"handle": h}))
        }
        "stream_progress_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.stream_progress.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "stream_progress_mark_headers" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_response_headers(now);
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_activity" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_transport_activity(now);
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_actionable" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_actionable_output(now);
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_bytes" => {
            let h = p_u64_req(payload, "handle")?;
            let byte_count = p_usize(payload, "byte_count", 0);
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_transport_bytes(byte_count, now);
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_sse_event" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_sse_event(now);
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_reasoning" => {
            let h = p_u64_req(payload, "handle")?;
            let text = p_opt_str(payload, "text");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(Value::Bool(eng.mark_reasoning(text, now)))
        }
        "stream_progress_mark_content" => {
            let h = p_u64_req(payload, "handle")?;
            let text = p_opt_str(payload, "text");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(Value::Bool(eng.mark_content(text, now)))
        }
        "stream_progress_mark_tool_delta" => {
            let h = p_u64_req(payload, "handle")?;
            let recognized = p_bool(payload, "recognized", false);
            let argument_delta = p_opt_str(payload, "argument_delta");
            let name = p_opt_str(payload, "name");
            let call_id = p_opt_str(payload, "call_id");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            let (marked, wait_status) =
                eng.mark_tool_delta(recognized, argument_delta, name, call_id, now);
            Ok(json!({
                "marked": marked,
                "wait_status": wait_status,
            }))
        }
        "stream_progress_mark_finish" => {
            let h = p_u64_req(payload, "handle")?;
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_provider_finish();
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_done" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_done(now);
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_aborted" => {
            let h = p_u64_req(payload, "handle")?;
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_client_aborted();
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_semantic_timeout" => {
            let h = p_u64_req(payload, "handle")?;
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_semantic_timeout();
            Ok(json!({"ok": true}))
        }
        "stream_progress_mark_malformed" => {
            let h = p_u64_req(payload, "handle")?;
            let count = p_usize(payload, "count", 1);
            let diags = p_str_vec(payload, "diagnostics");
            let eng = state.stream_progress.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            eng.mark_malformed(count, &diags);
            Ok(json!({"ok": true}))
        }
        "stream_progress_timed_out" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(Value::Bool(eng.timed_out(now)))
        }
        "stream_progress_remaining" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(json!(eng.remaining_seconds(now)))
        }
        "stream_progress_transport_idle" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(json!(eng.transport_idle_seconds(now)))
        }
        "stream_progress_transport_timed_out" => {
            let h = p_u64_req(payload, "handle")?;
            let timeout_s = p_opt_f64(payload, "timeout_s");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(Value::Bool(eng.transport_timed_out(timeout_s, now)))
        }
        "stream_progress_transport_remaining" => {
            let h = p_u64_req(payload, "handle")?;
            let timeout_s = p_opt_f64(payload, "timeout_s");
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(json!(eng.transport_remaining_seconds(timeout_s, now)))
        }
        "stream_progress_wait_status" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(eng.wait_status(now))
        }
        "stream_progress_evidence" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(eng.evidence(now))
        }
        "stream_progress_snapshot" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let eng = state.stream_progress.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid stream_progress handle {h}"))
            })?;
            Ok(eng.snapshot(now))
        }
        "watchdog_new" => {
            let cfg = WatchdogConfig {
                progress_handle: p_opt_u64(payload, "progress_handle"),
                heartbeat_interval: p_f64(payload, "heartbeat_interval", 0.0),
                abort_poll_interval: p_f64(payload, "abort_poll_interval", 0.25),
                has_abort_check: p_bool(payload, "has_abort_check", false),
                has_on_beat: p_bool(payload, "has_on_beat", false),
                has_on_progress: p_bool(payload, "has_on_progress", false),
                idle_timeout: p_f64(payload, "idle_timeout", 0.0),
                silence_deadline: p_f64(payload, "silence_deadline", 0.0),
                started_at: p_f64(payload, "started_at", 0.0),
                async_mode: p_bool(payload, "async_mode", false),
            };
            let wd = WatchdogEngine::new(cfg);
            let should_start = wd.should_start();
            let h = state.alloc_handle();
            state.watchdogs.insert(h, wd);
            Ok(json!({
                "handle": h,
                "should_start": should_start,
            }))
        }
        "watchdog_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.watchdogs.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "watchdog_arm" => {
            let h = p_u64_req(payload, "handle")?;
            let kind = p_str(payload, "kind");
            let seconds = p_opt_f64(payload, "seconds");
            let now = p_f64(payload, "now", 0.0);
            let ph = state
                .watchdogs
                .get(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid watchdog handle {h}")))?
                .progress_handle;
            let mut wd = state
                .watchdogs
                .remove(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid watchdog handle {h}")))?;
            let res = {
                let prog = ph.and_then(|id| state.stream_progress.get_mut(&id));
                wd.arm(kind, seconds, now, prog)
            };
            state.watchdogs.insert(h, wd);
            Ok(res)
        }
        "watchdog_step" => {
            let h = p_u64_req(payload, "handle")?;
            let now = p_f64(payload, "now", 0.0);
            let abort_triggered = p_bool(payload, "abort_triggered", false);
            let fallback_idle_s = p_opt_f64(payload, "fallback_idle_s");
            let fallback_wait_status = payload.get("fallback_wait_status").filter(|v| !v.is_null());
            let ph = state
                .watchdogs
                .get(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid watchdog handle {h}")))?
                .progress_handle;
            let mut wd = state
                .watchdogs
                .remove(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid watchdog handle {h}")))?;
            let res = {
                let prog = ph.and_then(|id| state.stream_progress.get(&id));
                wd.step(
                    now,
                    abort_triggered,
                    prog,
                    fallback_idle_s,
                    fallback_wait_status,
                )
            };
            state.watchdogs.insert(h, wd);
            Ok(res)
        }
        "transport_classify_error" => {
            let input = TransportErrorInput {
                is_request_transport_error: p_bool(payload, "is_request_transport_error", false),
                is_network_request_cancelled: p_bool(
                    payload,
                    "is_network_request_cancelled",
                    false,
                ),
                is_routes_exhausted: p_bool(payload, "is_routes_exhausted", false),
                is_httpx_connect_error: p_bool(payload, "is_httpx_connect_error", false),
                is_httpx_pool_timeout: p_bool(payload, "is_httpx_pool_timeout", false),
                is_timeout_exception: p_bool(payload, "is_timeout_exception", false),
                is_requests_connection_error: p_bool(
                    payload,
                    "is_requests_connection_error",
                    false,
                ),
                has_httpx_write_timeout: p_bool(payload, "has_httpx_write_timeout", false),
                has_connect_timeout: p_bool(payload, "has_connect_timeout", false),
                has_timeout_write_msg: p_bool(payload, "has_timeout_write_msg", false),
                has_requests_ssl_or_cert: p_bool(payload, "has_requests_ssl_or_cert", false),
                has_ssl_error: p_bool(payload, "has_ssl_error", false),
                has_read_timeout: p_bool(payload, "has_read_timeout", false),
                cause_type: p_str(payload, "cause_type").to_owned(),
                base_url: p_str(payload, "base_url").to_owned(),
                write_timeout: p_opt_f64(payload, "write_timeout"),
                read_timeout: p_opt_f64(payload, "read_timeout"),
                request_bytes: p_opt_i64(payload, "request_bytes"),
            };
            Ok(transport_state::transport_classify_error(&input))
        }
        "transport_resolve_idle_timeout" => {
            if let Some(sym) = payload.get("symbol_value") {
                Ok(transport_state::transport_resolve_idle_timeout_symbol(sym))
            } else {
                let aliases: Vec<(String, Option<String>)> = p_arr(payload, "aliases")
                    .iter()
                    .filter_map(|v| {
                        let arr = v.as_array()?;
                        if arr.len() == 2 {
                            Some((
                                arr[0].as_str()?.to_owned(),
                                arr[1].as_str().map(ToOwned::to_owned),
                            ))
                        } else {
                            None
                        }
                    })
                    .collect();
                Ok(transport_state::transport_resolve_idle_timeout_env(
                    p_str(payload, "primary_name"),
                    p_opt_str(payload, "primary_value"),
                    &aliases,
                ))
            }
        }
        "transport_retry_plan" => Ok(transport_state::transport_retry_plan(
            p_i64(payload, "attempt", 0),
            p_opt_i64(payload, "max_retries"),
            p_bool(payload, "aborted", false),
            p_bool(payload, "is_subscription_connection_error", false),
            p_opt_str(payload, "cause_type"),
            p_opt_f64(payload, "jitter_unit"),
        )),
        "transport_stream_outcome_plan" => Ok(transport_state::transport_stream_outcome_plan(
            p_str(payload, "state"),
        )),
        "egress_recovery_step" => Ok(transport_state::egress_recovery_step(
            p_str(payload, "phase"),
            p_str(payload, "url"),
            p_f64(payload, "started_at", 0.0),
            p_f64(payload, "now", 0.0),
            p_f64(payload, "timeout_s", 0.0),
            p_bool(payload, "aborted", false),
            p_bool(payload, "waited", false),
            p_opt_f64(payload, "retry_after_s"),
        )),

        // ------------------------------------------------------------------
        // Responses WebSocket (`src/responses_ws.rs`)
        // ------------------------------------------------------------------
        "ws_url" => Ok(Value::String(responses_ws::ws_url(p_str(
            payload, "http_url",
        )))),
        "ws_handshake_headers" => {
            let headers = p_obj_or_empty(payload, "headers");
            let is_codex = p_bool(payload, "is_codex", p_bool(payload, "codex", false));
            Ok(Value::Object(responses_ws::ws_handshake_headers(
                &headers, is_codex,
            )))
        }
        "ws_prepare_request" => {
            let transport_body = p_obj_or_empty(payload, "transport_body");
            let last_output = p_arr(payload, "last_output");
            let input = WsPrepareInput {
                transport_body: &transport_body,
                previous_response_id: p_str(payload, "previous_response_id"),
                last_request: payload.get("last_request").filter(|v| !v.is_null()),
                last_output,
                force_full: p_bool(payload, "force_full", false),
                is_codex: p_bool(payload, "is_codex", false),
                turn_state_header: p_str(payload, "turn_state_header"),
                routing_state: p_str(payload, "routing_state"),
            };
            Ok(responses_ws::ws_prepare_request(&input))
        }
        "ws_classify_event" => Ok(responses_ws::ws_classify_event(
            p_opt_str(payload, "raw_text"),
            p_opt_str(payload, "raw_bytes_b64"),
            p_bool(payload, "codex", false),
            p_bool(payload, "continuation", false),
            p_bool(payload, "output_started", false),
        )),
        "ws_finalize_turn" => Ok(responses_ws::ws_finalize_turn(
            p_usize(payload, "sent_items", 0),
            p_bool(payload, "continuation", false),
            p_str(payload, "full_reason"),
            p_bool(payload, "reused_connection", false),
            p_bool(payload, "reused_idle_connection", false),
            p_str(payload, "result_state"),
            p_bool(payload, "is_verified_complete", false),
            p_str(payload, "finish_reason"),
            p_bool(payload, "program_pending", false),
            p_str(payload, "response_id"),
            p_str(payload, "conversation_key"),
        )),

        // ------------------------------------------------------------------
        // Non-streaming parser/normalizer (`src/nonstream.rs`)
        // ------------------------------------------------------------------
        "nonstream_parse_and_normalize" => {
            let allowed_custom = p_str_set(payload, "allowed_custom_names");
            let input = NonstreamParseInput {
                raw_body: p_opt_str(payload, "raw_body"),
                parsed_data: payload.get("parsed_data").filter(|v| !v.is_null()),
                status_code: p_i64(payload, "status_code", 200),
                protocol: p_opt_str(payload, "protocol").unwrap_or("openai"),
                cloak_reverse: payload.get("cloak_reverse").and_then(Value::as_object),
                tool_name_reverse: payload.get("tool_name_reverse").and_then(Value::as_object),
                reasoning_replay: p_bool(payload, "reasoning_replay", false),
                allowed_custom_names: &allowed_custom,
                model: p_str(payload, "model"),
                max_tokens: p_i64(payload, "max_tokens", 0),
                credential_present: p_bool(payload, "credential_present", false),
                detected_token_limit: p_opt_i64(payload, "detected_token_limit"),
                now: p_f64(payload, "now", 0.0),
            };
            Ok(nonstream::nonstream_parse_and_normalize(&input))
        }

        // ------------------------------------------------------------------
        // Images validation / projection (`src/images.rs`)
        // ------------------------------------------------------------------
        "images_project_for_text_model" => Ok(images::images_project_for_text_model(
            p_arr(payload, "messages"),
            p_str(payload, "fallback_from"),
        )),
        "images_validate_blocks_plan" => Ok(images::images_validate_blocks_plan(p_arr(
            payload, "messages",
        ))),
        "images_resolve_local_file" => Ok(images::images_resolve_local_file(
            p_opt_str(payload, "raw_b64"),
            p_opt_str(payload, "path"),
            p_str(payload, "filename"),
            p_usize(payload, "max_bytes", 10 * 1024 * 1024),
            p_bool(payload, "allow_ext_fallback", false),
        )),
        "images_claude_max_px" => Ok(images::images_claude_max_px(p_str(payload, "model"))),
        "images_next_downscale_edge" => Ok(images::images_next_downscale_edge(
            p_i64(payload, "width", 0),
            p_i64(payload, "height", 0),
            p_i64(payload, "max_px", 1568),
            p_opt_i64(payload, "long_edge"),
            p_opt_i64(payload, "encoded_bytes"),
            p_i64(payload, "max_base64_bytes", 5_242_880),
        )),

        // ------------------------------------------------------------------
        // Diagnostics & PayloadCapture (`src/diagnostics.rs`)
        // ------------------------------------------------------------------
        "diag_raw_sse_enabled" => Ok(Value::Bool(diagnostics::diag_raw_sse_enabled(
            p_str(payload, "filter"),
            p_str(payload, "model"),
        ))),
        "diag_safe_payload_value" => Ok(diagnostics::diag_safe_payload_value(
            payload.get("value").unwrap_or(&Value::Null),
        )),
        "diag_safe_sse_line" => Ok(Value::String(diagnostics::diag_safe_sse_line(
            p_str(payload, "line"),
            p_bool(payload, "capture_payload", false),
        ))),
        "diag_safe_sse_payload" => Ok(Value::String(diagnostics::diag_safe_sse_payload(
            p_str(payload, "payload"),
            p_bool(payload, "capture_payload", false),
        ))),
        "diag_body_snapshot" => Ok(diagnostics::diag_body_snapshot(
            payload.get("body").unwrap_or(&Value::Null),
        )),
        "diag_ring_new" => {
            let enabled = p_bool(payload, "enabled", false);
            let model = p_str(payload, "model").to_owned();
            let trace_id = p_str(payload, "trace_id").to_owned();
            let body = payload.get("body").unwrap_or(&Value::Null);
            let t0_wall = p_f64(payload, "t0_wall", 0.0);
            let ring = RawSseRing::new(enabled, model, trace_id, body, t0_wall);
            let h = state.alloc_handle();
            state.raw_sse_rings.insert(h, ring);
            Ok(json!({"handle": h}))
        }
        "diag_ring_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.raw_sse_rings.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "diag_ring_retain_line" => {
            let h = p_u64_req(payload, "handle")?;
            let line = p_str(payload, "line");
            let capture_payload = payload.get("capture_payload").and_then(Value::as_bool);
            let record_write = p_bool(payload, "record_write", false);
            let ring = state
                .raw_sse_rings
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid diag_ring handle {h}")))?;
            Ok(ring.retain_line(line, capture_payload, record_write))
        }
        "diag_ring_retain_payload" => {
            let h = p_u64_req(payload, "handle")?;
            let data = p_str(payload, "data");
            let capture_payload = payload.get("capture_payload").and_then(Value::as_bool);
            let record_write = p_bool(payload, "record_write", false);
            let ring = state
                .raw_sse_rings
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid diag_ring handle {h}")))?;
            Ok(ring.retain_payload(data, capture_payload, record_write))
        }
        "diag_ring_format_header" => {
            let h = p_u64_req(payload, "handle")?;
            let ts = p_str(payload, "ts");
            let t0 = p_f64(payload, "t0", 0.0);
            let ring = state
                .raw_sse_rings
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid diag_ring handle {h}")))?;
            Ok(ring.format_header(ts, t0))
        }
        "diag_ring_format_anomaly" => {
            let h = p_u64_req(payload, "handle")?;
            let reason = p_str(payload, "reason");
            let summary = payload.get("summary").unwrap_or(&Value::Null);
            let ts = p_str(payload, "ts");
            let now = p_f64(payload, "now", 0.0);
            let ring = state
                .raw_sse_rings
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid diag_ring handle {h}")))?;
            Ok(ring.format_anomaly(reason, summary, ts, now))
        }
        "diag_ring_format_footer" => {
            let h = p_u64_req(payload, "handle")?;
            let summary = payload.get("summary").unwrap_or(&Value::Null);
            let now = p_f64(payload, "now", 0.0);
            let chunk_count = payload
                .get("chunk_count")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let byte_count = payload
                .get("byte_count")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let ring = state
                .raw_sse_rings
                .get(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid diag_ring handle {h}")))?;
            Ok(ring.format_footer(summary, now, chunk_count, byte_count))
        }
        "payload_capture_new" => {
            let owner_user_id = payload.get("owner_user_id").cloned().unwrap_or(Value::Null);
            let label = p_opt_str(payload, "request_label");
            let max_bytes = p_opt_i64(payload, "max_bytes");
            let max_events = p_opt_i64(payload, "max_events");
            let cap = PayloadCaptureEngine::new(owner_user_id, label, max_bytes, max_events)?;
            let h = state.alloc_handle();
            state.payload_captures.insert(h, cap);
            Ok(json!({"handle": h}))
        }
        "payload_capture_drop" => {
            let h = p_u64_req(payload, "handle")?;
            state.payload_captures.remove(&h);
            Ok(json!({"dropped": true}))
        }
        "payload_capture_new_stream" => {
            let h = p_u64_req(payload, "handle")?;
            let model = p_opt_str(payload, "model");
            let trace_id = p_opt_str(payload, "trace_id");
            let cap = state.payload_captures.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid payload_capture handle {h}"))
            })?;
            Ok(json!(cap.new_stream(model, trace_id)))
        }
        "payload_capture_record" => {
            let h = p_u64_req(payload, "handle")?;
            let stream = payload
                .get("stream")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let data = p_str(payload, "data");
            let cap = state.payload_captures.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid payload_capture handle {h}"))
            })?;
            cap.record(stream, data);
            Ok(json!({"ok": true}))
        }
        "payload_capture_finish" => {
            let h = p_u64_req(payload, "handle")?;
            let stream = payload
                .get("stream")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let st = p_str(payload, "state");
            let malformed = p_bool(payload, "malformed", false);
            let cap = state.payload_captures.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid payload_capture handle {h}"))
            })?;
            cap.finish(stream, st, malformed);
            Ok(json!({"ok": true}))
        }
        "payload_capture_failed" => {
            let h = p_u64_req(payload, "handle")?;
            let cap = state.payload_captures.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid payload_capture handle {h}"))
            })?;
            cap.failed();
            Ok(json!({"ok": true}))
        }
        "payload_capture_close" => {
            let h = p_u64_req(payload, "handle")?;
            let cap = state.payload_captures.get_mut(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid payload_capture handle {h}"))
            })?;
            cap.close();
            Ok(json!({"ok": true}))
        }
        "payload_capture_snapshot" => {
            let h = p_u64_req(payload, "handle")?;
            let cap = state.payload_captures.get(&h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid payload_capture handle {h}"))
            })?;
            Ok(cap.snapshot())
        }

        other => Err(RpcError::value_error(format!("unknown rpc op: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_version_and_core_ops_smoke() {
        let mut state = RpcState::new();
        let ver = dispatch_op(&mut state, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-llm");
        assert_eq!(ver["pure_rust"], true);

        let extracted = dispatch_op(
            &mut state,
            "json_extract",
            &json!({"text": "```json\n{\"ok\": 1}\n```"}),
        )
        .unwrap();
        assert_eq!(extracted["found"], true);
        assert_eq!(extracted["value"]["ok"], 1);

        let classified = dispatch_op(
            &mut state,
            "error_classify",
            &json!({
                "status_code": 429,
                "err_msg": "Rate limit exceeded",
                "model": "gpt-5",
                "max_tokens": 4096,
                "credential_present": true,
                "now": 1000.0
            }),
        )
        .unwrap();
        assert_eq!(classified["exception_class"], "RateLimitError");
    }

    #[test]
    fn rpc_stateful_sse_framer_and_accumulator() {
        let mut state = RpcState::new();
        let fh = dispatch_op(&mut state, "sse_framer_new", &json!({})).unwrap()["handle"]
            .as_u64()
            .unwrap();
        let b64 = BASE64_STANDARD.encode(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        let events = dispatch_op(
            &mut state,
            "sse_framer_feed",
            &json!({"handle": fh, "chunk_b64": b64}),
        )
        .unwrap();
        let arr = events.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        let ah = dispatch_op(
            &mut state,
            "sse_acc_new",
            &json!({"model": "gpt-5", "trace_id": "t1"}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        for ev in arr {
            let _ = dispatch_op(
                &mut state,
                "sse_acc_feed_openai",
                &json!({"handle": ah, "data_str": ev["data"]}),
            )
            .unwrap();
        }
        let fin = dispatch_op(&mut state, "sse_acc_finalize_core", &json!({"handle": ah})).unwrap();
        assert_eq!(fin["message"]["content"], "hi");
        assert_eq!(fin["stream_state"], "provider_finished");

        dispatch_op(&mut state, "sse_framer_drop", &json!({"handle": fh})).unwrap();
        dispatch_op(&mut state, "sse_acc_drop", &json!({"handle": ah})).unwrap();
    }

    #[test]
    fn rpc_stream_progress_and_hot_path_sse_acc_integration() {
        let mut state = RpcState::new();
        let ph = dispatch_op(
            &mut state,
            "stream_progress_new",
            &json!({"timeout_s": 30.0, "started_at": 100.0}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        dispatch_op(
            &mut state,
            "stream_progress_mark_headers",
            &json!({"handle": ph, "now": 100.2}),
        )
        .unwrap();
        dispatch_op(
            &mut state,
            "stream_progress_mark_bytes",
            &json!({"handle": ph, "byte_count": 256, "now": 100.3}),
        )
        .unwrap();

        let ah = dispatch_op(
            &mut state,
            "sse_acc_new",
            &json!({
                "model": "claude-opus-4-7",
                "trace_id": "tr-hot",
                "progress_handle": ph,
            }),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();

        let s1 = dispatch_op(
            &mut state,
            "sse_acc_feed_openai",
            &json!({
                "handle": ah,
                "data_str": r#"{"choices":[{"delta":{"reasoning_content":"hmm"}}]}"#,
                "now": 101.0,
            }),
        )
        .unwrap();
        assert_eq!(s1["progress_updated"], true);
        assert_eq!(s1["actionable_fired"], false);

        let s2 = dispatch_op(
            &mut state,
            "sse_acc_feed_openai",
            &json!({
                "handle": ah,
                "data_str": r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"p\":\"a\"}"}}]}}]}"#,
                "now": 102.0,
            }),
        )
        .unwrap();
        assert_eq!(s2["progress_updated"], true);
        assert_eq!(s2["actionable_fired"], true);
        assert_eq!(s2["tool_open_statuses"].as_array().unwrap().len(), 1);
        assert_eq!(s2["tool_open_statuses"][0]["tool_name"], "read_file");

        let s3 = dispatch_op(
            &mut state,
            "sse_acc_feed_openai",
            &json!({
                "handle": ah,
                "data_str": r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                "now": 102.5,
            }),
        )
        .unwrap();
        assert_eq!(s3["provider_finish"], true);

        let s4 = dispatch_op(
            &mut state,
            "sse_acc_feed_openai",
            &json!({"handle": ah, "data_str": "[DONE]", "now": 102.6}),
        )
        .unwrap();
        assert_eq!(s4["done"], true);

        let ev = dispatch_op(
            &mut state,
            "stream_progress_evidence",
            &json!({"handle": ph, "now": 103.0}),
        )
        .unwrap();
        assert_eq!(ev["response_headers_seen"], true);
        assert_eq!(ev["transport_byte_count"], 256);
        assert_eq!(ev["sse_event_count"], 4);
        assert_eq!(ev["reasoning_chars"], 3);
        assert_eq!(ev["tool_call_count"], 1);
        assert_eq!(ev["provider_finish_seen"], true);
        assert_eq!(ev["done_seen"], true);

        let fin = dispatch_op(
            &mut state,
            "sse_acc_finalize_core",
            &json!({
                "handle": ah,
                "now": 103.0,
                "resp_trace": "rt-1",
                "stream_elapsed_s": 3.0,
                "cache_read": 500,
                "prompt_tokens": 1000,
            }),
        )
        .unwrap();
        assert_eq!(fin["stream_state"], "provider_finished");
        assert!(fin["terminal_line"]
            .as_str()
            .unwrap()
            .contains("provider_finished"));
        assert_eq!(fin["usage_patch"]["resp_trace_id"], "rt-1");
        assert_eq!(fin["cache_info"], " cache_w=0 cache_r=500 (saved ~50%)");
        assert_eq!(fin["progress_evidence"]["done_seen"], true);

        dispatch_op(&mut state, "sse_acc_drop", &json!({"handle": ah})).unwrap();
        dispatch_op(&mut state, "stream_progress_drop", &json!({"handle": ph})).unwrap();
    }

    #[test]
    fn rpc_watchdog_and_transport_stateless_ops() {
        let mut state = RpcState::new();
        let ph = dispatch_op(
            &mut state,
            "stream_progress_new",
            &json!({"timeout_s": 20.0, "started_at": 10.0}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let wd = dispatch_op(
            &mut state,
            "watchdog_new",
            &json!({
                "progress_handle": ph,
                "heartbeat_interval": 5.0,
                "has_on_beat": true,
                "idle_timeout": 15.0,
                "started_at": 10.0,
            }),
        )
        .unwrap();
        assert_eq!(wd["should_start"], true);
        let wh = wd["handle"].as_u64().unwrap();

        let armed = dispatch_op(
            &mut state,
            "watchdog_arm",
            &json!({"handle": wh, "kind": "attempt_deadline", "seconds": 60.0, "now": 10.0}),
        )
        .unwrap();
        assert_eq!(armed["armed"], true);

        let step1 = dispatch_op(
            &mut state,
            "watchdog_step",
            &json!({"handle": wh, "now": 16.0, "abort_triggered": false}),
        )
        .unwrap();
        assert_eq!(step1["stop"], false);
        assert_eq!(step1["fire_on_beat"], true);

        let step2 = dispatch_op(
            &mut state,
            "watchdog_step",
            &json!({"handle": wh, "now": 26.0, "abort_triggered": false}),
        )
        .unwrap();
        assert_eq!(step2["stop"], true);
        assert_eq!(step2["terminal_reason"], "idle_timeout");

        let cls = dispatch_op(
            &mut state,
            "transport_classify_error",
            &json!({
                "has_httpx_write_timeout": true,
                "base_url": "https://api.example.com/v1",
                "write_timeout": 45.0,
                "request_bytes": 12345,
                "cause_type": "WriteTimeout",
            }),
        )
        .unwrap();
        assert_eq!(cls["action"], "RequestUploadTimeoutError");

        let env_t = dispatch_op(
            &mut state,
            "transport_resolve_idle_timeout",
            &json!({
                "primary_name": "TOFU_STREAM_IDLE_TIMEOUT",
                "primary_value": null,
                "aliases": [["OLD_TIMEOUT", "12"]],
            }),
        )
        .unwrap();
        assert_eq!(env_t["seconds"], 30.0);
        assert_eq!(env_t["warnings"].as_array().unwrap().len(), 1);

        let retry = dispatch_op(
            &mut state,
            "transport_retry_plan",
            &json!({"attempt": 0, "max_retries": 3, "aborted": false, "jitter_unit": 0.0}),
        )
        .unwrap();
        assert_eq!(retry["action"], "retry");
        assert!(retry["wait_s"].as_f64().unwrap() > 0.0);

        let outcome = dispatch_op(
            &mut state,
            "transport_stream_outcome_plan",
            &json!({"state": "premature_close"}),
        )
        .unwrap();
        assert_eq!(outcome["failure_stage"], "midstream_close");
        assert_eq!(outcome["network_ok"], false);

        let eg = dispatch_op(
            &mut state,
            "egress_recovery_step",
            &json!({
                "phase": "delay",
                "url": "https://api.example.com",
                "started_at": 0.0,
                "now": 1.0,
                "timeout_s": 30.0,
                "aborted": false,
                "waited": false,
                "retry_after_s": 0.5,
            }),
        )
        .unwrap();
        assert_eq!(eg["action"], "sleep");
        assert_eq!(eg["delay_s"], 0.5);

        dispatch_op(&mut state, "watchdog_drop", &json!({"handle": wh})).unwrap();
        dispatch_op(&mut state, "stream_progress_drop", &json!({"handle": ph})).unwrap();
    }

    #[test]
    fn rpc_responses_ws_and_nonstream_ops() {
        let mut state = RpcState::new();
        let url = dispatch_op(
            &mut state,
            "ws_url",
            &json!({"http_url": "https://api.openai.com/v1/responses"}),
        )
        .unwrap();
        assert_eq!(url, "wss://api.openai.com/v1/responses");

        let hdrs = dispatch_op(
            &mut state,
            "ws_handshake_headers",
            &json!({
                "headers": {"Authorization": "Bearer k", "Content-Type": "application/json"},
                "is_codex": true,
            }),
        )
        .unwrap();
        assert!(hdrs.get("Content-Type").is_none());
        assert!(hdrs.get("OpenAI-Beta").is_some());

        let prep = dispatch_op(
            &mut state,
            "ws_prepare_request",
            &json!({
                "transport_body": {"model": "gpt-5", "stream": true, "input": [{"role": "user", "content": "hi"}]},
                "previous_response_id": "",
                "last_output": [],
            }),
        )
        .unwrap();
        assert_eq!(prep["continuation"], false);
        assert_eq!(prep["sent_items"], 1);

        let ev = dispatch_op(
            &mut state,
            "ws_classify_event",
            &json!({
                "raw_text": r#"{"type":"response.created","response":{"id":"resp_123"}}"#,
                "codex": false,
                "continuation": false,
                "output_started": false,
            }),
        )
        .unwrap();
        assert_eq!(ev["action"], "feed");
        assert_eq!(ev["response_id_loggable"], "resp_123");

        let fin = dispatch_op(
            &mut state,
            "ws_finalize_turn",
            &json!({
                "sent_items": 1,
                "continuation": false,
                "full_reason": "initial",
                "reused_connection": false,
                "reused_idle_connection": false,
                "result_state": "provider_finished",
                "is_verified_complete": true,
                "finish_reason": "stop",
                "program_pending": false,
                "response_id": "resp_123",
                "conversation_key": "conv-1",
            }),
        )
        .unwrap();
        assert_eq!(fin["session_action"], "park");
        assert_eq!(fin["update_continuation"], true);

        let ns = dispatch_op(
            &mut state,
            "nonstream_parse_and_normalize",
            &json!({
                "raw_body": r#"{"choices":[{"message":{"role":"assistant","content":"<think>plan</think>answer","reasoning_content":"deep"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
                "status_code": 200,
                "protocol": "openai",
                "model": "gpt-5",
            }),
        )
        .unwrap();
        assert_eq!(ns["ok"], true);
        assert_eq!(ns["content"], "answer");
        assert_eq!(ns["reasoning_content"], "deep");
        assert!(ns["think_stripped"].is_array());
    }

    #[test]
    fn rpc_images_diagnostics_and_payload_capture() {
        let mut state = RpcState::new();
        let max_px = dispatch_op(
            &mut state,
            "images_claude_max_px",
            &json!({"model": "claude-opus-4-7"}),
        )
        .unwrap();
        assert_eq!(max_px["max_px"], 2000);

        let next_edge = dispatch_op(
            &mut state,
            "images_next_downscale_edge",
            &json!({"width": 4000, "height": 2000, "max_px": 2000}),
        )
        .unwrap();
        assert_eq!(next_edge["size"], json!([2000, 1000]));

        let proj = dispatch_op(
            &mut state,
            "images_project_for_text_model",
            &json!({
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "look"},
                        {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}
                    ]
                }],
                "fallback_from": "gpt-4o",
            }),
        )
        .unwrap();
        assert_eq!(proj["total_images"], 1);

        let png_b64 = BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\n00000000");
        let resolved = dispatch_op(
            &mut state,
            "images_resolve_local_file",
            &json!({"raw_b64": png_b64, "filename": "x.bin", "max_bytes": 1024}),
        )
        .unwrap();
        assert_eq!(resolved["ok"], true);
        assert_eq!(resolved["mime"], "image/png");

        assert_eq!(
            dispatch_op(
                &mut state,
                "diag_raw_sse_enabled",
                &json!({"filter": "1", "model": "gpt-5"})
            )
            .unwrap(),
            true
        );

        let rh = dispatch_op(
            &mut state,
            "diag_ring_new",
            &json!({"enabled": true, "model": "gpt-5", "trace_id": "t1", "body": {"model": "gpt-5"}, "t0_wall": 100.0}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        dispatch_op(
            &mut state,
            "diag_ring_retain_line",
            &json!({"handle": rh, "line": "data: {\"ok\":1}", "record_write": true}),
        )
        .unwrap();
        let anom = dispatch_op(
            &mut state,
            "diag_ring_format_anomaly",
            &json!({"handle": rh, "reason": "test", "summary": {"a": 1}, "ts": "2026-01-01", "now": 101.0}),
        )
        .unwrap();
        assert_eq!(anom["already_dumped"], false);
        assert!(anom["text"].as_str().unwrap().contains("ANOMALY"));
        dispatch_op(&mut state, "diag_ring_drop", &json!({"handle": rh})).unwrap();

        let ch = dispatch_op(
            &mut state,
            "payload_capture_new",
            &json!({"owner_user_id": "u1", "request_label": "req-1", "max_bytes": 1024, "max_events": 10}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let sid = dispatch_op(
            &mut state,
            "payload_capture_new_stream",
            &json!({"handle": ch, "model": "gpt-5", "trace_id": "t1"}),
        )
        .unwrap();
        assert_eq!(sid, 0);
        dispatch_op(
            &mut state,
            "payload_capture_record",
            &json!({"handle": ch, "stream": 0, "data": "{\"a\":1}"}),
        )
        .unwrap();
        dispatch_op(
            &mut state,
            "payload_capture_finish",
            &json!({"handle": ch, "stream": 0, "state": "provider_finished", "malformed": false}),
        )
        .unwrap();
        dispatch_op(&mut state, "payload_capture_close", &json!({"handle": ch})).unwrap();
        let snap = dispatch_op(
            &mut state,
            "payload_capture_snapshot",
            &json!({"handle": ch}),
        )
        .unwrap();
        assert_eq!(snap["contract_version"], "tofu-provider-payload-capture/v1");
        assert_eq!(snap["coverage_complete"], true);
        dispatch_op(&mut state, "payload_capture_drop", &json!({"handle": ch})).unwrap();
    }

    #[test]
    fn rpc_extended_wire_repair_and_sse_ops() {
        let mut state = RpcState::new();
        let fb = dispatch_op(
            &mut state,
            "sse_native_orchestration_fallback",
            &json!({
                "status_code": 400,
                "error_text": "unsupported allowed_callers",
                "programmatic_backend": "native_openai",
                "multi_agent_backend": "local",
                "has_programmatic_eligible_tools": true,
                "has_spawn_agents": false,
            }),
        )
        .unwrap();
        assert_eq!(fb["activated"], true);
        assert_eq!(fb["force_local_programmatic"], true);

        let r404 = dispatch_op(
            &mut state,
            "sse_subscription_404_retry",
            &json!({"status_code": 404, "oauth": "codex", "absorbed": 0}),
        )
        .unwrap();
        assert_eq!(r404["retry"], true);
        assert_eq!(r404["next_absorbed"], 1);

        let hdrs = dispatch_op(
            &mut state,
            "wire_build_attempt_headers",
            &json!({
                "api_protocol": "responses",
                "api_key": "sk-test",
                "trace_id": "tr1",
                "multi_agent_enabled": true,
            }),
        )
        .unwrap();
        assert_eq!(hdrs["OpenAI-Beta"], "responses_multi_agent=v1");
        assert_eq!(hdrs["M-TraceId"], "tr1");

        let frame = dispatch_op(
            &mut state,
            "wire_validate_sent_frame",
            &json!({
                "transport": "http",
                "kind": "full",
                "protocol": "openai",
                "payload_text": "{\"hello\":1}",
                "logical_items": 2,
            }),
        )
        .unwrap();
        assert_eq!(frame["byte_length"], 11);
        assert_eq!(frame["sha256"].as_str().unwrap().len(), 64);

        let sh = dispatch_op(
            &mut state,
            "repair_store_new",
            &json!({"kind": "omissions"}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        assert_eq!(
            dispatch_op(&mut state, "repair_store_is_loaded", &json!({"handle": sh})).unwrap(),
            false
        );
        let learned = dispatch_op(
            &mut state,
            "repair_store_learn",
            &json!({"handle": sh, "route_key": "p1|openai|gpt-5", "item": "temperature", "error_code": "unsupported_parameter", "now": 1000.0}),
        )
        .unwrap();
        assert_eq!(learned["learned"], true);
        assert_eq!(learned["is_new"], true);
        let keys = dispatch_op(
            &mut state,
            "repair_store_keys_for",
            &json!({"handle": sh, "route_key": "p1|openai|gpt-5", "now": 1001.0}),
        )
        .unwrap();
        assert_eq!(keys, json!(["temperature"]));
        dispatch_op(&mut state, "repair_store_drop", &json!({"handle": sh})).unwrap();
    }

    #[test]
    fn rpc_extended_outbound_stream_reasoning_cache_timing_and_errors() {
        let mut state = RpcState::new();

        // stream_validate_result + stream_from_legacy + include_terminal
        let err = dispatch_op(
            &mut state,
            "stream_validate_result",
            &json!({
                "state": "provider_finished",
                "saw_finish_reason": false,
                "saw_done": true,
                "malformed_frame_count": 0,
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert_eq!(
            err.message,
            "provider_finished requires an observed provider finish frame"
        );

        let leg = dispatch_op(
            &mut state,
            "stream_from_legacy",
            &json!({"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop", "usage": {"prompt_tokens": 3}}),
        )
        .unwrap();
        assert_eq!(leg["state"], "provider_finished");
        assert_eq!(leg["saw_finish_reason"], true);

        let proj = dispatch_op(
            &mut state,
            "stream_project_legacy_usage",
            &json!({
                "usage": {"prompt_tokens": 3},
                "state": "provider_finished",
                "evidence": leg["evidence"],
                "provider_finish_reason": "stop",
                "include_terminal": true,
            }),
        )
        .unwrap();
        assert_eq!(proj["_stream_terminal"]["state"], "provider_finished");
        assert_eq!(proj["_stream_terminal"]["provider_finish_reason"], "stop");

        // error_format_transport_message with Python :g formatting
        let tmsg = dispatch_op(
            &mut state,
            "error_format_transport_message",
            &json!({
                "failure_stage": "upload",
                "reason": "timeout",
                "base_url": "https://user:pass@api.example.com/v1?secret=1",
                "timeout_seconds": 60.0,
                "request_bytes": 512,
            }),
        )
        .unwrap();
        assert_eq!(tmsg["error_kind"], "timeout");
        assert_eq!(tmsg["base_url"], "https://api.example.com/v1");
        assert_eq!(
            tmsg["message"],
            "Request upload timed out (timeout budget: 60s); request body: 512 bytes; endpoint: https://api.example.com/v1"
        );

        // diag_timing_finish_subtree
        let th = dispatch_op(
            &mut state,
            "diag_timing_new",
            &json!({"timing_id": "t1", "kind": "req", "started": 0.0}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let parent_ord = dispatch_op(
            &mut state,
            "diag_timing_start",
            &json!({"handle": th, "name": "outer", "started": 0.0}),
        )
        .unwrap()["ordinal"]
            .as_u64()
            .unwrap();
        let _child = dispatch_op(
            &mut state,
            "diag_timing_start",
            &json!({"handle": th, "name": "inner", "parent": parent_ord, "started": 0.5}),
        )
        .unwrap();
        let sub = dispatch_op(
            &mut state,
            "diag_timing_finish_subtree",
            &json!({"handle": th, "parent_id": parent_ord, "error_type": "TimeoutError", "error_code": "E_TO", "now": 1.5}),
        )
        .unwrap();
        assert_eq!(sub["finished_ordinals"].as_array().unwrap().len(), 1);
        assert_eq!(sub["emit_events"][0]["error_type"], "TimeoutError");
        dispatch_op(&mut state, "diag_timing_drop", &json!({"handle": th})).unwrap();

        // cache_apply_unsettled
        let cached = dispatch_op(
            &mut state,
            "cache_apply_unsettled",
            &json!({
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": "hello"}
                ],
                "api_protocol": "anthropic",
                "mid_mode_raw": "drop",
                "prefill_sentinel": "__PREFILL__",
                "use_extended_ttl": true,
            }),
        )
        .unwrap();
        assert_eq!(cached["bp"], 2);
        assert_eq!(
            cached["messages"][0]["content"][0]["cache_control"]["ttl"],
            "1h"
        );

        // tool_call_ids_resolve_contract
        let contract = dispatch_op(
            &mut state,
            "tool_call_ids_resolve_contract",
            &json!({"protocol": "openai", "creator_family": "anthropic"}),
        )
        .unwrap();
        assert_eq!(
            contract["name"],
            "openai_chat_completions+anthropic_messages"
        );
        assert_eq!(contract["max_length"], 40);

        // reasoning_compile_legacy_or_plugin + reasoning_prune_family_params
        let rc = dispatch_op(
            &mut state,
            "reasoning_compile_legacy_or_plugin",
            &json!({
                "body": {
                    "model": "gpt-5",
                    "temperature": 0.7,
                    "_reasoning_intent": {
                        "version": 1,
                        "mode": "exact",
                        "value": "high",
                        "strict": true,
                        "sampling": {"temperature": 0.7},
                        "source": "product"
                    }
                },
                "model": "gpt-5",
                "thinking_format": "",
                "facts": {"is_gpt5": true, "gpt_effort": "high"},
            }),
        )
        .unwrap();
        assert_eq!(rc["stage"], "done");
        assert_eq!(rc["body"]["reasoning_effort"], "high");
        assert!(rc["body"].get("temperature").is_none());

        // anthropic_out_assistant_blocks skip_appended_arg_parse + anthropic_out_convert_unsettled_slice
        let ab = dispatch_op(
            &mut state,
            "anthropic_out_assistant_blocks",
            &json!({
                "msg": {
                    "role": "assistant",
                    "_anthropic_content_blocks": [{"type": "tool_use", "id": "c1", "name": "a", "input": {}}],
                    "tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "not-json"}},
                        {"id": "c2", "type": "function", "function": {"name": "b", "arguments": "{\"x\":1}"}}
                    ]
                },
                "skip_appended_arg_parse": true,
            }),
        )
        .unwrap();
        assert_eq!(ab["replayed_call_ids"], json!(["c1"]));
        assert_eq!(ab["appended_tool_call_indices"], json!([1]));
        assert_eq!(ab["blocks"].as_array().unwrap().len(), 2);

        // tool_wire_mark_execute_freeform + responses_out_convert_tools + responses_out_messages_to_input
        let ff = dispatch_op(
            &mut state,
            "tool_wire_mark_execute_freeform",
            &json!({
                "tools": [{"type": "function", "function": {"name": "execute", "parameters": {}}}],
                "enabled": true,
            }),
        )
        .unwrap();
        assert_eq!(ff["tools"][0]["function"]["x-tofu-freeform"], true);

        let rt = dispatch_op(
            &mut state,
            "responses_out_convert_tools",
            &json!({"tools": [{"type": "function", "function": {"name": "read_file", "description": "Read", "parameters": {"type": "object"}}}]}),
        )
        .unwrap();
        assert_eq!(rt["tools"][0]["name"], "read_file");

        let ri = dispatch_op(
            &mut state,
            "responses_out_messages_to_input",
            &json!({"messages": [{"role": "user", "content": "hi"}]}),
        )
        .unwrap();
        assert_eq!(ri["items"].as_array().unwrap().len(), 1);
    }
}
