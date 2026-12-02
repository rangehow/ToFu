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
use crate::errors::{self, ClassifyHttpErrorInput};
use crate::json_extract;
use crate::reasoning;
use crate::reasoning_legacy::{self, LegacyModelFacts};
use crate::request_repair::{self, WithdrawnThinkingStore};
use crate::responses_inbound;
use crate::responses_outbound;
use crate::responses_reasoning::ReasoningSummaryReconciler;
use crate::responses_replay;
use crate::responses_sse::ResponsesSseTranslator;
use crate::sse_core::{self, SseAccumulatorEngine};
use crate::sse_framer::{SseEvent, SseFramer, MAX_SSE_EVENT_BYTES};
use crate::stream_result;
use crate::tool_call_ids::{self, ToolCallIdContractSpec};
use crate::tool_wire;
use crate::wire_utils;

#[derive(Clone, Debug)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
}

impl RpcError {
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
            Ok(Value::Object(stream_result::project_legacy_stream_usage(
                payload.get("usage"),
                p_str(payload, "state"),
                &evidence,
            )))
        }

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
        "sse_acc_new" => {
            let model = p_str(payload, "model").to_owned();
            let trace_id = p_str(payload, "trace_id").to_owned();
            let mm_mode = p_bool(payload, "mm_mode", false);
            let sent_tools = p_str_set(payload, "sent_tool_names");
            let engine = SseAccumulatorEngine::new(model, trace_id, mm_mode, sent_tools);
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
            Ok(json!({"ok": true}))
        }
        "sse_acc_feed_openai" => {
            let h = p_u64_req(payload, "handle")?;
            let data_str = p_str(payload, "data_str");
            let eng = state
                .sse_accumulators
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            Ok(eng.feed_openai_payload(data_str))
        }
        "sse_acc_process_chunk" => {
            let h = p_u64_req(payload, "handle")?;
            let chunk = payload.get("chunk").unwrap_or(&Value::Null);
            let eng = state
                .sse_accumulators
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            Ok(eng.process_openai_chunk(chunk))
        }
        "sse_acc_process_translated" => {
            let h = p_u64_req(payload, "handle")?;
            let items = p_arr(payload, "items");
            let inc = p_bool(payload, "inc_chunk_count", false);
            let eng = state
                .sse_accumulators
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            if inc {
                eng.chunk_count += 1;
            }
            Ok(eng.process_translated_chunks(items))
        }
        "sse_acc_feed_anthropic_handle" => {
            let acc_h = p_u64_req(payload, "acc_handle")?;
            let tr_h = p_u64_req(payload, "translator_handle")?;
            let data_str = p_str(payload, "data_str");
            {
                let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
                })?;
                if eng.protocol_mismatch_stop {
                    return Ok(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    );
                }
                if data_str == "[DONE]" {
                    eng.saw_done = true;
                    return Ok(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": true, "sse_error": null, "parse_error_abort": null}),
                    );
                }
                if data_str.trim().is_empty() {
                    return Ok(
                        json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    );
                }
                eng.chunk_count += 1;
                match serde_json::from_str::<Value>(data_str) {
                    Err(_) => {
                        eng.malformed_frame_count += 1;
                        return Ok(
                            json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json: translated provider event error=JSONDecodeError"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                        );
                    }
                    Ok(v) if !v.is_object() => {
                        eng.malformed_frame_count += 1;
                        return Ok(
                            json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json_shape: translated provider event was not an object"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                        );
                    }
                    Ok(_) => {}
                }
            }
            let items = {
                let tr = state.anthropic_sse.get_mut(&tr_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid anthropic_sse handle {tr_h}"))
                })?;
                tr.translate(data_str)
            };
            let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
            })?;
            Ok(eng.process_translated_chunks(&items))
        }
        "sse_acc_feed_responses_handle" => {
            let acc_h = p_u64_req(payload, "acc_handle")?;
            let tr_h = p_u64_req(payload, "translator_handle")?;
            let data_str = p_str(payload, "data_str");
            {
                let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
                })?;
                if eng.protocol_mismatch_stop {
                    return Ok(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    );
                }
                if data_str == "[DONE]" {
                    eng.saw_done = true;
                    return Ok(
                        json!({"stop": true, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": true, "sse_error": null, "parse_error_abort": null}),
                    );
                }
                if data_str.trim().is_empty() {
                    return Ok(
                        json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                    );
                }
                eng.chunk_count += 1;
                match serde_json::from_str::<Value>(data_str) {
                    Err(_) => {
                        eng.malformed_frame_count += 1;
                        return Ok(
                            json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json: translated provider event error=JSONDecodeError"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                        );
                    }
                    Ok(v) if !v.is_object() => {
                        eng.malformed_frame_count += 1;
                        return Ok(
                            json!({"stop": false, "thinking_deltas": [], "content_deltas": [], "ready_tool_calls": [], "tool_progress_events": [], "malformed": [{"count": 1, "diagnostics": ["invalid_json_shape: translated provider event was not an object"]}], "anomalies": [], "provider_finish": false, "done": false, "sse_error": null, "parse_error_abort": null}),
                        );
                    }
                    Ok(_) => {}
                }
            }
            let items = {
                let tr = state.responses_sse.get_mut(&tr_h).ok_or_else(|| {
                    RpcError::runtime_error(format!("invalid responses_sse handle {tr_h}"))
                })?;
                tr.translate(data_str)
            };
            let eng = state.sse_accumulators.get_mut(&acc_h).ok_or_else(|| {
                RpcError::runtime_error(format!("invalid sse_acc handle {acc_h}"))
            })?;
            Ok(eng.process_translated_chunks(&items))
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
            let eng = state
                .sse_accumulators
                .get_mut(&h)
                .ok_or_else(|| RpcError::runtime_error(format!("invalid sse_acc handle {h}")))?;
            Ok(eng.finalize_core(timeout_s))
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
            anthropic_outbound::build_assistant_blocks(
                msg,
                replay_unsigned,
                &wire_ids,
                parsed_inputs.map(Vec::as_slice),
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
}
