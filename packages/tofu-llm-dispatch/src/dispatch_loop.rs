//! Dispatch loop planning, empty-pick policy, stream-only filtering, dispatch
//! metadata construction, body adaptation planning, race error handling, and
//! exhaustion/saturation budget planners.
//!
//! Pure-Rust authority for:
//!   - `lib/llm_dispatch/_api_stream.py`
//!   - `lib/llm_dispatch/_api_chat.py`
//!   - `lib/llm_dispatch/_api_stream_state.py`
//!   - `lib/llm_dispatch/_api_multi.py`
//!   - `lib/llm_dispatch/_api_budget.py`

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::dispatch_policy::{
    check_warm_sticky_hold, compute_stream_settlement, StreamSettlementInput,
};
use crate::retry_state::EXCLUSION_RESET_INTERVAL_S;

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn key_tail_last4(raw: &str) -> String {
    let mut rev: Vec<char> = raw.chars().rev().take(4).collect();
    rev.reverse();
    rev.into_iter().collect()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

// ── Budget: saturation & exhaustion ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SaturationPlanInput {
    #[serde(default)]
    pub log_prefix: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub elapsed_s: f64,
    #[serde(default)]
    pub budget_s: f64,
    #[serde(default)]
    pub cycles: i64,
    #[serde(default)]
    pub model: Option<String>,
}

/// Plan the warning log, audit payload, and RateLimitError fields for 429 saturation.
pub fn budget_plan_saturation(inp: &SaturationPlanInput) -> Value {
    let model_str = inp.model.as_deref().unwrap_or("");
    let model_display = if model_str.is_empty() { "?" } else { model_str };
    let elapsed_s = inp.elapsed_s.max(0.0);
    let budget_s = inp.budget_s.max(0.0);
    json!({
        "log_message": format!(
            "{} {}: 429 saturation — every candidate slot continuously rate-limited for {:.0}s (budget {:.0}s, {} cycles, model={}) — escalating to caller for model fallback",
            inp.log_prefix, inp.label, elapsed_s, budget_s, inp.cycles, model_display
        ),
        "audit_event": "llm_429_saturation",
        "audit_fields": {
            "model": model_str,
            "elapsed_s": round1(elapsed_s),
            "cycles": inp.cycles,
            "budget_s": budget_s,
        },
        "error_message": format!(
            "429 saturation: all candidate slots continuously rate-limited for {:.0}s (budget {:.0}s, {} cycles)",
            elapsed_s, budget_s, inp.cycles
        ),
        "error_reason": format!("saturation:{:.0}s", elapsed_s),
        "status_code": 429,
        "is_saturation": true,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExhaustionPlanInput {
    #[serde(default)]
    pub has_last_err: bool,
    #[serde(default)]
    pub last_err_kind: String,
    #[serde(default)]
    pub last_err_str: String,
    #[serde(default)]
    pub last_err_base_url: String,
    #[serde(default)]
    pub first_err_is_bad_request: bool,
    #[serde(default)]
    pub first_err_differs_from_last: bool,
    #[serde(default)]
    pub strict_billing_stop_admission: bool,
    #[serde(default)]
    pub capability: String,
    #[serde(default)]
    pub prefer_model: Option<String>,
}

/// Plan the exact exception raised by `_raise_dispatch_exhausted`.
pub fn budget_plan_exhaustion(inp: &ExhaustionPlanInput) -> Value {
    let prefer = inp.prefer_model.as_deref().filter(|s| !s.is_empty());
    let target = match prefer {
        Some(m) => format!("model={m}"),
        None => format!("capability={}", inp.capability),
    };
    if !inp.has_last_err && inp.strict_billing_stop_admission {
        return json!({
            "action": "raise_no_admissible_slot",
            "message": format!("No policy-admissible slot for {target}; no upstream request was sent"),
        });
    }
    if inp.has_last_err && inp.last_err_kind == "endpoint_unreachable" {
        let label = match prefer {
            Some(m) => format!("model {}", py_repr_str(m)),
            None => format!("capability {}", py_repr_str(&inp.capability)),
        };
        let mut msg = format!(
            "Endpoint unreachable during connection setup for {label}. Last connection failure: {}",
            inp.last_err_str
        );
        if !inp.last_err_base_url.is_empty() {
            msg.push_str(&format!(" (last tried: {})", inp.last_err_base_url));
        }
        return json!({
            "action": "raise_endpoint_unreachable",
            "message": msg,
            "base_url": inp.last_err_base_url,
        });
    }
    if inp.has_last_err
        && inp.first_err_is_bad_request
        && inp.last_err_kind == "bad_request"
        && inp.first_err_differs_from_last
    {
        return json!({
            "action": "raise_first_from_last",
        });
    }
    if inp.has_last_err {
        return json!({
            "action": "raise_last",
        });
    }
    json!({
        "action": "raise_no_capable_slot",
        "message": format!("No slot available for {target}; no upstream request was sent"),
    })
}

// ── Loop top & empty-pick planners ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoopTopPlanInput {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub log_prefix: String,
    #[serde(default)]
    pub prefer_model: Option<String>,
    #[serde(default)]
    pub gateway_budget_s: f64,
    #[serde(default)]
    pub gateway_streak_start: Option<f64>,
    #[serde(default)]
    pub saturation_budget_s: f64,
    #[serde(default)]
    pub saturation_start: Option<f64>,
    #[serde(default)]
    pub capacity_wait_cycles: i64,
    #[serde(default)]
    pub now_monotonic: f64,
    #[serde(default)]
    pub last_exclusion_reset: f64,
    #[serde(default = "default_reset_interval")]
    pub exclusion_reset_interval_s: f64,
    #[serde(default)]
    pub has_transient_exclusions: bool,
    #[serde(default)]
    pub has_durable_exclusions: bool,
    #[serde(default)]
    pub has_last_err: bool,
    #[serde(default)]
    pub last_err_str: String,
    #[serde(default)]
    pub warm_held: bool,
    #[serde(default)]
    pub warm_remaining_s: Option<f64>,
    #[serde(default)]
    pub warm_key: String,
    #[serde(default)]
    pub warm_conv: String,
    #[serde(default = "default_warm_budget_ms")]
    pub warm_budget_ms: f64,
    #[serde(default = "default_warm_max_ms")]
    pub warm_max_ms: f64,
}

fn default_reset_interval() -> f64 {
    EXCLUSION_RESET_INTERVAL_S
}

fn default_warm_budget_ms() -> f64 {
    1500.0
}

fn default_warm_max_ms() -> f64 {
    8000.0
}

/// Plan the loop-top checks (gateway outage, 429 saturation, periodic exclusion reset,
/// and warm sticky key hold) for sync stream, async stream, and non-stream chat.
pub fn policy_plan_loop_top(inp: &LoopTopPlanInput) -> Value {
    let label = if inp.mode.is_empty() {
        "dispatch_stream"
    } else {
        inp.mode.as_str()
    };

    if label != "dispatch_chat"
        && inp.gateway_budget_s > 0.0
        && inp
            .gateway_streak_start
            .is_some_and(|s| (inp.now_monotonic - s) > inp.gateway_budget_s)
    {
        let err_200 = truncate_chars(&inp.last_err_str, 200);
        let log_msg = if label == "async_dispatch_stream" {
            format!(
                "{} async_dispatch_stream: upstream outage (gateway 5xx or unreachable endpoint) exceeded {:.0}s budget — giving up. Last error: {}",
                inp.log_prefix, inp.gateway_budget_s, err_200
            )
        } else {
            format!(
                "{} dispatch_stream: upstream outage (gateway 5xx or unreachable endpoint) exceeded {:.0}s budget — giving up so the worker thread is freed. Last error: {}",
                inp.log_prefix, inp.gateway_budget_s, err_200
            )
        };
        return json!({
            "action": "raise_gateway_outage",
            "log_level": "error",
            "log_message": log_msg,
            "use_last_err": inp.has_last_err,
            "fallback_message": format!(
                "Gateway outage: no slot reachable for {:.0}s",
                inp.gateway_budget_s
            ),
            "reset_exclusions": false,
            "warm_hold": Value::Null,
        });
    }

    let should_reset = inp.capacity_wait_cycles > 0
        && (inp.now_monotonic - inp.last_exclusion_reset) >= inp.exclusion_reset_interval_s;

    if inp.saturation_budget_s > 0.0 {
        if let Some(sat_start) = inp.saturation_start {
            let elapsed_s = inp.now_monotonic - sat_start;
            if elapsed_s > inp.saturation_budget_s {
                let sat_plan = budget_plan_saturation(&SaturationPlanInput {
                    log_prefix: inp.log_prefix.clone(),
                    label: label.to_owned(),
                    elapsed_s,
                    budget_s: inp.saturation_budget_s,
                    cycles: inp.capacity_wait_cycles,
                    model: inp.prefer_model.clone(),
                });
                return json!({
                    "action": "raise_saturation",
                    "saturation": sat_plan,
                    "reset_exclusions": label == "async_dispatch_stream" && should_reset,
                    "clear_transient": inp.has_transient_exclusions,
                    "log_durable_debug": inp.has_durable_exclusions,
                    "warm_hold": Value::Null,
                });
            }
        }
    }

    let warm_hold = if !inp.warm_held && label != "dispatch_chat" {
        if let Some(rem) = inp.warm_remaining_s {
            let plan = check_warm_sticky_hold(rem, inp.warm_budget_ms, inp.warm_max_ms);
            let hold = plan.get("hold").and_then(Value::as_bool).unwrap_or(false);
            let wait_s = plan.get("wait_s").and_then(Value::as_f64).unwrap_or(0.0);
            let kind = plan.get("kind").and_then(Value::as_str).unwrap_or("");
            let ceiling_s = plan.get("ceiling_s").and_then(Value::as_f64).unwrap_or(0.0);
            if hold {
                json!({
                    "hold": true,
                    "wait_s": wait_s,
                    "kind": kind,
                    "ceiling_s": ceiling_s,
                    "log_level": "info",
                    "log_message": format!(
                        "{} {}: holding {:.2}s for conv={} warm key {} ({}) to keep prompt cache warm",
                        inp.log_prefix, label, wait_s, inp.warm_conv, inp.warm_key, kind
                    ),
                })
            } else {
                json!({
                    "hold": false,
                    "wait_s": 0.0,
                    "kind": "",
                    "ceiling_s": ceiling_s,
                    "log_level": "debug",
                    "log_message": format!(
                        "{} {}: warm key {} cooldown {:.1}s exceeds hold ceiling {:.1}s — genuine backoff, rebinding cold",
                        inp.log_prefix, label, inp.warm_key, rem, ceiling_s
                    ),
                })
            }
        } else {
            Value::Null
        }
    } else {
        Value::Null
    };

    json!({
        "action": "continue",
        "reset_exclusions": should_reset,
        "clear_transient": should_reset && inp.has_transient_exclusions,
        "log_durable_debug": should_reset && inp.has_durable_exclusions,
        "warm_hold": warm_hold,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EmptyPickPlanInput {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub log_prefix: String,
    #[serde(default)]
    pub strict_model: bool,
    #[serde(default)]
    pub hard_attempts: i64,
    #[serde(default)]
    pub max_retries: i64,
    #[serde(default)]
    pub cooldown_cycles: i64,
    #[serde(default)]
    pub capacity_wait_cycles: i64,
    #[serde(default)]
    pub can_relax_avoid: bool,
    #[serde(default)]
    pub slots_exist: bool,
    #[serde(default)]
    pub cycling_can_serve: bool,
    #[serde(default)]
    pub has_held_routes: bool,
    #[serde(default)]
    pub held_probe_delay_s: f64,
}

/// Plan the empty-pick recovery path (relax avoid_pairs, held-route probe wait,
/// cooldown poll, or give-up break) across sync stream, async stream, and chat.
pub fn policy_plan_empty_pick(inp: &EmptyPickPlanInput) -> Value {
    let mode = if inp.mode.is_empty() {
        "dispatch_stream"
    } else {
        inp.mode.as_str()
    };

    if mode != "dispatch_chat" && inp.can_relax_avoid {
        let log_msg = if mode == "dispatch_stream" {
            Some(format!(
                "{} dispatch_stream: relaxing avoid_pairs — every other slot is in cooldown/excluded",
                inp.log_prefix
            ))
        } else {
            None
        };
        return json!({
            "action": "relax_avoid",
            "log_level": if log_msg.is_some() { json!("info") } else { Value::Null },
            "log_message": log_msg,
        });
    }

    if inp.slots_exist || inp.cycling_can_serve {
        if !inp.slots_exist && inp.has_held_routes {
            return json!({
                "action": "held_probe_wait",
                "try_credential_outage_retry_cooled": true,
                "note_dispatch_wait": mode != "async_dispatch_stream",
                "sleep_s": inp.held_probe_delay_s.max(0.0),
            });
        }
        let next_cd = inp.cooldown_cycles + 1;
        let next_cap = inp.capacity_wait_cycles + 1;
        let notify_waiting = mode != "dispatch_chat" && (next_cd == 1 || next_cd % 20 == 0);
        let (log_level, log_message) = if mode == "dispatch_stream" && next_cd % 20 == 0 {
            (
                json!("info"),
                json!(format!(
                    "{} dispatch_stream: still cycling (slots cooling, {} times, strict={}), waiting for cooldown to expire…",
                    inp.log_prefix,
                    next_cd,
                    if inp.strict_model { "True" } else { "False" }
                )),
            )
        } else if mode == "dispatch_chat" && next_cap % 20 == 0 {
            (
                json!("info"),
                json!(format!(
                    "{} dispatch_chat: still cycling (slots cooling, {} times), waiting for cooldown to expire…",
                    inp.log_prefix, next_cap
                )),
            )
        } else {
            (Value::Null, Value::Null)
        };
        return json!({
            "action": "cooldown_poll",
            "sleep_s": 0.3,
            "next_cooldown_cycles": next_cd,
            "next_capacity_wait_cycles": next_cap,
            "notify_waiting": notify_waiting,
            "log_level": log_level,
            "log_message": log_message,
        });
    }

    let break_log = match mode {
        "async_dispatch_stream" => json!(format!(
            "{} async_dispatch_stream: NO CAPABLE SLOT on attempt {}/{}",
            inp.log_prefix,
            inp.hard_attempts + 1,
            inp.max_retries
        )),
        "dispatch_stream" => json!("summarize"),
        _ => Value::Null,
    };
    json!({
        "action": "check_cooled_or_break",
        "try_credential_outage_retry_cooled": true,
        "break_log": break_log,
    })
}

// ── Stream-only filtering for non-stream dispatch_chat ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StreamOnlySlotInput {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub oauth: String,
    #[serde(default)]
    pub stream_only: bool,
}

/// Filter stream-only models for non-streaming `dispatch_chat`.
/// Codex Responses slots aggregate a verified stream and remain eligible.
pub fn policy_filter_stream_only_models(
    initial_exclude_models: &[String],
    slots: &[StreamOnlySlotInput],
) -> Value {
    let mut excluded: BTreeSet<String> = initial_exclude_models.iter().cloned().collect();
    let mut added: Vec<String> = Vec::new();
    for slot in slots {
        let collected_subscription = slot.protocol == "responses" && slot.oauth == "codex";
        if slot.stream_only && !collected_subscription && !excluded.contains(&slot.model) {
            excluded.insert(slot.model.clone());
            added.push(slot.model.clone());
        }
    }
    json!({
        "excluded_models": excluded.into_iter().collect::<Vec<_>>(),
        "added_models": added,
    })
}

// ── Dispatch metadata builder (`usage['_dispatch']`) ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DispatchMetadataInput {
    #[serde(default)]
    pub mode: String, // "stream" | "chat" | "race"
    #[serde(default)]
    pub key_name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub key_tail: String,
    #[serde(default)]
    pub key_hint: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub subscription_attribution: Map<String, Value>,
    #[serde(default)]
    pub route_snapshot: Value,
    #[serde(default)]
    pub offering_actual_pricing: Option<Value>,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub responses_profile: String,
    // Timing & retry fields
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub latency_ema: f64,
    #[serde(default)]
    pub ttft_ms: Option<f64>,
    #[serde(default)]
    pub raw_stream_state: String,
    #[serde(default)]
    pub missing_done: bool,
    #[serde(default)]
    pub completed_at_unix_ns: i64,
    #[serde(default)]
    pub attempt_started_ns: Option<i64>,
    #[serde(default)]
    pub hard_attempts: i64,
    #[serde(default)]
    pub count_429: i64,
    #[serde(default)]
    pub cooldown_cycles: i64,
    #[serde(default)]
    pub queue_wait_ms: f64,
    #[serde(default)]
    pub route_selection_ms: f64,
}

/// Build the `usage['_dispatch']` metadata dictionary for stream, chat, or race dispatch.
pub fn policy_build_dispatch_metadata(inp: &DispatchMetadataInput) -> Value {
    let logical = if !inp.logical_model.is_empty() {
        inp.logical_model.as_str()
    } else {
        inp.model.as_str()
    };
    let tail = if !inp.key_tail.is_empty() {
        key_tail_last4(&inp.key_tail)
    } else {
        key_tail_last4(&inp.api_key)
    };
    let protocol = if !inp.protocol.is_empty() {
        inp.protocol.as_str()
    } else {
        "openai"
    };

    let mut out = Map::new();
    out.insert("key".into(), json!(inp.key_name));
    out.insert("model".into(), json!(inp.model));
    out.insert("logical_model".into(), json!(logical));
    out.insert("key_tail".into(), json!(tail));

    if inp.mode == "race" {
        out.insert("provider_id".into(), json!(inp.provider_id));
        for (k, v) in &inp.subscription_attribution {
            out.insert(k.clone(), v.clone());
        }
        out.insert("protocol".into(), json!(protocol));
        out.insert("responses_profile".into(), json!(inp.responses_profile));
        out.insert("latency_ms".into(), json!(inp.latency_ema.round() as i64));
        out.insert("mode".into(), json!("race"));
        return Value::Object(out);
    }

    let eff_provider = if !inp.routing_provider_id.is_empty() {
        inp.routing_provider_id.as_str()
    } else {
        inp.provider_id.as_str()
    };
    out.insert("key_hint".into(), json!(truncate_chars(&inp.key_hint, 64)));
    out.insert("provider_id".into(), json!(eff_provider));
    for (k, v) in &inp.subscription_attribution {
        out.insert(k.clone(), v.clone());
    }
    out.insert(
        "route_snapshot".into(),
        if inp.route_snapshot.is_object() {
            inp.route_snapshot.clone()
        } else {
            Value::Object(Map::new())
        },
    );
    if let Some(ref pricing) = inp.offering_actual_pricing {
        if !pricing.is_null() {
            out.insert("offering_actual_pricing".into(), pricing.clone());
        }
    }
    out.insert("protocol".into(), json!(protocol));
    out.insert("responses_profile".into(), json!(inp.responses_profile));

    if inp.mode == "chat" {
        let lat = inp.latency_ms.max(0.0);
        let stream_started = inp.completed_at_unix_ns - (lat * 1_000_000.0).round() as i64;
        out.insert("latency_ms".into(), json!(lat.round() as i64));
        out.insert("ttft_ms".into(), json!(round3(lat)));
        out.insert(
            "attempt_started_at_unix_ns".into(),
            json!(inp.attempt_started_ns.unwrap_or(0)),
        );
        out.insert("stream_started_at_unix_ns".into(), json!(stream_started));
        out.insert(
            "first_content_at_unix_ns".into(),
            json!(inp.completed_at_unix_ns),
        );
        out.insert(
            "stream_completed_at_unix_ns".into(),
            json!(inp.completed_at_unix_ns),
        );
        out.insert(
            "ttft_measurement".into(),
            json!("nonstream_response_complete_upper_bound"),
        );
        out.insert("queue_wait_ms".into(), json!(round3(inp.queue_wait_ms)));
        out.insert(
            "queue_wait_measurement".into(),
            json!("dispatcher_backpressure_only"),
        );
        out.insert(
            "route_selection_ms".into(),
            json!(round3(inp.route_selection_ms)),
        );
        out.insert("attempt".into(), json!(inp.hard_attempts + 1));
        out.insert(
            "429_retries".into(),
            json!(inp.count_429 + inp.cooldown_cycles),
        );
        out.insert("slot_wait_cycles".into(), json!(inp.cooldown_cycles));
        out.insert("upstream_429_retries".into(), json!(inp.count_429));
        return Value::Object(out);
    }

    // Default: "stream"
    let settlement = compute_stream_settlement(&StreamSettlementInput {
        raw_stream_state: inp.raw_stream_state.clone(),
        missing_done: inp.missing_done,
        latency_ms: inp.latency_ms,
        ttft_ms: inp.ttft_ms,
        completed_at_unix_ns: inp.completed_at_unix_ns,
        attempt_started_ns: inp.attempt_started_ns,
        hard_attempts: inp.hard_attempts,
        count_429: inp.count_429,
        queue_wait_ms: inp.queue_wait_ms,
        route_selection_ms: inp.route_selection_ms,
    });
    out.insert(
        "latency_ms".into(),
        settlement["latency_ms_rounded"].clone(),
    );
    out.insert("ttft_ms".into(), settlement["ttft_ms_rounded"].clone());
    out.insert(
        "ttft_measurement".into(),
        settlement["ttft_measurement"].clone(),
    );
    if let Some(started_ns) = inp.attempt_started_ns {
        out.insert("attempt_started_at_unix_ns".into(), json!(started_ns));
    }
    out.insert(
        "stream_started_at_unix_ns".into(),
        settlement["stream_started_at_unix_ns"].clone(),
    );
    out.insert(
        "first_content_at_unix_ns".into(),
        settlement["first_content_at_unix_ns"].clone(),
    );
    out.insert(
        "stream_completed_at_unix_ns".into(),
        settlement["stream_completed_at_unix_ns"].clone(),
    );
    out.insert("attempt".into(), settlement["attempt"].clone());
    out.insert("429_retries".into(), settlement["429_retries"].clone());
    out.insert("queue_wait_ms".into(), settlement["queue_wait_ms"].clone());
    out.insert(
        "queue_wait_measurement".into(),
        json!("dispatcher_backpressure_only"),
    );
    out.insert(
        "route_selection_ms".into(),
        settlement["route_selection_ms"].clone(),
    );
    Value::Object(out)
}

// ── Stream body adaptation planner ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BodyAdaptationPlanInput {
    #[serde(default)]
    pub is_body: bool,
    #[serde(default)]
    pub slot_model: String,
    #[serde(default)]
    pub slot_logical_model: String,
    #[serde(default)]
    pub slot_provider_id: String,
    #[serde(default)]
    pub slot_routing_provider_id: String,
    #[serde(default)]
    pub slot_route_offering_id: String,
    #[serde(default)]
    pub slot_route_deployment_id: String,
    #[serde(default)]
    pub slot_protocol: String,
    #[serde(default)]
    pub slot_responses_profile: String,
    #[serde(default)]
    pub slot_max_output_tokens: i64,
    #[serde(default)]
    pub source_model: Option<String>,
    #[serde(default)]
    pub has_reasoning_intent: bool,
    #[serde(default)]
    pub has_explicit_thinking_controls: bool,
    #[serde(default)]
    pub has_max_tokens: bool,
    #[serde(default)]
    pub has_messages: bool,
    #[serde(default)]
    pub tools_same_object: bool,
    #[serde(default)]
    pub is_gemini: bool,
    #[serde(default)]
    pub is_claude: bool,
    #[serde(default)]
    pub gateway_honors_cache_knowledge: bool,
    #[serde(default)]
    pub gateway_honors_cache_wire: bool,
}

/// Plan the exact body adaptation passes for `_adapt_stream_body_for_slot`.
pub fn policy_plan_body_adaptation(inp: &BodyAdaptationPlanInput) -> Value {
    let knowledge_model = if !inp.slot_logical_model.is_empty() {
        inp.slot_logical_model.as_str()
    } else {
        inp.slot_model.as_str()
    };
    let effective_provider_id = if !inp.slot_routing_provider_id.is_empty() {
        inp.slot_routing_provider_id.as_str()
    } else {
        inp.slot_provider_id.as_str()
    };
    let protocol = if !inp.slot_protocol.is_empty() {
        inp.slot_protocol.as_str()
    } else {
        "openai"
    };
    let same_model = inp.source_model.as_deref() == Some(inp.slot_model.as_str());
    let rewrites_messages =
        inp.is_gemini || inp.gateway_honors_cache_knowledge || inp.gateway_honors_cache_wire;
    let reuse_admission = inp.is_body && same_model && !rewrites_messages && inp.tools_same_object;
    let responses_feature_profile = if inp.slot_protocol == "responses" {
        let p = if !inp.slot_responses_profile.is_empty() {
            inp.slot_responses_profile.as_str()
        } else {
            "compatible"
        };
        json!(p)
    } else {
        Value::Null
    };

    json!({
        "knowledge_model": knowledge_model,
        "effective_provider_id": effective_provider_id,
        "route_limit_key_parts": {
            "provider_id": effective_provider_id,
            "offering_id": inp.slot_route_offering_id,
            "deployment_id": inp.slot_route_deployment_id,
            "protocol": protocol,
            "model": inp.slot_model,
        },
        "declared_output_limit": inp.slot_max_output_tokens.max(0),
        "capture_reasoning_intent": inp.is_body && !inp.has_reasoning_intent && inp.has_explicit_thinking_controls,
        "drop_admitted_input_tokens": inp.is_body && !same_model,
        "rewrites_messages": rewrites_messages,
        "reuse_admission": reuse_admission,
        "clamp_max_tokens": if inp.is_body { inp.has_max_tokens } else { true },
        "clamp_to_context_window": inp.is_body && inp.has_max_tokens,
        "run_claude_message_passes": inp.is_body && inp.is_claude && inp.has_messages,
        "run_gemini_signature_pass": inp.is_body && inp.is_gemini && inp.has_messages,
        "responses_feature_profile": responses_feature_profile,
        "admission_logical_model": knowledge_model,
    })
}

// ── Race worker error action planner ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RaceErrorActionInput {
    #[serde(default)]
    pub settled: bool,
    #[serde(default)]
    pub error_kind: String,
    #[serde(default)]
    pub is_quota: bool,
    #[serde(default)]
    pub is_gateway: bool,
    #[serde(default)]
    pub is_shared_contention: bool,
    #[serde(default)]
    pub status_code: i64,
    #[serde(default)]
    pub retry_after_s: Option<f64>,
}

/// Decide slot release vs error recording for `dispatch_fastest._race_worker`.
pub fn policy_race_error_action(inp: &RaceErrorActionInput) -> Value {
    if inp.settled {
        return json!({"action": "none"});
    }
    if matches!(
        inp.error_kind.as_str(),
        "endpoint_unreachable" | "local_preparation" | "route_unavailable"
    ) {
        return json!({"action": "release"});
    }
    let rl = inp.error_kind == "rate_limit";
    json!({
        "action": "record_error",
        "is_rate_limit": rl,
        "is_quota_exhausted": rl && inp.is_quota,
        "is_gateway": rl && inp.is_gateway,
        "is_shared_contention": rl && inp.is_shared_contention,
        "is_account_quota": rl && inp.status_code == 402,
        "cooldown_s": if rl { inp.retry_after_s } else { None },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_top_detects_gateway_outage_and_saturation() {
        let gw = policy_plan_loop_top(&LoopTopPlanInput {
            mode: "dispatch_stream".into(),
            log_prefix: "[T]".into(),
            gateway_budget_s: 30.0,
            gateway_streak_start: Some(10.0),
            now_monotonic: 50.0,
            has_last_err: true,
            last_err_str: "502 bad gateway".into(),
            ..Default::default()
        });
        assert_eq!(gw["action"], json!("raise_gateway_outage"));

        let sat = policy_plan_loop_top(&LoopTopPlanInput {
            mode: "dispatch_chat".into(),
            log_prefix: "[T]".into(),
            saturation_budget_s: 20.0,
            saturation_start: Some(5.0),
            now_monotonic: 30.0,
            capacity_wait_cycles: 4,
            prefer_model: Some("gpt-5".into()),
            ..Default::default()
        });
        assert_eq!(sat["action"], json!("raise_saturation"));
        assert_eq!(sat["saturation"]["error_reason"], json!("saturation:25s"));
    }

    #[test]
    fn empty_pick_plans_relax_held_and_poll() {
        let rel = policy_plan_empty_pick(&EmptyPickPlanInput {
            mode: "dispatch_stream".into(),
            can_relax_avoid: true,
            ..Default::default()
        });
        assert_eq!(rel["action"], json!("relax_avoid"));

        let held = policy_plan_empty_pick(&EmptyPickPlanInput {
            mode: "dispatch_stream".into(),
            slots_exist: false,
            cycling_can_serve: true,
            has_held_routes: true,
            held_probe_delay_s: 5.0,
            ..Default::default()
        });
        assert_eq!(held["action"], json!("held_probe_wait"));
        assert_eq!(held["sleep_s"], json!(5.0));

        let poll = policy_plan_empty_pick(&EmptyPickPlanInput {
            mode: "dispatch_stream".into(),
            slots_exist: true,
            cooldown_cycles: 0,
            ..Default::default()
        });
        assert_eq!(poll["action"], json!("cooldown_poll"));
        assert_eq!(poll["notify_waiting"], json!(true));
    }

    #[test]
    fn filter_stream_only_keeps_codex_responses() {
        let res = policy_filter_stream_only_models(
            &["pre-excluded".into()],
            &[
                StreamOnlySlotInput {
                    model: "qwq-plus".into(),
                    protocol: "openai".into(),
                    oauth: String::new(),
                    stream_only: true,
                },
                StreamOnlySlotInput {
                    model: "gpt-5.3-codex".into(),
                    protocol: "responses".into(),
                    oauth: "codex".into(),
                    stream_only: true,
                },
            ],
        );
        assert_eq!(res["added_models"], json!(["qwq-plus"]));
        assert_eq!(res["excluded_models"], json!(["pre-excluded", "qwq-plus"]));
    }

    #[test]
    fn exhaustion_plans_endpoint_and_billing_stop() {
        let ep = budget_plan_exhaustion(&ExhaustionPlanInput {
            has_last_err: true,
            last_err_kind: "endpoint_unreachable".into(),
            last_err_str: "connection refused".into(),
            last_err_base_url: "http://127.0.0.1:11434".into(),
            prefer_model: Some("llama3".into()),
            capability: "text".into(),
            ..Default::default()
        });
        assert_eq!(ep["action"], json!("raise_endpoint_unreachable"));
        assert!(ep["message"].as_str().unwrap().contains("model 'llama3'"));
        assert!(ep["message"]
            .as_str()
            .unwrap()
            .contains("(last tried: http://127.0.0.1:11434)"));

        let bs = budget_plan_exhaustion(&ExhaustionPlanInput {
            has_last_err: false,
            strict_billing_stop_admission: true,
            capability: "text".into(),
            ..Default::default()
        });
        assert_eq!(bs["action"], json!("raise_no_admissible_slot"));
    }

    #[test]
    fn race_error_action_separates_release_from_rate_limit() {
        let rel = policy_race_error_action(&RaceErrorActionInput {
            settled: false,
            error_kind: "route_unavailable".into(),
            ..Default::default()
        });
        assert_eq!(rel["action"], json!("release"));

        let rl = policy_race_error_action(&RaceErrorActionInput {
            settled: false,
            error_kind: "rate_limit".into(),
            is_quota: true,
            status_code: 402,
            retry_after_s: Some(30.0),
            ..Default::default()
        });
        assert_eq!(rl["action"], json!("record_error"));
        assert_eq!(rl["is_account_quota"], json!(true));
        assert_eq!(rl["cooldown_s"], json!(30.0));
    }
}
