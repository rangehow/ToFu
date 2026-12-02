//! Coarse-grained prompt-cache round pipeline and state/persist/ROI/prefix/replay ops.
//!
//! Covers:
//! - `cache.detect_and_advance_round` (unifies `_detect.py`, `_advance.py`, `_wire.py`, `_report.py`, `_health.py`)
//! - `cache.select_scope_predecessor`, `cache.select_scope_teardown_keys`, `cache.find_stale_keys`, `cache.select_prev_turn_read` (`_state.py`)
//! - `cache.persist_validate_and_mutate` (`_persist.py`)
//! - `cache.apply_rewrite_notice`, `cache.session_stats`, `cache.build_pending_l2_roi` (`_roi.py`)
//! - `cache.compute_prefix_boundary`, `cache.format_diagnostics` (`_prefix.py`)
//! - `cache.load_probe_dump_rounds` (`replay.py`)

use std::cmp::Ordering;
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::cache_tracking::detect::{
    build_l2_roi_event, build_round_record, comparable_durable_baseline, durable_cache_baseline,
    enrich_verdict_reasons, evaluate_break_gates, prefix_mutation_content_fingerprints,
    region_hash_changed, unconfirmed_round_record, validated_wire_region_hash,
    TASK_RESULT_CACHE_BASELINE_MAXIMUM_BYTES, TASK_RESULT_CACHE_FACT_MAXIMUM,
};
use crate::cache_tracking::hashing::{
    diff_prefix_fields, diff_tool_hashes, first_changed_prefix_index, hash_prefix_fields,
    hash_system_prompt, hash_tools, hash_tools_per_tool, is_current_prefix_field_snapshot,
};
use crate::cache_tracking::health::{monitor_cold_group, monitor_observe};
use crate::cache_tracking::policy::{value_to_py_str, EDITABLE_TAIL_COUNT};
use crate::cache_tracking::report::report_confirmed_break;
use crate::cache_tracking::wire::{
    compare_durable_baseline, compare_wire_evidence, detect_namespace_switch,
    wire_evidence_from_usage,
};
use crate::crypto::{py_json_dumps, py_round_f64, py_round_i64};
use crate::rpc::RpcError;

const COLD_ROUND_TOKEN_FLOOR: i64 = 1000;
const COLD_STREAK_GUARD_OPEN: i64 = 3;
const DEFAULT_HWM_TTL_S: f64 = 30.0;

const HWM_KEY: &str = "cachePrefixHWM";
const LAST_TURN_READ_KEY: &str = "lastTurnCacheRead";
const CACHE_BASELINE_KEY: &str = "cacheBaseline";

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_int_coerce(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn strict_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn validate_positive_user_id(v: Option<&Value>) -> Result<i64, RpcError> {
    match v {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i >= 1 {
                    return Ok(i);
                }
            }
            Err(RpcError::value("user_id must be a positive integer"))
        }
        _ => Err(RpcError::value("user_id must be a positive integer")),
    }
}

/// Fallback raw usage normalizer matching `lib/cost.py` default aliases.
pub fn normalize_usage_counts(usage: Option<&Value>) -> (i64, i64, i64) {
    let Some(Value::Object(u)) = usage else {
        return (0, 0, 0);
    };
    if u.is_empty() {
        return (0, 0, 0);
    }
    let pick = |aliases: &[&str]| -> i64 {
        for key in aliases {
            if let Some(v) = u.get(*key) {
                if py_truthy(v) {
                    return py_int_coerce(v).unwrap_or(0);
                }
            }
        }
        0
    };
    let input = pick(&["prompt_tokens", "input_tokens"]);
    let cache_write = pick(&["cache_write_tokens", "cache_creation_input_tokens"]);
    let mut cache_read = pick(&[
        "cache_read_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ]);
    if cache_read == 0 {
        if let Some(Value::Object(details)) = u.get("prompt_tokens_details") {
            if let Some(v) = details.get("cached_tokens") {
                if py_truthy(v) {
                    cache_read = py_int_coerce(v).unwrap_or(0);
                }
            }
        }
    }
    (input, cache_read, cache_write)
}

/// Fallback `split_input_tokens(usage)` matching `lib/cost.py`.
pub fn split_input_tokens_raw(usage: Option<&Value>) -> (i64, i64) {
    let (inp, cr, cw) = normalize_usage_counts(usage);
    if cw == 0 && cr == 0 {
        return (inp, inp);
    }
    let Some(Value::Object(u)) = usage else {
        return (inp, inp);
    };
    let is_anthropic = {
        if u.get("cache_read_input_tokens")
            .is_some_and(|v| !v.is_null())
            || u.get("cache_creation_input_tokens")
                .is_some_and(|v| !v.is_null())
        {
            true
        } else if u.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
            let cr_primary = u
                .get("cache_read_tokens")
                .and_then(py_int_coerce)
                .unwrap_or(0);
            let cached = if cr_primary != 0 { cr_primary } else { cr };
            let written = u
                .get("cache_write_tokens")
                .and_then(py_int_coerce)
                .unwrap_or(0);
            let prompt = u.get("prompt_tokens").and_then(py_int_coerce).unwrap_or(0);
            cached.saturating_add(written) > prompt
        } else {
            u.get("input_tokens").is_some_and(|v| !v.is_null())
        }
    };
    if is_anthropic {
        let residual = match u.get("input_tokens") {
            Some(v) if !v.is_null() => {
                if !py_truthy(v) {
                    0
                } else {
                    py_int_coerce(v).unwrap_or(inp)
                }
            }
            _ => inp,
        };
        (residual, residual + cw + cr)
    } else {
        let uncached = (inp - cw - cr).max(0);
        let total = if inp == 0 { cw + cr } else { inp };
        (uncached, total)
    }
}

fn push_tagged_logs(dest: &mut Vec<Value>, src: Option<&Value>, logger_name: &str) {
    if let Some(Value::Array(arr)) = src {
        for item in arr {
            if let Some(obj) = item.as_object() {
                let mut entry = obj.clone();
                entry
                    .entry("logger".to_string())
                    .or_insert_with(|| Value::String(logger_name.to_string()));
                dest.push(Value::Object(entry));
            }
        }
    }
}

fn push_log(dest: &mut Vec<Value>, logger_name: &str, level: &str, message: String) {
    dest.push(json!({
        "logger": logger_name,
        "level": level,
        "message": message,
    }));
}

fn baseline_fits_map(baseline: &Map<String, Value>) -> bool {
    let encoded = py_json_dumps(&Value::Object(baseline.clone()), true, true, true);
    encoded.len() <= TASK_RESULT_CACHE_BASELINE_MAXIMUM_BYTES
}

/// Coarse-grained single-IPC cache round detection, advancement, record building, and monitor update.
pub fn detect_and_advance_round(payload: &Value) -> Result<Value, RpcError> {
    let empty_map = Map::new();
    let prev = payload
        .get("prev")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tools = payload.get("tools");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let usage = payload.get("usage").filter(|v| !v.is_null());
    let responses_usage = payload.get("responses_usage").and_then(Value::as_object);
    let is_responses = payload
        .get("is_responses")
        .and_then(Value::as_bool)
        .unwrap_or(responses_usage.is_some());
    let observed_read = payload.get("observed_read").and_then(Value::as_i64);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let durable = payload
        .get("durable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let is_turn_start = payload
        .get("is_turn_start")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cross_turn_prev_read = payload
        .get("cross_turn_prev_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let scope = payload.get("scope").and_then(Value::as_object);
    let sibling_latest_update_time = payload
        .get("sibling_latest_update_time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let overrides = payload.get("override_hashes").and_then(Value::as_object);
    let is_claude = payload
        .get("is_claude")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| model.to_ascii_lowercase().contains("claude"));

    let mut logs: Vec<Value> = Vec::new();

    // 1. Wire evidence from usage
    let wire_ev = wire_evidence_from_usage(usage);
    let wire_ev_obj = wire_ev.as_object().unwrap_or(&empty_map);

    // 2. Client-change evidence (_detect_client_changes)
    let prev_call_count = prev.get("call_count").and_then(Value::as_i64).unwrap_or(0);
    let prev_system_hash = prev
        .get("system_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prev_tools_hash = prev.get("tools_hash").and_then(Value::as_str).unwrap_or("");
    let prev_per_tool_hashes = prev
        .get("per_tool_hashes")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let prev_model = prev.get("model").and_then(Value::as_str).unwrap_or("");
    let prev_message_count = prev
        .get("message_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_prefix_field_count = prev
        .get("prefix_field_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_prefix_field_hashes: Vec<Value> = prev
        .get("prefix_field_hashes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prev_compaction_pending = prev
        .get("compaction_pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prev_expected_rewrite_index = prev
        .get("expected_rewrite_index")
        .and_then(py_int_coerce)
        .unwrap_or(-1);
    let prev_cache_read = prev
        .get("last_cache_read_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_cache_write = prev
        .get("last_cache_write_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_last_read_unobserved = prev
        .get("last_cache_read_unobserved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prev_last_update_time = prev
        .get("last_update_time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let system_hash = overrides
        .and_then(|o| o.get("system_hash").and_then(Value::as_str))
        .map(String::from)
        .unwrap_or_else(|| hash_system_prompt(messages));
    let message_count = messages.len() as i64;

    let current_wire_tools_hash = validated_wire_region_hash(wire_ev_obj.get("region"), "tools");
    let previous_wire_tools_hash = validated_wire_region_hash(prev.get("wire_region"), "tools");
    let wire_tools_comparable =
        !current_wire_tools_hash.is_empty() && !previous_wire_tools_hash.is_empty();
    let wire_tools_changed =
        wire_tools_comparable && current_wire_tools_hash != previous_wire_tools_hash;

    let (tools_hash, per_tool_hashes) =
        if prev_call_count == 0 || !wire_tools_comparable || wire_tools_changed {
            let th = overrides
                .and_then(|o| o.get("tools_hash").and_then(Value::as_str))
                .map(String::from)
                .unwrap_or_else(|| hash_tools(tools));
            let pth = overrides
                .and_then(|o| o.get("per_tool_hashes").and_then(Value::as_object))
                .cloned()
                .unwrap_or_else(|| hash_tools_per_tool(tools));
            (th, pth)
        } else {
            (prev_tools_hash.to_string(), prev_per_tool_hashes.clone())
        };

    let previous_prefix_count = if prev_call_count > 0 {
        prev_prefix_field_count.max(0) as usize
    } else {
        0
    };
    let new_prefix_count = (messages.len()).saturating_sub(EDITABLE_TAIL_COUNT);
    let hash_count = previous_prefix_count.max(new_prefix_count);

    let all_prefix_hashes: Vec<Value> = if let Some(ov_all) = overrides
        .and_then(|o| o.get("all_prefix_hashes"))
        .and_then(Value::as_array)
    {
        ov_all.clone()
    } else {
        hash_prefix_fields(messages, hash_count)
            .into_iter()
            .map(|row| json!(row))
            .collect()
    };

    let current_previous_range: Vec<Value> = if previous_prefix_count == hash_count {
        all_prefix_hashes.clone()
    } else {
        all_prefix_hashes
            .iter()
            .take(previous_prefix_count)
            .cloned()
            .collect()
    };
    let prefix_field_hashes: Vec<Value> = if new_prefix_count == hash_count {
        all_prefix_hashes
    } else {
        all_prefix_hashes
            .iter()
            .take(new_prefix_count)
            .cloned()
            .collect()
    };

    let mut client_changes = Map::new();
    let mut prefix_mutated = false;
    let mut prefix_culprits: Vec<String> = Vec::new();
    let mut api_first_changed: i64 = -1;

    if prev_call_count > 0 {
        api_first_changed = overrides
            .and_then(|o| o.get("first_changed_prefix_index").and_then(Value::as_i64))
            .unwrap_or_else(|| {
                first_changed_prefix_index(&prev_prefix_field_hashes, &current_previous_range)
            });
        if system_hash != prev_system_hash {
            client_changes.insert("system_prompt".into(), Value::String("changed".into()));
        }
        if tools_hash != prev_tools_hash {
            let tool_diffs = overrides
                .and_then(|o| o.get("tool_diffs").and_then(Value::as_array))
                .map(|a| a.iter().map(value_to_py_str).collect::<Vec<_>>())
                .unwrap_or_else(|| diff_tool_hashes(&prev_per_tool_hashes, &per_tool_hashes));
            let desc = if !tool_diffs.is_empty() {
                format!("changed: [{}]", tool_diffs.join(", "))
            } else {
                "changed (ordering or meta)".into()
            };
            client_changes.insert("tools".into(), Value::String(desc));
        }
        if model != prev_model {
            client_changes.insert(
                "model".into(),
                Value::String(format!("{prev_model} → {model}")),
            );
        }
        if message_count < prev_message_count {
            client_changes.insert(
                "message_count".into(),
                Value::String(format!(
                    "{prev_message_count} → {message_count} (compacted)"
                )),
            );
        }
        if previous_prefix_count > 0
            && !prev_prefix_field_hashes.is_empty()
            && is_current_prefix_field_snapshot(&prev_prefix_field_hashes)
            && current_previous_range != prev_prefix_field_hashes
            && !prev_compaction_pending
        {
            prefix_mutated = true;
            prefix_culprits = overrides
                .and_then(|o| o.get("prefix_culprits").and_then(Value::as_array))
                .map(|a| a.iter().map(value_to_py_str).collect::<Vec<_>>())
                .unwrap_or_else(|| {
                    diff_prefix_fields(&prev_prefix_field_hashes, &current_previous_range, 6)
                });
            if prev_expected_rewrite_index >= 0 && api_first_changed >= prev_expected_rewrite_index
            {
                push_log(
                    &mut logs,
                    "detect",
                    "debug",
                    format!(
                        "[CacheTrack] conv={conv_id} call={} expected prefix rewrite at api-form index {api_first_changed} (intended {prev_expected_rewrite_index})",
                        prev_call_count + 1
                    ),
                );
            } else {
                let changed_s = if prefix_culprits.is_empty() {
                    "?".to_string()
                } else {
                    prefix_culprits.join(", ")
                };
                let fp = prefix_mutation_content_fingerprints(messages, &prefix_culprits, 3);
                push_log(
                    &mut logs,
                    "detect",
                    "warning",
                    format!(
                        "[CacheTrack] conv={conv_id} call={} ⚠ PREFIX MUTATION DETECTED: messages[0:{previous_prefix_count}] content hash changed without compaction. This will cause a cache miss. changed=[{changed_s}]{fp}",
                        prev_call_count + 1
                    ),
                );
            }
        }
    }

    // 3. Metering for comparison (_metering_for_comparison)
    let split_input_pair: Option<(i64, i64)> = payload
        .get("split_input")
        .and_then(Value::as_array)
        .and_then(|a| {
            if a.len() == 2 {
                Some((a[0].as_i64()?, a[1].as_i64()?))
            } else {
                None
            }
        });
    let (input_tokens, cache_read, cache_write) = if let Some(ru) = responses_usage {
        (
            ru.get("input_tokens").and_then(Value::as_i64),
            observed_read,
            ru.get("cache_write").and_then(Value::as_i64).unwrap_or(0),
        )
    } else if let Some(norm) = payload.get("normalized_usage").and_then(Value::as_object) {
        (
            None,
            Some(norm.get("cache_read").and_then(Value::as_i64).unwrap_or(0)),
            norm.get("cache_write").and_then(Value::as_i64).unwrap_or(0),
        )
    } else {
        let (_, cr, cw) = normalize_usage_counts(usage);
        (None, Some(cr), cw)
    };
    let comparable_read =
        if prev_last_read_unobserved || (responses_usage.is_some() && prev_call_count == 0) {
            None
        } else {
            cache_read
        };

    // 4. Round baseline (_round_baseline + _cache_observation_elapsed)
    let scope_rounds_seen = scope
        .and_then(|s| s.get("rounds_seen").and_then(Value::as_i64))
        .unwrap_or(0);
    let durable_baseline = if scope.is_some() && prev_call_count == 0 && scope_rounds_seen == 0 {
        scope
            .and_then(|s| s.get("durable_baseline"))
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
    } else {
        None
    };

    let elapsed = if prev_last_update_time != 0.0 {
        now - prev_last_update_time
    } else {
        let mut latest_sib = durable_baseline
            .and_then(|d| d.get("updated_at").and_then(Value::as_f64))
            .unwrap_or(0.0);
        if scope.is_none() && sibling_latest_update_time > latest_sib {
            latest_sib = sibling_latest_update_time;
        }
        if latest_sib != 0.0 {
            now - latest_sib
        } else {
            0.0
        }
    };

    let (baseline_kind, baseline_culprits, baseline_routing_diff): (
        &str,
        Vec<String>,
        Vec<String>,
    ) = if let Some(db) = durable_baseline {
        let cmp = compare_durable_baseline(&json!({
            "baseline": Value::Object(db.clone()),
            "evidence": wire_ev,
            "conv_id": conv_id,
            "model": model,
            "cache_read": comparable_read,
        }));
        push_tagged_logs(&mut logs, cmp.get("logs"), "wire");
        let c = cmp
            .get("culprits")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(value_to_py_str).collect())
            .unwrap_or_default();
        let r = cmp
            .get("routing_diff")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(value_to_py_str).collect())
            .unwrap_or_default();
        ("durable", c, r)
    } else {
        (
            if prev_call_count > 0 { "live" } else { "none" },
            Vec::new(),
            Vec::new(),
        )
    };

    // 5. Compaction flags & pending L2 ROI
    let was_compaction = prev_compaction_pending;
    let mut next_compaction_pending = prev_compaction_pending;
    let mut next_expected_rewrite_index = prev_expected_rewrite_index;
    if prev_compaction_pending {
        next_compaction_pending = false;
        if let Some(cr) = comparable_read {
            if cr < prev_cache_read {
                let cr_disp = cache_read.unwrap_or(0);
                push_log(
                    &mut logs,
                    "detect",
                    "debug",
                    format!(
                        "[CacheTrack] conv={conv_id} Expected cache drop after compaction: {prev_cache_read} → {cr_disp} tokens"
                    ),
                );
            }
        }
    }
    if prev_expected_rewrite_index >= 0 {
        next_expected_rewrite_index = -1;
    }
    let expected_covers =
        prev_expected_rewrite_index >= 0 && api_first_changed >= prev_expected_rewrite_index;

    let mut l2_roi_event: Value = Value::Null;
    let prev_pending_roi = prev.get("pending_l2_roi").and_then(Value::as_object);
    let next_pending_l2_roi: Value = Value::Null;
    if let Some(roi) = prev_pending_roi {
        let mut uncached_next: Option<i64> = None;
        let mut input_next: Option<i64> = None;
        let roi_cache_write: Option<i64>;
        if let Some(ru) = responses_usage {
            input_next = ru.get("input_tokens").and_then(Value::as_i64);
            roi_cache_write = ru.get("cache_write").and_then(Value::as_i64);
            if let (Some(inp), Some(cr)) = (input_next, cache_read) {
                uncached_next = Some(inp - cr);
            }
        } else if usage.is_some_and(py_truthy) {
            let (unc, tot) = split_input_pair.unwrap_or_else(|| split_input_tokens_raw(usage));
            uncached_next = Some(unc);
            input_next = Some(tot);
            roi_cache_write = Some(cache_write);
        } else {
            roi_cache_write = Some(cache_write);
        }
        l2_roi_event = build_l2_roi_event(&json!({
            "conv_id": conv_id,
            "roi": Value::Object(roi.clone()),
            "user_id": user_id,
            "cache_write_rebilled": roi_cache_write,
            "following_round": true,
            "cache_read_next": cache_read,
            "cache_uncached_next": uncached_next,
            "input_next": input_next,
            "turn_boundary": prev_call_count == 0,
            "model": model,
            "now": now,
        }));
    }

    // 6. Wire comparison + namespace switch + region verification
    let wire_cmp = compare_wire_evidence(&json!({
        "prev": {
            "call_count": prev_call_count,
            "message_count": prev_message_count,
            "last_cache_read_tokens": prev_cache_read,
            "last_cache_write_tokens": prev_cache_write,
            "wire_fp": prev.get("wire_fp").cloned().unwrap_or(Value::Null),
            "wire_system": prev.get("wire_system").cloned().unwrap_or(Value::Null),
            "wire_markers": prev.get("wire_markers").cloned().unwrap_or(Value::Null),
            "wire_bytes": prev.get("wire_bytes").cloned().unwrap_or(Value::Null),
            "wire_field_bytes": prev.get("wire_field_bytes").cloned().unwrap_or(Value::Null),
            "wire_region": prev.get("wire_region").cloned().unwrap_or(Value::Null),
            "wire_controls": prev.get("wire_controls").cloned().unwrap_or(Value::Null),
        },
        "evidence": wire_ev,
        "conv_id": conv_id,
        "was_compaction": was_compaction,
        "expected_covers": expected_covers,
        "expected_rewrite_index": prev_expected_rewrite_index,
        "api_first_changed": api_first_changed,
        "client_changes": Value::Object(client_changes.clone()),
        "message_count": message_count,
        "cache_read": comparable_read,
    }));
    push_tagged_logs(&mut logs, wire_cmp.get("logs"), "wire");

    let wire_available = wire_ev_obj.get("fingerprint").is_some_and(|v| !v.is_null());
    let wire_comparable = wire_cmp
        .get("comparable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_bytes_comparable = wire_cmp
        .get("bytes_comparable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_prefix_changed = wire_cmp
        .get("prefix_changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_culprits: Vec<String> = wire_cmp
        .get("culprits")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(value_to_py_str).collect())
        .unwrap_or_default();
    let wire_first_changed_idx = wire_cmp
        .get("first_changed_index")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let wire_mutation_inside = wire_cmp
        .get("mutation_inside_prior_prefix")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_advertised_rewrite = wire_cmp
        .get("advertised_rewrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_ttl_window_s = wire_cmp
        .get("ttl_window_s")
        .and_then(Value::as_i64)
        .unwrap_or(300);

    let ns_res = detect_namespace_switch(&json!({
        "current_routing": wire_ev_obj.get("routing").cloned().unwrap_or(Value::Null),
        "previous_routing": prev.get("wire_routing").cloned().unwrap_or(Value::Null),
        "previous_call_count": prev_call_count,
        "was_compaction": was_compaction,
        "conv_id": conv_id,
    }));
    push_tagged_logs(&mut logs, ns_res.get("logs"), "wire");
    let ns_switch: Vec<String> = ns_res
        .get("namespace_switch")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(value_to_py_str).collect())
        .unwrap_or_default();
    let ns_verified_same = ns_res
        .get("namespace_verified_same")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let wire_tools_verified =
        region_hash_changed(prev.get("wire_region"), wire_ev_obj.get("region"), "tools");
    let wire_system_verified =
        region_hash_changed(prev.get("wire_region"), wire_ev_obj.get("region"), "system");

    // 7. Evaluate break gates
    let gates = evaluate_break_gates(&json!({
        "call_count": prev_call_count,
        "was_compaction": was_compaction,
        "expected_covers": expected_covers,
        "expected_rewrite_index": prev_expected_rewrite_index,
        "prev_cache_read": prev_cache_read,
        "prev_cache_write": prev_cache_write,
        "cache_write": cache_write,
        "comparable_read": comparable_read,
        "is_turn_start": is_turn_start,
        "cross_turn_prev_read": cross_turn_prev_read,
        "wire_available": wire_available,
        "wire_comparable": wire_comparable,
        "wire_bytes_comparable": wire_bytes_comparable,
        "wire_prefix_changed": wire_prefix_changed,
        "client_prefix_mutated": prefix_mutated,
        "first_changed_idx": wire_first_changed_idx,
        "mutation_inside_prior_prefix": wire_mutation_inside,
    }));
    let confirmed = gates
        .get("confirmed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let api_break = gates
        .get("api_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_reuse = gates
        .get("no_reuse")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let partial_no_reuse = gates
        .get("partial_no_reuse")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let turn_boundary_break = gates
        .get("turn_boundary_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let gates_prefix_mutated = gates
        .get("prefix_mutated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_proven_identical = gates
        .get("wire_proven_identical")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let read_collapsed = gates
        .get("read_collapsed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefix_mutation_break = gates
        .get("prefix_mutation_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prev_prefix_tokens = gates
        .get("prev_prefix_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    // 8. Advance cache observation (_advance.py)
    let scope_increment_rounds =
        scope.is_some() && (observed_read.is_some() || cache_read.is_none());
    let next_call_count = prev_call_count + 1;
    let next_prefix_field_count = (message_count - EDITABLE_TAIL_COUNT as i64).max(0);
    let next_last_cache_read_tokens = observed_read.unwrap_or(prev_cache_read);
    let next_last_cache_read_unobserved = cache_read.is_none();
    let prev_cold_streak = prev.get("cold_streak").and_then(Value::as_i64).unwrap_or(0);
    let next_cold_streak = if cache_read.unwrap_or(0) > COLD_ROUND_TOKEN_FLOOR
        || cache_write > COLD_ROUND_TOKEN_FLOOR
    {
        0
    } else if usage.is_some_and(py_truthy)
        && cache_read.is_some()
        && prev_cold_streak < COLD_STREAK_GUARD_OPEN
    {
        prev_cold_streak + 1
    } else {
        prev_cold_streak
    };

    let prev_first_call_time = prev
        .get("first_call_time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let next_first_call_time = if prev_first_call_time == 0.0 {
        now
    } else {
        prev_first_call_time
    };
    let next_total_cache_write = prev
        .get("total_cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + cache_write;
    let prev_total_cache_read = prev
        .get("total_cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_total_input_tokens = prev
        .get("total_input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let (next_total_cache_read, next_total_input_tokens) = if let Some(cr) = cache_read {
        let inp = input_tokens.unwrap_or_else(|| {
            split_input_pair
                .map(|(_, tot)| tot)
                .unwrap_or_else(|| split_input_tokens_raw(usage).1)
        });
        (prev_total_cache_read + cr, prev_total_input_tokens + inp)
    } else {
        (prev_total_cache_read, prev_total_input_tokens)
    };
    let prev_total_breaks = prev
        .get("total_breaks")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let next_total_breaks = if confirmed {
        prev_total_breaks + 1
    } else {
        prev_total_breaks
    };

    let mut state_updates = Map::new();
    state_updates.insert("system_hash".into(), Value::String(system_hash));
    state_updates.insert("tools_hash".into(), Value::String(tools_hash));
    state_updates.insert("per_tool_hashes".into(), Value::Object(per_tool_hashes));
    state_updates.insert("prefix_field_count".into(), json!(next_prefix_field_count));
    state_updates.insert(
        "prefix_field_hashes".into(),
        Value::Array(prefix_field_hashes),
    );
    if wire_available {
        state_updates.insert(
            "wire_fp".into(),
            wire_ev_obj
                .get("fingerprint")
                .cloned()
                .unwrap_or(Value::Null),
        );
        state_updates.insert(
            "wire_static".into(),
            wire_ev_obj
                .get("static_prefix")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        state_updates.insert(
            "wire_system".into(),
            wire_ev_obj.get("system").cloned().unwrap_or(Value::Null),
        );
        state_updates.insert(
            "wire_markers".into(),
            wire_ev_obj.get("markers").cloned().unwrap_or(Value::Null),
        );
        state_updates.insert(
            "wire_bytes".into(),
            wire_ev_obj
                .get("message_bytes")
                .cloned()
                .unwrap_or(Value::Null),
        );
        state_updates.insert(
            "wire_field_bytes".into(),
            wire_ev_obj
                .get("field_bytes")
                .cloned()
                .unwrap_or(Value::Null),
        );
        state_updates.insert(
            "wire_region".into(),
            wire_ev_obj.get("region").cloned().unwrap_or(Value::Null),
        );
        state_updates.insert(
            "wire_controls".into(),
            wire_ev_obj.get("controls").cloned().unwrap_or(Value::Null),
        );
    } else {
        for key in [
            "wire_fp",
            "wire_static",
            "wire_system",
            "wire_markers",
            "wire_bytes",
            "wire_field_bytes",
            "wire_region",
            "wire_controls",
        ] {
            if let Some(v) = prev.get(key) {
                state_updates.insert(key.into(), v.clone());
            }
        }
    }
    if let Some(routing) = wire_ev_obj.get("routing").filter(|v| !v.is_null()) {
        state_updates.insert("wire_routing".into(), routing.clone());
    } else if let Some(v) = prev.get("wire_routing") {
        state_updates.insert("wire_routing".into(), v.clone());
    }
    state_updates.insert("model".into(), Value::String(model.to_string()));
    state_updates.insert("message_count".into(), json!(message_count));
    state_updates.insert(
        "last_cache_read_unobserved".into(),
        Value::Bool(next_last_cache_read_unobserved),
    );
    state_updates.insert(
        "last_cache_read_tokens".into(),
        json!(next_last_cache_read_tokens),
    );
    state_updates.insert("last_cache_write_tokens".into(), json!(cache_write));
    state_updates.insert("last_update_time".into(), json!(now));
    state_updates.insert("call_count".into(), json!(next_call_count));
    state_updates.insert("cold_streak".into(), json!(next_cold_streak));
    state_updates.insert(
        "compaction_pending".into(),
        Value::Bool(next_compaction_pending),
    );
    state_updates.insert(
        "expected_rewrite_index".into(),
        json!(next_expected_rewrite_index),
    );
    state_updates.insert("pending_l2_roi".into(), next_pending_l2_roi);
    state_updates.insert("first_call_time".into(), json!(next_first_call_time));
    state_updates.insert("total_cache_write".into(), json!(next_total_cache_write));
    state_updates.insert("total_cache_read".into(), json!(next_total_cache_read));
    state_updates.insert("total_input_tokens".into(), json!(next_total_input_tokens));
    state_updates.insert("total_breaks".into(), json!(next_total_breaks));

    // Durable checkpoint staging decisions
    let stage_hwm: Option<i64> =
        if durable && (cache_read.unwrap_or(0) > 1000 || cache_write > 1000) && message_count > 0 {
            Some(message_count)
        } else {
            None
        };
    let stage_last_read: Option<i64> = if durable { observed_read } else { None };
    let stage_baseline: Value = if stage_last_read.is_some() {
        durable_cache_baseline(&json!({ "state": Value::Object(state_updates.clone()) }))
    } else {
        Value::Null
    };

    // 9. Round record context & monitor cold_group
    let lane = match scope {
        None => "unscoped",
        Some(s) if s.get("lane").and_then(Value::as_str) == Some("conversation") => "conversation",
        Some(_) => "isolated",
    };
    let tool_count = tools.and_then(Value::as_array).map(|a| a.len() as i64);
    let monitor_state_in = payload.get("monitor_state").filter(|v| v.is_object());
    let monitor_now = payload
        .get("monitor_now")
        .and_then(Value::as_f64)
        .unwrap_or(now);
    let monitor_window_s = payload
        .get("monitor_window_s")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let monitor_min_rounds = payload
        .get("monitor_min_rounds")
        .and_then(Value::as_i64)
        .unwrap_or(20);
    let monitor_divergence_ratio = payload
        .get("monitor_divergence_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(0.5);

    let cold_group = if let Some(cg_override) = payload.get("cold_group").and_then(Value::as_str) {
        cg_override.to_string()
    } else if let Some(ms) = monitor_state_in {
        monitor_cold_group(&json!({
            "rec": {
                "call": next_call_count,
                "model": model,
                "lane": lane,
                "tools": tool_count,
                "wire_tool_name_bytes": wire_ev_obj.get("tool_name_bytes").cloned().unwrap_or(Value::Null),
            },
            "state": ms,
            "now": monitor_now,
            "window_s": monitor_window_s,
        }))?
    } else {
        String::new()
    };

    let usage_obj = usage.and_then(Value::as_object);
    let peer = usage_obj
        .and_then(|u| u.get("_network_route"))
        .and_then(Value::as_object)
        .and_then(|nr| nr.get("peer"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let request_identity = usage_obj
        .and_then(|u| u.get("_request_identity"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let trace_id = usage_obj
        .and_then(|u| u.get("trace_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let affinity_full = wire_ev_obj
        .get("routing")
        .and_then(Value::as_object)
        .and_then(|r| r.get("affinity"))
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let affinity = affinity_full.split('@').next().unwrap_or("").to_string();
    let exchange = payload.get("exchange").cloned().unwrap_or(Value::Null);

    let active_prefix_culprits = if wire_available {
        &wire_culprits
    } else {
        &prefix_culprits
    };
    let ttl_flip = wire_culprits.iter().any(|c| c == "<ttl-flip>");
    let breakpoint_lost = wire_culprits.iter().any(|c| c == "<breakpoint-lost>");

    let record_ns_switch = if !ns_switch.is_empty() {
        ns_switch.clone()
    } else {
        baseline_routing_diff.clone()
    };
    let mut record_culprits = wire_culprits.clone();
    for c in &baseline_culprits {
        if !record_culprits.contains(c) {
            record_culprits.push(c.clone());
        }
    }

    // 10. Verdict + round record
    let (raw_verdict_opt, record_as_verdict): (Option<Value>, Value) = if confirmed {
        let rep = report_confirmed_break(&json!({
            "call_count": next_call_count,
            "conv_id": conv_id,
            "cache_read": cache_read.unwrap_or(0),
            "cache_write": cache_write,
            "previous_read": prev_cache_read,
            "previous_write": prev_cache_write,
            "elapsed": elapsed,
            "ttl_window_s": wire_ttl_window_s,
            "usage": usage.cloned().unwrap_or(Value::Null),
            "client_changes": Value::Object(client_changes.clone()),
            "prefix_mutation_break": prefix_mutation_break,
            "turn_boundary_break": turn_boundary_break,
            "previous_turn_read": cross_turn_prev_read,
            "prefix_mutated": gates_prefix_mutated,
            "prefix_culprits": active_prefix_culprits,
            "wire_proven_identical": wire_proven_identical,
            "namespace_switch": ns_switch,
            "namespace_verified_same": ns_verified_same,
            "wire_culprits": wire_culprits,
            "no_reuse": no_reuse,
            "api_break": api_break,
            "partial_no_reuse": partial_no_reuse,
            "previous_prefix_tokens": prev_prefix_tokens,
            "cold_group": cold_group,
            "round_baseline": {
                "kind": baseline_kind,
                "culprits": baseline_culprits,
                "routing_diff": baseline_routing_diff,
            },
        }));
        if let Some(msg) = rep.get("log_message").and_then(Value::as_str) {
            let level = rep
                .get("log_level")
                .and_then(Value::as_str)
                .unwrap_or("info");
            push_log(&mut logs, "report", level, msg.to_string());
        }
        let v = rep.get("verdict").cloned().unwrap_or(Value::Null);
        (Some(v.clone()), v)
    } else {
        if !client_changes.is_empty() {
            let changes_str = client_changes
                .iter()
                .map(|(k, v)| format!("{k}={}", value_to_py_str(v)))
                .collect::<Vec<_>>()
                .join(", ");
            let cr_str = cache_read
                .map(|v| v.to_string())
                .unwrap_or_else(|| "None".into());
            push_log(
                &mut logs,
                "detect",
                "debug",
                format!(
                    "[CacheTrack] conv={conv_id} call={next_call_count} client changes: {changes_str} (cache_read: {prev_cache_read} → {cr_str}, no confirmed break)"
                ),
            );
        }
        let prompt_tokens = if is_responses || cache_read.is_none() {
            0
        } else {
            split_input_pair
                .map(|(_, tot)| tot)
                .unwrap_or_else(|| split_input_tokens_raw(usage).1)
        };
        let unc = unconfirmed_round_record(&json!({
            "conv_id": conv_id,
            "call_count": next_call_count,
            "cache_read": cache_read,
            "cache_write": cache_write,
            "elapsed": elapsed,
            "was_compaction": was_compaction,
            "advertised_rewrite": wire_advertised_rewrite,
            "expected_rewrite_index": prev_expected_rewrite_index,
            "is_responses": is_responses,
            "claude": is_claude,
            "prompt_tokens": prompt_tokens,
            "markers": wire_ev_obj.get("markers").cloned().unwrap_or(Value::Null),
        }));
        if let Some(msg) = unc.get("log_message").and_then(Value::as_str) {
            let level = unc
                .get("log_level")
                .and_then(Value::as_str)
                .unwrap_or("info");
            push_log(&mut logs, "detect", level, msg.to_string());
        }
        (None, unc.get("record").cloned().unwrap_or(Value::Null))
    };

    let built_record = build_round_record(&json!({
        "conv_id": conv_id,
        "call_num": next_call_count,
        "verdict": record_as_verdict,
        "ns_switch": record_ns_switch,
        "ttl_flip": ttl_flip,
        "breakpoint_lost": breakpoint_lost,
        "body_identical": wire_proven_identical,
        "wire_available": wire_available,
        "wire_changed": wire_prefix_changed,
        "read_collapsed": read_collapsed,
        "namespace_verified": ns_verified_same,
        "cache_read": cache_read,
        "cache_write": cache_write,
        "elapsed": elapsed,
        "baseline": baseline_kind,
        "exchange": exchange,
        "responses_usage": responses_usage.map(|m| Value::Object(m.clone())).unwrap_or(Value::Null),
        "model": model,
        "lane": lane,
        "tool_count": tool_count,
        "wire_tool_count": wire_ev_obj.get("tool_count").cloned().unwrap_or(Value::Null),
        "wire_tool_name_bytes": wire_ev_obj.get("tool_name_bytes").cloned().unwrap_or(Value::Null),
        "wire_tool_name_budget_bytes": wire_ev_obj.get("tool_name_budget_bytes").cloned().unwrap_or(Value::Null),
        "cold_group": cold_group,
        "affinity": affinity,
        "peer": peer,
        "request_identity": request_identity,
        "trace_id": trace_id,
        "culprits": record_culprits,
    }));

    let round_record = built_record.get("record").cloned().unwrap_or(Value::Null);
    let round_record_json = built_record
        .get("json_line")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let next_monitor_state = if let Some(ms) = monitor_state_in {
        let obs = monitor_observe(&json!({
            "rec": round_record,
            "state": ms,
            "now": monitor_now,
            "window_s": monitor_window_s,
            "min_rounds": monitor_min_rounds,
            "divergence_ratio": monitor_divergence_ratio,
        }))?;
        if let Some(w) = obs.get("warn_message").and_then(Value::as_str) {
            push_log(&mut logs, "health", "warning", w.to_string());
        }
        if let Some(c) = obs.get("cleared_message").and_then(Value::as_str) {
            push_log(&mut logs, "health", "info", c.to_string());
        }
        obs.get("state").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let enriched_verdict = match raw_verdict_opt {
        Some(v) if v.as_object().is_some_and(|m| !m.is_empty()) => enrich_verdict_reasons(&json!({
            "verdict": v,
            "client_changes": Value::Object(client_changes),
            "prefix_mutation_break": prefix_mutation_break,
            "wire_available": wire_available,
            "wire_culprits": wire_culprits,
            "prefix_culprits": active_prefix_culprits,
            "ns_switch": ns_switch,
            "ttl_flip": ttl_flip,
            "breakpoint_lost": breakpoint_lost,
            "wire_tools_verified": wire_tools_verified,
            "wire_system_verified": wire_system_verified,
            "wire_prefix_changed": wire_prefix_changed,
            "turn_boundary_break": turn_boundary_break,
            "cross_turn_prev_read": cross_turn_prev_read,
            "prev_cache_read": prev_cache_read,
            "cache_read": cache_read.unwrap_or(0),
        })),
        Some(v) => v,
        None => Value::Null,
    };

    Ok(json!({
        "state_updates": Value::Object(state_updates),
        "verdict": enriched_verdict,
        "round_record": round_record,
        "round_record_json": round_record_json,
        "monitor_state": next_monitor_state,
        "l2_roi_event": l2_roi_event,
        "stage_hwm": stage_hwm,
        "stage_last_read": stage_last_read,
        "stage_baseline": stage_baseline,
        "logs": logs,
        "scope_increment_rounds": scope_increment_rounds,
    }))
}

/// `_state.py`: select completed predecessor & earliest active ancestor for `cache_tracking_scope`.
pub fn select_scope_predecessor(payload: &Value) -> Value {
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let lane = payload.get("lane").and_then(Value::as_str).unwrap_or("");
    let invocations = payload
        .get("invocations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut best_pred: Option<(i64, Value)> = None;
    for entry in invocations {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let e_uid = obj.get("user_id").and_then(Value::as_i64).unwrap_or(-1);
        let e_cid = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
        let e_lane = obj.get("lane").and_then(Value::as_str).unwrap_or("");
        let completed = obj
            .get("completed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_state = obj
            .get("has_state")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if e_uid == user_id && e_cid == conv_id && e_lane == lane && completed && has_state {
            let seq = obj.get("sequence").and_then(Value::as_i64).unwrap_or(0);
            if best_pred.as_ref().is_none_or(|(bs, _)| seq > *bs) {
                best_pred = Some((seq, obj.get("key").cloned().unwrap_or(Value::Null)));
            }
        }
    }

    let mut active_ancestor: Option<(i64, Value)> = None;
    if best_pred.is_none() {
        for entry in invocations {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let e_uid = obj.get("user_id").and_then(Value::as_i64).unwrap_or(-1);
            let e_cid = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let e_lane = obj.get("lane").and_then(Value::as_str).unwrap_or("");
            let completed = obj
                .get("completed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if e_uid == user_id && e_cid == conv_id && e_lane == lane && !completed {
                let seq = obj.get("sequence").and_then(Value::as_i64).unwrap_or(0);
                if active_ancestor.as_ref().is_none_or(|(bs, _)| seq < *bs) {
                    active_ancestor = Some((seq, obj.get("key").cloned().unwrap_or(Value::Null)));
                }
            }
        }
    }

    json!({
        "predecessor_key": best_pred.map(|(_, k)| k).unwrap_or(Value::Null),
        "active_ancestor_key": active_ancestor.map(|(_, k)| k).unwrap_or(Value::Null),
    })
}

/// `_state.py`: find keys to release on `cache_tracking_scope` teardown.
pub fn select_scope_teardown_keys(payload: &Value) -> Value {
    let key = payload.get("key").cloned().unwrap_or(Value::Null);
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let lane = payload.get("lane").and_then(Value::as_str).unwrap_or("");
    let rounds_seen = payload
        .get("rounds_seen")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let has_final_state = payload
        .get("has_final_state")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let isolated = payload
        .get("isolated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let invocations = payload
        .get("invocations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut release_keys: Vec<Value> = Vec::new();
    if rounds_seen != 0 {
        for entry in invocations {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let old_key = obj.get("key").cloned().unwrap_or(Value::Null);
            let completed = obj
                .get("completed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let e_uid = obj.get("user_id").and_then(Value::as_i64).unwrap_or(-1);
            let e_cid = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let e_lane = obj.get("lane").and_then(Value::as_str).unwrap_or("");
            if old_key != key && completed && e_uid == user_id && e_cid == conv_id && e_lane == lane
            {
                release_keys.push(old_key);
            }
        }
    }
    let release_self = !has_final_state || rounds_seen == 0 || isolated;
    if release_self {
        release_keys.push(key);
    }
    json!({
        "release_keys": release_keys,
        "release_self": release_self,
    })
}

/// `_state.py`: find stale cache-state keys older than `now - max_age_s`.
pub fn find_stale_keys(payload: &Value) -> Value {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let max_age_s = payload
        .get("max_age_s")
        .and_then(Value::as_f64)
        .unwrap_or(3600.0);
    let cutoff = now - max_age_s;
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut stale_keys: Vec<Value> = Vec::new();
    for item in entries {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let lut = obj
            .get("last_update_time")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if lut < cutoff {
            stale_keys.push(obj.get("key").cloned().unwrap_or(Value::Null));
        }
    }
    let remaining_count = entries.len().saturating_sub(stale_keys.len());
    json!({
        "cutoff": cutoff,
        "stale_keys": stale_keys,
        "remaining_count": remaining_count,
    })
}

/// `_state.py`: unscoped `get_prev_turn_cache_read` scan across live cache states.
pub fn select_prev_turn_read(payload: &Value) -> Value {
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut best: Option<(f64, i64)> = None;
    for item in entries {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let uid = obj.get("user_id").and_then(Value::as_i64).unwrap_or(-1);
        let cid = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
        let in_inv = obj
            .get("in_invocations")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let call_count = obj.get("call_count").and_then(Value::as_i64).unwrap_or(0);
        if uid != user_id || cid != conv_id || in_inv || call_count <= 0 {
            continue;
        }
        let lut = obj
            .get("last_update_time")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let read = obj
            .get("last_cache_read_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(bl, _)| lut > *bl) {
            best = Some((lut, read));
        }
    }
    match best {
        Some((_, read)) => json!({ "found": true, "read": read }),
        None => json!({ "found": false, "read": 0 }),
    }
}

/// `_persist.py`: validate HWM / last_turn_read / baseline, check TTL skips, and compute RMW mutations.
pub fn persist_validate_and_mutate(payload: &Value) -> Result<Value, RpcError> {
    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let ttl_s = payload
        .get("ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_HWM_TTL_S);

    match mode {
        "remember" => {
            if conv_id.is_empty() {
                return Ok(json!({ "noop": true }));
            }
            let _uid = validate_positive_user_id(payload.get("user_id"))?;
            let valid_hwm = strict_int(payload.get("cache_prefix_hwm"))
                .filter(|&v| v > 0 && v <= TASK_RESULT_CACHE_FACT_MAXIMUM);
            let valid_last_read = strict_int(payload.get("last_turn_cache_read"))
                .filter(|&v| (0..=TASK_RESULT_CACHE_FACT_MAXIMUM).contains(&v));
            if valid_hwm.is_none() && valid_last_read.is_none() {
                return Ok(json!({ "noop": true }));
            }
            let current_hwm = payload
                .get("current_hwm")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let next_hwm = valid_hwm.map(|v| v.max(current_hwm));
            let next_baseline = match payload.get("cache_baseline") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => Value::Null,
            };
            Ok(json!({
                "noop": false,
                "valid_hwm": valid_hwm.is_some(),
                "next_hwm": next_hwm,
                "valid_last_read": valid_last_read.is_some(),
                "next_last_read": valid_last_read,
                "next_baseline": next_baseline,
                "expires_at": now + ttl_s,
            }))
        }
        "read_boundary" => {
            if conv_id.is_empty() {
                return Ok(json!({ "cache_hit": true, "value": 0, "expires_at": now + ttl_s }));
            }
            let _uid = validate_positive_user_id(payload.get("user_id"))?;
            if let Some(hit) = payload.get("cached_hit").and_then(Value::as_array) {
                if hit.len() == 2 {
                    let exp = hit[1].as_f64().unwrap_or(0.0);
                    if exp > now {
                        let val = hit[0].as_i64().unwrap_or(0);
                        return Ok(json!({ "cache_hit": true, "value": val, "expires_at": exp }));
                    }
                }
            }
            let val = payload
                .get("settings")
                .and_then(Value::as_object)
                .and_then(|s| strict_int(s.get(HWM_KEY)))
                .filter(|&v| v > 0 && v <= TASK_RESULT_CACHE_FACT_MAXIMUM)
                .unwrap_or(0);
            Ok(json!({ "cache_hit": false, "value": val, "expires_at": now + ttl_s }))
        }
        "advance_boundary" => {
            let valid_boundary = if conv_id.is_empty() {
                None
            } else {
                strict_int(payload.get("boundary"))
                    .filter(|&v| v > 0 && v <= TASK_RESULT_CACHE_FACT_MAXIMUM)
            };
            let Some(boundary) = valid_boundary else {
                return Ok(json!({ "valid": false, "fast_skip": false, "mutated": false }));
            };
            let _uid = validate_positive_user_id(payload.get("user_id"))?;
            let mut fast_skip = false;
            if let Some(hit) = payload.get("cached_hit").and_then(Value::as_array) {
                if hit.len() == 2 {
                    let hv = hit[0].as_i64().unwrap_or(0);
                    let exp = hit[1].as_f64().unwrap_or(0.0);
                    if hv >= boundary && exp > now {
                        fast_skip = true;
                    }
                }
            }
            if let Some(settings) = payload.get("settings").and_then(Value::as_object) {
                let cur = strict_int(settings.get(HWM_KEY)).unwrap_or(0);
                if boundary <= cur {
                    return Ok(json!({
                        "valid": true,
                        "fast_skip": fast_skip,
                        "mutated": false,
                        "new_settings": Value::Object(settings.clone()),
                    }));
                }
                let mut next = settings.clone();
                next.insert(HWM_KEY.into(), json!(boundary));
                return Ok(json!({
                    "valid": true,
                    "fast_skip": fast_skip,
                    "mutated": true,
                    "new_settings": Value::Object(next),
                }));
            }
            Ok(json!({
                "valid": true,
                "fast_skip": fast_skip,
                "mutated": false,
            }))
        }
        "read_last_turn" => {
            if conv_id.is_empty() {
                return Ok(json!({
                    "cache_hit": true,
                    "value": 0,
                    "raw_value": null,
                    "baseline": null,
                    "expires_at": now + ttl_s,
                }));
            }
            let _uid = validate_positive_user_id(payload.get("user_id"))?;
            if let Some(hit) = payload.get("cached_hit").and_then(Value::as_array) {
                if hit.len() == 2 {
                    let exp = hit[1].as_f64().unwrap_or(0.0);
                    if exp > now {
                        let raw = hit[0].as_i64();
                        return Ok(json!({
                            "cache_hit": true,
                            "value": raw.unwrap_or(0),
                            "raw_value": raw,
                            "baseline": null,
                            "expires_at": exp,
                        }));
                    }
                }
            }
            let settings = payload.get("settings").and_then(Value::as_object);
            let raw_val = settings
                .and_then(|s| strict_int(s.get(LAST_TURN_READ_KEY)))
                .filter(|&v| (0..=TASK_RESULT_CACHE_FACT_MAXIMUM).contains(&v));
            let baseline = settings
                .and_then(|s| s.get(CACHE_BASELINE_KEY))
                .and_then(Value::as_object)
                .map(|m| Value::Object(m.clone()))
                .unwrap_or(Value::Null);
            Ok(json!({
                "cache_hit": false,
                "value": raw_val.unwrap_or(0),
                "raw_value": raw_val,
                "baseline": baseline,
                "expires_at": now + ttl_s,
            }))
        }
        "write_last_turn" => {
            let valid_read = if conv_id.is_empty() {
                None
            } else {
                strict_int(payload.get("cache_read"))
                    .filter(|&v| (0..=TASK_RESULT_CACHE_FACT_MAXIMUM).contains(&v))
            };
            let Some(cache_read) = valid_read else {
                return Ok(json!({
                    "valid": false,
                    "fast_skip": false,
                    "mutated": false,
                    "normalized_baseline": null,
                }));
            };
            let _uid = validate_positive_user_id(payload.get("user_id"))?;
            let normalized_baseline = match payload.get("cache_baseline") {
                Some(Value::Object(m)) if baseline_fits_map(m) => Value::Object(m.clone()),
                _ => Value::Null,
            };
            let mut fast_skip = false;
            if let (Some(hit), Some(bhit)) = (
                payload.get("cached_read_hit").and_then(Value::as_array),
                payload.get("cached_baseline_hit").and_then(Value::as_array),
            ) {
                if hit.len() == 2 && bhit.len() == 2 {
                    let hv = hit[0].as_i64();
                    let exp = hit[1].as_f64().unwrap_or(0.0);
                    if hv == Some(cache_read) && exp > now && bhit[0] == normalized_baseline {
                        fast_skip = true;
                    }
                }
            }
            if let Some(settings) = payload.get("settings").and_then(Value::as_object) {
                let cur = strict_int(settings.get(LAST_TURN_READ_KEY))
                    .filter(|&v| (0..=TASK_RESULT_CACHE_FACT_MAXIMUM).contains(&v));
                let cur_baseline = settings
                    .get(CACHE_BASELINE_KEY)
                    .cloned()
                    .unwrap_or(Value::Null);
                if cur == Some(cache_read) && cur_baseline == normalized_baseline {
                    return Ok(json!({
                        "valid": true,
                        "fast_skip": fast_skip,
                        "mutated": false,
                        "normalized_baseline": normalized_baseline,
                        "new_settings": Value::Object(settings.clone()),
                    }));
                }
                let mut next = settings.clone();
                next.insert(LAST_TURN_READ_KEY.into(), json!(cache_read));
                if normalized_baseline.is_null() {
                    next.remove(CACHE_BASELINE_KEY);
                } else {
                    next.insert(CACHE_BASELINE_KEY.into(), normalized_baseline.clone());
                }
                return Ok(json!({
                    "valid": true,
                    "fast_skip": fast_skip,
                    "mutated": true,
                    "normalized_baseline": normalized_baseline,
                    "new_settings": Value::Object(next),
                }));
            }
            Ok(json!({
                "valid": true,
                "fast_skip": fast_skip,
                "mutated": false,
                "normalized_baseline": normalized_baseline,
            }))
        }
        "comparable_baseline" => Ok(comparable_durable_baseline(payload.get("raw"))),
        other => Err(RpcError::value(format!("unknown persist mode: {other}"))),
    }
}

/// `_roi.py`: `_apply_rewrite_notice_locked` pure state transition.
pub fn apply_rewrite_notice(payload: &Value) -> Value {
    let compaction_pending = payload
        .get("compaction_pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prev_idx = payload
        .get("expected_rewrite_index")
        .and_then(py_int_coerce)
        .unwrap_or(-1);
    let intended = payload.get("intended_rewrite_index");

    if intended.is_none() || intended.is_some_and(Value::is_null) {
        return json!({
            "compaction_pending": true,
            "expected_rewrite_index": -1,
        });
    }
    if compaction_pending {
        return json!({
            "compaction_pending": true,
            "expected_rewrite_index": prev_idx,
        });
    }
    let Some(idx) = intended.and_then(py_int_coerce) else {
        return json!({
            "compaction_pending": false,
            "expected_rewrite_index": prev_idx,
        });
    };
    if idx < 0 {
        return json!({
            "compaction_pending": false,
            "expected_rewrite_index": prev_idx,
        });
    }
    let next_idx = if prev_idx < 0 { idx } else { prev_idx.min(idx) };
    json!({
        "compaction_pending": false,
        "expected_rewrite_index": next_idx,
    })
}

/// `_roi.py`: `get_session_cache_stats`.
pub fn session_stats(payload: &Value) -> Value {
    let Some(st) = payload.get("state").and_then(Value::as_object) else {
        return Value::Null;
    };
    let call_count = st.get("call_count").and_then(Value::as_i64).unwrap_or(0);
    if call_count == 0 {
        return Value::Null;
    }
    let total_input = st
        .get("total_input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_cache_read = st
        .get("total_cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_cache_write = st
        .get("total_cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_breaks = st.get("total_breaks").and_then(Value::as_i64).unwrap_or(0);
    let first_call_time = st
        .get("first_call_time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let last_update_time = st
        .get("last_update_time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let model = st.get("model").and_then(Value::as_str).unwrap_or("");

    let overall_hit_pct =
        py_round_i64((total_cache_read as f64) / (total_input.max(1) as f64) * 100.0);
    let session_duration_s: Value = if first_call_time != 0.0 {
        json!(py_round_f64(last_update_time - first_call_time, 1))
    } else {
        json!(0)
    };
    json!({
        "calls": call_count,
        "total_cache_read": total_cache_read,
        "total_cache_write": total_cache_write,
        "total_input_tokens": total_input,
        "overall_hit_pct": overall_hit_pct,
        "total_breaks": total_breaks,
        "session_duration_s": session_duration_s,
        "model": model,
    })
}

/// `_roi.py`: build `pending_l2_roi` record and invalidated_read.
pub fn build_pending_l2_roi(payload: &Value) -> Value {
    let tokens_before = payload
        .get("tokens_before")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let tokens_after = payload
        .get("tokens_after")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let msgs_before = payload
        .get("msgs_before")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let msgs_after = payload
        .get("msgs_after")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let call_count = payload
        .get("call_count")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let last_cache_read_tokens = payload
        .get("last_cache_read_tokens")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let cross_thread_cache_read = payload
        .get("cross_thread_cache_read")
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);

    let invalidated_read = if call_count > 0 {
        last_cache_read_tokens
    } else {
        cross_thread_cache_read.max(0)
    };
    json!({
        "invalidated_read": invalidated_read,
        "pending_l2_roi": {
            "tokens_dropped": (tokens_before - tokens_after).max(0),
            "tokens_before": tokens_before,
            "tokens_after": tokens_after,
            "msgs_before": msgs_before,
            "msgs_after": msgs_after,
            "cache_read_at_event": invalidated_read,
            "event_time": now,
        },
    })
}

/// `_prefix.py`: `get_cache_prefix_count` boundary + clamp calculation.
pub fn compute_prefix_boundary(payload: &Value) -> Value {
    let own = payload
        .get("own_message_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let has_scope = payload
        .get("has_scope")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let scope_durable_boundary = payload
        .get("scope_durable_boundary")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let persisted_boundary = payload.get("persisted_boundary").and_then(Value::as_i64);
    let allows_conversation_baseline = payload
        .get("allows_conversation_baseline")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let current_msg_count = payload.get("current_msg_count").and_then(Value::as_i64);

    let clamp = |b: i64| -> i64 {
        match current_msg_count {
            None => b,
            Some(c) => b.min(c.max(0)),
        }
    };

    if own > 0 {
        return json!({
            "boundary": clamp(own),
            "need_persisted_lookup": false,
        });
    }

    let mut best = 0i64;
    if !has_scope {
        if let Some(siblings) = payload
            .get("sibling_message_counts")
            .and_then(Value::as_array)
        {
            for v in siblings {
                let b = v.as_i64().unwrap_or(0).max(0);
                if b > best {
                    best = b;
                }
            }
        }
    }

    if has_scope {
        return json!({
            "boundary": clamp(best.max(scope_durable_boundary)),
            "need_persisted_lookup": false,
        });
    }

    if !allows_conversation_baseline {
        return json!({
            "boundary": clamp(best),
            "need_persisted_lookup": false,
        });
    }

    if let Some(p) = persisted_boundary {
        if p > best {
            best = p;
        }
        return json!({
            "boundary": clamp(best),
            "need_persisted_lookup": false,
        });
    }

    json!({
        "boundary": clamp(best),
        "need_persisted_lookup": true,
    })
}

/// `_prefix.py`: `get_cache_diagnostics`.
pub fn format_diagnostics(payload: &Value) -> Value {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let ttl_latches_active = payload
        .get("ttl_latches_active")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let states = payload
        .get("states")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut convs: Vec<(f64, Value)> = Vec::with_capacity(states.len());
    let mut total_breaks: i64 = 0;
    let mut total_reads: i64 = 0;
    let mut total_writes: i64 = 0;

    for st_v in states {
        let Some(st) = st_v.as_object() else {
            continue;
        };
        let cid = st.get("conv_id").and_then(Value::as_str).unwrap_or("");
        let cid_short: String = cid.chars().take(8).collect();
        let lut = st
            .get("last_update_time")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let age = if lut != 0.0 { now - lut } else { 0.0 };
        let age_rounded = py_round_f64(age, 1);
        let tb = st.get("total_breaks").and_then(Value::as_i64).unwrap_or(0);
        let tr = st
            .get("total_cache_read")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tw = st
            .get("total_cache_write")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        total_breaks += tb;
        total_reads += tr;
        total_writes += tw;
        convs.push((
            age_rounded,
            json!({
                "conv_id": cid_short,
                "model": st.get("model").and_then(Value::as_str).unwrap_or(""),
                "calls": st.get("call_count").and_then(Value::as_i64).unwrap_or(0),
                "last_cache_read": st.get("last_cache_read_tokens").and_then(Value::as_i64).unwrap_or(0),
                "last_cache_write": st.get("last_cache_write_tokens").and_then(Value::as_i64).unwrap_or(0),
                "total_breaks": tb,
                "age_s": if lut != 0.0 { json!(age_rounded) } else { json!(0) },
                "compaction_pending": st.get("compaction_pending").and_then(Value::as_bool).unwrap_or(false),
            }),
        ));
    }

    convs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));
    let conv_values: Vec<Value> = convs.into_iter().map(|(_, v)| v).collect();

    json!({
        "active_conversations": conv_values.len(),
        "total_breaks": total_breaks,
        "total_cache_read_tokens": total_reads,
        "total_cache_write_tokens": total_writes,
        "ttl_latches_active": ttl_latches_active,
        "conversations": conv_values,
    })
}

/// `replay.py`: `load_probe_dump_rounds` pure filesystem + JSON loader.
pub fn load_probe_dump_rounds(payload: &Value) -> Value {
    let dump_dir = payload
        .get("dump_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cache_reads: Vec<i64> = payload
        .get("cache_reads")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let cache_writes: Vec<i64> = payload
        .get("cache_writes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    let mut rounds: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let entries = match fs::read_dir(dump_dir) {
        Ok(rd) => rd,
        Err(e) => {
            warnings.push(format!(
                "[CacheReplay] cannot list dump dir {dump_dir}: {e}"
            ));
            return json!({ "rounds": rounds, "warnings": warnings });
        }
    };

    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with("round_") && name.ends_with(".json") {
                names.push(name.to_string());
            }
        }
    }
    names.sort();

    let dir_path = Path::new(dump_dir);
    for (idx, name) in names.iter().enumerate() {
        let path = dir_path.join(name);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                warnings.push(format!("[CacheReplay] skip {name}: {e}"));
                continue;
            }
        };
        let body: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                warnings.push(format!("[CacheReplay] skip {name}: {e}"));
                continue;
            }
        };
        let cr = cache_reads.get(idx).copied().unwrap_or(0);
        let cw = cache_writes.get(idx).copied().unwrap_or(0);
        let routing = body
            .as_object()
            .and_then(|o| o.get("routing"))
            .cloned()
            .unwrap_or(Value::Null);
        rounds.push(json!({
            "body": body,
            "cache_read": cr,
            "cache_write": cw,
            "routing": routing,
        }));
    }

    json!({
        "rounds": rounds,
        "warnings": warnings,
    })
}

pub fn dispatch_round_pipeline(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.detect_and_advance_round" => detect_and_advance_round(payload),
        "cache.select_scope_predecessor" => Ok(select_scope_predecessor(payload)),
        "cache.select_scope_teardown_keys" => Ok(select_scope_teardown_keys(payload)),
        "cache.find_stale_keys" => Ok(find_stale_keys(payload)),
        "cache.select_prev_turn_read" => Ok(select_prev_turn_read(payload)),
        "cache.persist_validate_and_mutate" => persist_validate_and_mutate(payload),
        "cache.apply_rewrite_notice" => Ok(apply_rewrite_notice(payload)),
        "cache.session_stats" => Ok(session_stats(payload)),
        "cache.build_pending_l2_roi" => Ok(build_pending_l2_roi(payload)),
        "cache.compute_prefix_boundary" => Ok(compute_prefix_boundary(payload)),
        "cache.format_diagnostics" => Ok(format_diagnostics(payload)),
        "cache.load_probe_dump_rounds" => Ok(load_probe_dump_rounds(payload)),
        _ => Err(RpcError::value(format!(
            "unknown cache round_pipeline op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_and_advance_round_cold_to_warm_to_break() {
        let msgs1 = json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "hi"},
            {"role": "user", "content": "next"}
        ]);
        let r1 = detect_and_advance_round(&json!({
            "prev": {},
            "messages": msgs1,
            "tools": [{"function": {"name": "read_file"}}],
            "model": "claude-sonnet-4",
            "usage": {"input_tokens": 100, "cache_creation_input_tokens": 50000, "cache_read_input_tokens": 0},
            "observed_read": 0,
            "now": 1000.0,
            "conv_id": "conv-1",
            "user_id": 1,
            "durable": true,
            "is_turn_start": true,
            "cross_turn_prev_read": 0,
            "monitor_state": {},
        }))
        .unwrap();
        assert!(r1["verdict"].is_null());
        assert_eq!(r1["state_updates"]["call_count"], 1);
        assert_eq!(r1["stage_hwm"], 4);
        assert_eq!(r1["stage_last_read"], 0);

        // Round 2: warm hit
        let mut msgs2 = msgs1.as_array().unwrap().clone();
        msgs2.push(json!({"role": "assistant", "content": "ok"}));
        let r2 = detect_and_advance_round(&json!({
            "prev": r1["state_updates"],
            "messages": msgs2,
            "tools": [{"function": {"name": "read_file"}}],
            "model": "claude-sonnet-4",
            "usage": {"input_tokens": 100, "cache_creation_input_tokens": 500, "cache_read_input_tokens": 50000},
            "observed_read": 50000,
            "now": 1010.0,
            "conv_id": "conv-1",
            "user_id": 1,
            "durable": true,
            "is_turn_start": false,
            "cross_turn_prev_read": 0,
            "monitor_state": r1["monitor_state"],
        }))
        .unwrap();
        assert!(r2["verdict"].is_null());
        assert_eq!(r2["state_updates"]["call_count"], 2);
        assert_eq!(r2["state_updates"]["total_cache_read"], 50000);

        // Round 3: confirmed break (model changed + read collapsed)
        let r3 = detect_and_advance_round(&json!({
            "prev": r2["state_updates"],
            "messages": msgs2,
            "tools": [{"function": {"name": "read_file"}}],
            "model": "claude-opus-4",
            "usage": {"input_tokens": 100, "cache_creation_input_tokens": 49000, "cache_read_input_tokens": 1000},
            "observed_read": 1000,
            "now": 1020.0,
            "conv_id": "conv-1",
            "user_id": 1,
            "durable": true,
            "is_turn_start": false,
            "cross_turn_prev_read": 0,
            "monitor_state": r2["monitor_state"],
        }))
        .unwrap();
        assert!(r3["verdict"].is_object());
        assert_eq!(
            r3["verdict"]["model"],
            json!("claude-sonnet-4 → claude-opus-4")
        );
        assert_eq!(r3["state_updates"]["total_breaks"], 1);
        assert!(r3["verdict"]["reasons"].is_array());
    }

    #[test]
    fn scope_predecessor_and_stale_keys() {
        let sel = select_scope_predecessor(&json!({
            "user_id": 1,
            "conv_id": "c1",
            "lane": "conversation",
            "invocations": [
                {"key": "k1", "user_id": 1, "conv_id": "c1", "lane": "conversation", "sequence": 1, "completed": true, "has_state": true},
                {"key": "k2", "user_id": 1, "conv_id": "c1", "lane": "conversation", "sequence": 3, "completed": true, "has_state": true},
                {"key": "k3", "user_id": 1, "conv_id": "c1", "lane": "conversation", "sequence": 4, "completed": false, "has_state": false},
            ]
        }));
        assert_eq!(sel["predecessor_key"], json!("k2"));
        assert!(sel["active_ancestor_key"].is_null());

        let stale = find_stale_keys(&json!({
            "now": 5000.0,
            "max_age_s": 3600.0,
            "entries": [
                {"key": "old", "last_update_time": 1000.0},
                {"key": "fresh", "last_update_time": 4900.0},
            ]
        }));
        assert_eq!(stale["stale_keys"], json!(["old"]));
        assert_eq!(stale["remaining_count"], json!(1));
    }

    #[test]
    fn persist_validate_and_mutate_modes() {
        let rem = persist_validate_and_mutate(&json!({
            "mode": "remember",
            "conv_id": "c1",
            "user_id": 1,
            "cache_prefix_hwm": 12,
            "current_hwm": 15,
            "last_turn_cache_read": 4000,
            "cache_baseline": {"v": 1},
            "now": 100.0,
        }))
        .unwrap();
        assert_eq!(rem["next_hwm"], json!(15));
        assert_eq!(rem["next_last_read"], json!(4000));

        let adv = persist_validate_and_mutate(&json!({
            "mode": "advance_boundary",
            "conv_id": "c1",
            "user_id": 1,
            "boundary": 20,
            "settings": {"cachePrefixHWM": 10},
            "now": 100.0,
        }))
        .unwrap();
        assert_eq!(adv["mutated"], json!(true));
        assert_eq!(adv["new_settings"]["cachePrefixHWM"], json!(20));

        let bad = persist_validate_and_mutate(&json!({
            "mode": "remember",
            "conv_id": "c1",
            "user_id": 0,
            "cache_prefix_hwm": 5,
        }));
        assert!(bad.is_err());
    }

    #[test]
    fn rewrite_notice_session_stats_and_prefix_boundary() {
        let n1 = apply_rewrite_notice(&json!({
            "compaction_pending": false,
            "expected_rewrite_index": 5,
            "intended_rewrite_index": 3,
        }));
        assert_eq!(n1["expected_rewrite_index"], json!(3));
        assert_eq!(n1["compaction_pending"], json!(false));

        let n2 = apply_rewrite_notice(&json!({
            "compaction_pending": false,
            "expected_rewrite_index": 3,
            "intended_rewrite_index": null,
        }));
        assert_eq!(n2["compaction_pending"], json!(true));
        assert_eq!(n2["expected_rewrite_index"], json!(-1));

        let stats = session_stats(&json!({
            "state": {
                "call_count": 3,
                "total_cache_read": 75000,
                "total_cache_write": 25000,
                "total_input_tokens": 100000,
                "total_breaks": 1,
                "first_call_time": 10.0,
                "last_update_time": 22.34,
                "model": "claude-sonnet-4",
            }
        }));
        assert_eq!(stats["overall_hit_pct"], json!(75));
        assert_eq!(stats["session_duration_s"], json!(12.3));

        let pb = compute_prefix_boundary(&json!({
            "own_message_count": 0,
            "sibling_message_counts": [10, 24],
            "has_scope": false,
            "persisted_boundary": 30,
            "current_msg_count": 20,
        }));
        assert_eq!(pb["boundary"], json!(20));
    }

    #[test]
    fn load_probe_dump_rounds_reads_sorted_json() {
        let dir = std::env::temp_dir().join(format!("tofu_probe_dump_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("round_0002.json"),
            r#"{"model":"m2","messages":[]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("round_0001.json"),
            r#"{"model":"m1","messages":[],"routing":{"key_hash":"k1"}}"#,
        )
        .unwrap();
        fs::write(dir.join("round_bad.json"), r#"not json"#).unwrap();
        let out = load_probe_dump_rounds(&json!({
            "dump_dir": dir.to_string_lossy(),
            "cache_reads": [100, 200],
            "cache_writes": [50, 60],
        }));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(out["rounds"].as_array().unwrap().len(), 2);
        assert_eq!(out["rounds"][0]["body"]["model"], json!("m1"));
        assert_eq!(out["rounds"][0]["cache_read"], json!(100));
        assert_eq!(out["rounds"][1]["body"]["model"], json!("m2"));
        assert_eq!(out["warnings"].as_array().unwrap().len(), 1);
    }
}
