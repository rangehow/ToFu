//! Pure-Rust confirmed cache-break report rendering (mirrors `_report.py`).

use serde_json::{json, Map, Value};

use crate::cache_tracking::policy::{resolve_break_cause, str_list, DEFAULT_CACHE_TTL_S};
use crate::cache_tracking::wire::wire_evidence_from_usage;
use crate::crypto::py_round_f64;
use crate::rpc::RpcError;

fn split_note(cold_group: &str) -> String {
    if cold_group.is_empty() {
        String::new()
    } else {
        format!(
            " This round is on the cold side of a live same-route split ({cold_group}; see [CacheHealth]): compare what the cold and warm request groups send before attributing it upstream."
        )
    }
}

pub fn report_confirmed_break(payload: &Value) -> Value {
    let empty = Map::new();
    let call_count = payload
        .get("call_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let cache_read = payload
        .get("cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_write = payload
        .get("cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let previous_read = payload
        .get("previous_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let previous_write = payload
        .get("previous_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let usage = payload.get("usage");
    let client_changes = payload
        .get("client_changes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let prefix_mutation_break = payload
        .get("prefix_mutation_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let turn_boundary_break = payload
        .get("turn_boundary_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let previous_turn_read = payload
        .get("previous_turn_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prefix_mutated = payload
        .get("prefix_mutated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefix_culprits = str_list(payload.get("prefix_culprits"));
    let wire_proven_identical = payload
        .get("wire_proven_identical")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let namespace_switch = str_list(payload.get("namespace_switch"));
    let namespace_verified_same = payload
        .get("namespace_verified_same")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_culprits = str_list(payload.get("wire_culprits"));
    let no_reuse = payload
        .get("no_reuse")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let api_break = payload
        .get("api_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let partial_no_reuse = payload
        .get("partial_no_reuse")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let previous_prefix_tokens = payload
        .get("previous_prefix_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cold_group = payload
        .get("cold_group")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ttl_window_s = payload
        .get("ttl_window_s")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_CACHE_TTL_S);
    let round_baseline = payload.get("round_baseline").and_then(Value::as_object);

    let surface = wire_evidence_from_usage(usage);
    let tool_name_budget_bytes = surface
        .get("tool_name_budget_bytes")
        .and_then(Value::as_i64);
    let tool_name_bytes = surface.get("tool_name_bytes").and_then(Value::as_i64);
    if let (Some(budget), Some(bytes)) = (tool_name_budget_bytes, tool_name_bytes) {
        if budget > 0 && bytes > budget {
            let budget_cause = format!(
                "this request sent {bytes} bytes of tool names, over the {budget}-byte tool-name budget of its route, which does not reuse its prompt cache for such requests (see \"[ToolWire] tool-name budget ... NOT met\"): a client-side miss, not an upstream one"
            );
            let msg = format!(
                "[CacheTrack] conv={conv_id} call={call_count} ⚠ TOOL-NAME BUDGET MISS: cache_write={cache_write} cache_read={cache_read} (prev read={previous_read}, gap={elapsed:.1}s) — {bytes} tool-name bytes sent against a {budget}-byte route budget."
            );
            return json!({
                "verdict": { "tool_name_budget": budget_cause },
                "log_level": "warning",
                "log_message": msg,
            });
        }
    }

    if turn_boundary_break {
        let kind = round_baseline
            .and_then(|b| b.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("none");
        let changed_list: Vec<String> = if kind == "durable" {
            let mut items = str_list(round_baseline.and_then(|b| b.get("culprits")));
            items.extend(str_list(round_baseline.and_then(|b| b.get("routing_diff"))));
            items
        } else {
            wire_culprits.clone()
        };
        let changed_s = if !changed_list.is_empty() {
            changed_list.join(", ")
        } else if kind != "none" {
            "none observed".into()
        } else {
            "not comparable".into()
        };
        let boundary_cause = format!(
            "new-turn round-1 boundary re-bill: the previous turn left a warm ~{previous_turn_read}-token cached prefix, but this turn read back only {cache_read} (collapsed toward the static floor) — the cached prefix was not reused across the turn boundary and was re-billed uncached. Provider usage establishes the read drop, not its cause."
        );
        let msg = format!(
            "[CacheTrack] conv={conv_id} call={call_count} ⚠ TURN-BOUNDARY RE-BILL: cache_write={cache_write} cache_read={cache_read} (prev-turn read={previous_turn_read}, gap={elapsed:.1}s) — new-turn round-1 read collapsed; prefix not reused across the turn boundary. baseline={kind} changed=[{changed_s}]"
        );
        return json!({
            "verdict": {
                "turn_boundary_rebill": boundary_cause,
                "prev_read": previous_turn_read,
                "read": cache_read,
                "gap_s": py_round_f64(elapsed, 1),
            },
            "log_level": "warning",
            "log_message": msg,
        });
    }

    let cause_str = resolve_break_cause(
        client_changes,
        prefix_mutation_break,
        elapsed,
        cache_read,
        cache_write,
        prefix_mutated,
        &prefix_culprits,
        wire_proven_identical,
        &namespace_switch,
        namespace_verified_same,
        ttl_window_s,
    );

    if !namespace_switch.is_empty()
        && wire_proven_identical
        && client_changes.is_empty()
        && !prefix_mutation_break
    {
        let msg = format!(
            "[CacheTrack] conv={conv_id} call={call_count} ⚠ CACHE NAMESPACE SWITCH BREAK: cache_write={cache_write} cache_read={cache_read} (prev read={previous_read}, gap={elapsed:.1}s) — byte-identical prefix routed to a different cache namespace. Cause: {cause_str}"
        );
        return json!({
            "verdict": { "cache_namespace_switch": cause_str },
            "log_level": "warning",
            "log_message": msg,
        });
    }

    if wire_culprits.iter().any(|c| c == "<mid-out-of-window>") && client_changes.is_empty() {
        let msg = format!(
            "[CacheTrack] conv={conv_id} call={call_count} ⚠ MID-ANCHOR OUT OF WINDOW: cache_write={cache_write} cache_read={cache_read} (prev read={previous_read}, gap={elapsed:.1}s) — mid stepping-stone drifted past the ~20-block lookback; tail could not extend the prior entry → whole prefix past the mid re-billed on a byte-identical body. Cause: {cause_str}"
        );
        return json!({
            "verdict": { "cache_mid_out_of_window": cause_str },
            "log_level": "warning",
            "log_message": msg,
        });
    }

    if prefix_mutation_break && client_changes.is_empty() {
        let msg = format!(
            "[CacheTrack] conv={conv_id} call={call_count} ⚠ PREFIX MUTATION BREAK: cache_write={cache_write} cache_read={cache_read} (prev read={previous_read}, gap={elapsed:.1}s) — cached prefix bytes changed between turns. Cause: {cause_str}"
        );
        return json!({
            "verdict": { "prefix_mutation": cause_str },
            "log_level": "warning",
            "log_message": msg,
        });
    }

    let note = split_note(cold_group);
    if no_reuse && !api_break {
        let msg = format!(
            "[CacheTrack] conv={conv_id} call={call_count} ⚠ NO CACHE REUSE: cache_write={cache_write} cache_read=0 (prev prefix={previous_prefix_tokens} tokens, gap={elapsed:.1}s). Cause: {cause_str}{note}"
        );
        let verdict = if !client_changes.is_empty() {
            Value::Object(client_changes.clone())
        } else {
            json!({ "no_cache_reuse": cause_str })
        };
        return json!({
            "verdict": verdict,
            "log_level": "warning",
            "log_message": msg,
        });
    }

    if partial_no_reuse && !api_break && !no_reuse {
        let msg = format!(
            "[CacheTrack] conv={conv_id} call={call_count} ⚠ PREFIX RE-WRITTEN: cache_write={cache_write} cache_read={cache_read} of {previous_prefix_tokens} cached-prefix tokens (prev write={previous_write} read={previous_read}, gap={elapsed:.1}s) — body re-billed uncached. Cause: {cause_str}{note}"
        );
        let verdict = if !client_changes.is_empty() {
            Value::Object(client_changes.clone())
        } else {
            json!({ "no_cache_reuse": cause_str })
        };
        return json!({
            "verdict": verdict,
            "log_level": "warning",
            "log_message": msg,
        });
    }

    if !client_changes.is_empty() {
        let msg = format!(
            "[CacheBreak] conv={conv_id} call={call_count} CONFIRMED cache break: {cause_str}. cache_read: {previous_read} → {cache_read} tokens (gap={elapsed:.1}s)"
        );
        return json!({
            "verdict": Value::Object(client_changes.clone()),
            "log_level": "info",
            "log_message": msg,
        });
    }

    let msg = format!(
        "[CacheTrack] conv={conv_id} call={call_count} cache_read dropped: {previous_read} → {cache_read} (gap={elapsed:.1}s, {cause_str}){note}"
    );
    json!({
        "verdict": {
            "server_side": format!(
                "Provider-reported cache read decreased; server causality is not established. {cause_str}"
            )
        },
        "log_level": "info",
        "log_message": msg,
    })
}

pub fn dispatch_report(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.report_confirmed_break" => Ok(report_confirmed_break(payload)),
        _ => Err(RpcError::value(format!("unknown cache report op: {op}"))),
    }
}
