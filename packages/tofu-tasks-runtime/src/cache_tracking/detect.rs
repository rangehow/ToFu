//! Pure-Rust cache detection helpers, round record builder, verdict enricher,
//! durable baseline validator, L2 ROI formatter, and replay aggregator.

use std::collections::BTreeMap;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::cache_tracking::policy::{
    classify_break, classify_verdict, str_list, uncached_round, value_to_py_str,
    MIN_CACHEABLE_PROMPT_TOKENS, MIN_CACHE_MISS_TOKENS, MIN_NO_REUSE_TOKENS,
};
use crate::crypto::{py_json_dumps, py_round_f64, py_round_i64};
use crate::rpc::RpcError;

pub const CACHE_BASELINE_VERSION: i64 = 1;
pub const TASK_RESULT_CACHE_FACT_MAXIMUM: i64 = 2_147_483_647;
pub const TASK_RESULT_CACHE_BASELINE_MAXIMUM_BYTES: usize = 4096;

pub fn is_hex_digest(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn validated_wire_region_hash(region: Option<&Value>, field: &str) -> String {
    let Some(Value::Object(map)) = region else {
        return String::new();
    };
    let Some(Value::String(val)) = map.get(field) else {
        return String::new();
    };
    if is_hex_digest(val, 16) {
        val.clone()
    } else {
        String::new()
    }
}

pub fn region_hash_changed(previous: Option<&Value>, current: Option<&Value>, field: &str) -> bool {
    let before = validated_wire_region_hash(previous, field);
    let after = validated_wire_region_hash(current, field);
    !before.is_empty() && !after.is_empty() && before != after
}

fn prefix_field_content_text(value: Option<&Value>) -> Option<String> {
    let v = value?;
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let mut out = String::new();
            for block in blocks {
                if let Some(bo) = block.as_object() {
                    if let Some(t) = bo.get("text") {
                        out.push_str(&value_to_py_str(t));
                    } else if let Some(c) = bo.get("content") {
                        out.push_str(&value_to_py_str(c));
                    }
                } else {
                    out.push_str(&value_to_py_str(block));
                }
            }
            Some(out)
        }
        other => Some(value_to_py_str(other)),
    }
}

fn py_single_quote_repr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn prefix_mutation_content_fingerprints(
    messages: &[Value],
    culprits: &[String],
    max_report: usize,
) -> String {
    let re = Regex::new(r"^msg\[(\d+)\]\.([A-Za-z_]+)").expect("static regex");
    let mut parts = Vec::new();
    for culprit in culprits {
        if parts.len() >= max_report {
            break;
        }
        let Some(caps) = re.captures(culprit) else {
            continue;
        };
        let Ok(index) = caps[1].parse::<usize>() else {
            continue;
        };
        let field = &caps[2];
        if index >= messages.len() {
            continue;
        }
        let val = messages[index].as_object().and_then(|m| m.get(field));
        let Some(text) = prefix_field_content_text(val) else {
            continue;
        };
        let chars: Vec<char> = text.chars().collect();
        let char_len = chars.len();
        let head: String = chars
            .iter()
            .take(40)
            .collect::<String>()
            .replace('\n', "\\n");
        let tail: String = if char_len > 40 {
            chars[char_len - 40..]
                .iter()
                .collect::<String>()
                .replace('\n', "\\n")
        } else {
            String::new()
        };
        parts.push(format!(
            "msg[{index}].{field}(len={char_len},head={},tail={})",
            py_single_quote_repr(&head),
            py_single_quote_repr(&tail),
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" evidence=[{}]", parts.join("; "))
    }
}

pub fn build_round_record(payload: &Value) -> Value {
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let call_num = payload.get("call_num").and_then(Value::as_i64).unwrap_or(0);
    let verdict = payload.get("verdict").and_then(Value::as_object);
    let bucket = classify_verdict(verdict);
    let ns_switch = str_list(payload.get("ns_switch"));
    let ttl_flip = payload
        .get("ttl_flip")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let breakpoint_lost = payload
        .get("breakpoint_lost")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let body_identical = payload
        .get("body_identical")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_available = payload
        .get("wire_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_changed = payload
        .get("wire_changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let read_collapsed = payload
        .get("read_collapsed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let namespace_verified = payload
        .get("namespace_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cache_read = payload.get("cache_read").and_then(Value::as_i64);
    let cache_write = payload
        .get("cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let baseline = payload
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("none");

    let mut rec = Map::new();
    rec.insert("conv".into(), Value::String(conv_id.to_string()));
    rec.insert("call".into(), json!(call_num));
    rec.insert("bucket".into(), Value::String(bucket.to_string()));
    rec.insert("routing_diff".into(), json!(ns_switch));
    rec.insert("ttl_flip".into(), Value::Bool(ttl_flip));
    rec.insert("breakpoint_lost".into(), Value::Bool(breakpoint_lost));
    rec.insert("body_identical".into(), Value::Bool(body_identical));
    rec.insert("wire_available".into(), Value::Bool(wire_available));
    rec.insert("wire_changed".into(), Value::Bool(wire_changed));
    rec.insert("read_collapsed".into(), Value::Bool(read_collapsed));
    rec.insert("namespace_verified".into(), Value::Bool(namespace_verified));
    rec.insert(
        "cache_read".into(),
        cache_read.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    rec.insert("cache_write".into(), json!(cache_write));
    rec.insert("gap_s".into(), json!(py_round_f64(elapsed, 1)));
    rec.insert("baseline".into(), Value::String(baseline.to_string()));

    if let Some(ex) = payload.get("exchange").filter(|v| !v.is_null()) {
        rec.insert("exchange".into(), ex.clone());
    }
    if let Some(ru) = payload.get("responses_usage").and_then(Value::as_object) {
        if let Some(it) = ru.get("input_tokens") {
            rec.insert("input_tokens".into(), it.clone());
        }
        if let Some(cw) = ru.get("cache_write") {
            rec.insert("cache_write".into(), cw.clone());
        }
        if let Some(st) = ru.get("status") {
            rec.insert("responses_usage_status".into(), st.clone());
        }
    }
    if let Some(m) = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        rec.insert("model".into(), Value::String(m.to_string()));
    }
    if let Some(l) = payload
        .get("lane")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        rec.insert("lane".into(), Value::String(l.to_string()));
    }
    if let Some(tc) = payload.get("tool_count").and_then(Value::as_i64) {
        rec.insert("tools".into(), json!(tc));
    }
    if let Some(wtc) = payload.get("wire_tool_count").and_then(Value::as_i64) {
        rec.insert("wire_tools".into(), json!(wtc));
    }
    if let Some(wtnb) = payload.get("wire_tool_name_bytes").and_then(Value::as_i64) {
        rec.insert("wire_tool_name_bytes".into(), json!(wtnb));
    }
    if let Some(wtnbb) = payload
        .get("wire_tool_name_budget_bytes")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
    {
        rec.insert("wire_tool_name_budget_bytes".into(), json!(wtnbb));
    }
    if let Some(cg) = payload
        .get("cold_group")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        rec.insert("cold_group".into(), Value::String(cg.to_string()));
    }
    if let Some(aff) = payload
        .get("affinity")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        rec.insert("affinity".into(), Value::String(aff.to_string()));
    }
    if let Some(peer) = payload
        .get("peer")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        rec.insert("peer".into(), Value::String(peer.to_string()));
    }
    if let Some(ri) = payload.get("request_identity").and_then(Value::as_object) {
        let mut identity = Map::new();
        for key in ["semantic_request_id", "provider_prefix_id"] {
            if let Some(s) = ri.get(key).and_then(Value::as_str) {
                if is_hex_digest(s, 64) {
                    identity.insert(key.into(), Value::String(s.to_string()));
                }
            }
        }
        if identity.len() == 2 {
            rec.insert("request_identity".into(), Value::Object(identity));
            if let Some(tid) = payload
                .get("trace_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                rec.insert("trace_id".into(), Value::String(tid.to_string()));
            }
        }
    }
    let culprits = str_list(payload.get("culprits"));
    if !culprits.is_empty() {
        rec.insert(
            "culprits".into(),
            json!(culprits.into_iter().take(8).collect::<Vec<_>>()),
        );
    }

    let rec_val = Value::Object(rec);
    let json_line = py_json_dumps(&rec_val, true, true, false);
    json!({
        "record": rec_val,
        "json_line": json_line,
    })
}

pub fn enrich_verdict_reasons(payload: &Value) -> Value {
    let Some(mut v) = payload.get("verdict").and_then(Value::as_object).cloned() else {
        return Value::Null;
    };
    if v.is_empty() {
        return Value::Object(v);
    }
    let empty = Map::new();
    let client_changes = payload
        .get("client_changes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for (code, detail) in client_changes {
        v.entry(code.clone()).or_insert_with(|| detail.clone());
    }
    let prefix_mutation_break = payload
        .get("prefix_mutation_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_available = payload
        .get("wire_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_culprits = str_list(payload.get("wire_culprits"));
    let prefix_culprits = str_list(payload.get("prefix_culprits"));
    let ns_switch = str_list(payload.get("ns_switch"));
    let ttl_flip = payload
        .get("ttl_flip")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let breakpoint_lost = payload
        .get("breakpoint_lost")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_tools_verified = payload
        .get("wire_tools_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_system_verified = payload
        .get("wire_system_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_prefix_changed = payload
        .get("wire_prefix_changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let turn_boundary_break = payload
        .get("turn_boundary_break")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cross_turn_prev_read = payload
        .get("cross_turn_prev_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_cache_read = payload
        .get("prev_cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read = payload
        .get("cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if prefix_mutation_break {
        let c = if wire_available {
            &wire_culprits
        } else {
            &prefix_culprits
        };
        v.entry("prefix_mutation".to_string())
            .or_insert_with(|| Value::String(format!("prefix changed: {}", c.join(", "))));
    }
    if !ns_switch.is_empty() {
        v.entry("cache_namespace_switch".to_string())
            .or_insert_with(|| {
                Value::String(format!(
                    "Observed routing fields changed: {}; this does not establish server cache causality.",
                    ns_switch.join(", ")
                ))
            });
    }
    if ttl_flip {
        v.entry("cache_ttl_flip".to_string())
            .or_insert_with(|| Value::String("Provider-bound cache marker TTL changed.".into()));
    }
    if breakpoint_lost {
        v.entry("cache_breakpoint_lost".to_string())
            .or_insert_with(|| Value::String("Provider-bound cache marker regressed.".into()));
    }

    let mut reasons = Vec::new();
    for (code, detail) in &v {
        if matches!(
            code.as_str(),
            "prev_read" | "read" | "gap_s" | "cold_write_gap_s"
        ) {
            continue;
        }
        let mut evidence = "inferred";
        if matches!(
            code.as_str(),
            "tools" | "system_prompt" | "model" | "message_count"
        ) {
            evidence = "source_only";
        }
        if (code == "tools" && wire_tools_verified)
            || (code == "system_prompt" && wire_system_verified)
            || (code == "prefix_mutation" && wire_prefix_changed)
            || matches!(
                code.as_str(),
                "cache_namespace_switch" | "cache_ttl_flip" | "cache_breakpoint_lost"
            )
        {
            evidence = "wire_verified";
        } else if code == "prefix_mutation" {
            evidence = "source_only";
        } else if code == "turn_boundary_rebill" {
            evidence = "provider_usage";
        }
        reasons.push(json!({
            "code": code,
            "detail": detail,
            "evidence": evidence,
        }));
    }

    let baseline = if turn_boundary_break {
        cross_turn_prev_read
    } else {
        prev_cache_read
    };
    if baseline > cache_read {
        reasons.push(json!({
            "code": "cache_read_drop",
            "detail": "Provider-reported cache read decreased; this alone does not establish the cause.",
            "evidence": "provider_usage",
            "prevRead": baseline,
            "read": cache_read,
            "readDrop": baseline - cache_read,
        }));
    }
    v.insert("reasons".into(), Value::Array(reasons));
    Value::Object(v)
}

pub fn unconfirmed_round_record(payload: &Value) -> Value {
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let call_count = payload
        .get("call_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read = payload.get("cache_read").and_then(Value::as_i64);
    let cache_write = payload
        .get("cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let was_compaction = payload
        .get("was_compaction")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let advertised_rewrite = payload
        .get("advertised_rewrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_rewrite_index = payload
        .get("expected_rewrite_index")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let is_responses = payload
        .get("is_responses")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let claude = payload
        .get("claude")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prompt_tokens = payload
        .get("prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let markers = payload.get("markers").and_then(Value::as_object);

    let Some(cr) = cache_read else {
        return json!({
            "record": { "indeterminate": "No valid provider-reported Responses cache read." },
            "log_level": null,
            "log_message": null,
        });
    };
    if call_count > 1 && cr == 0 && cache_write >= MIN_NO_REUSE_TOKENS {
        let (log_level, log_message) = if advertised_rewrite {
            (
                "info",
                format!(
                    "[CacheTrack] conv={conv_id} call={call_count} zero-read write after an advertised compaction rewrite: cache_write={cache_write} (gap={elapsed:.1}s, advertised api-form index {expected_rewrite_index}) — counted as indeterminate."
                ),
            )
        } else {
            let comp_py = if was_compaction { "True" } else { "False" };
            (
                "warning",
                format!(
                    "[CacheTrack] conv={conv_id} call={call_count} INDETERMINATE: cache_write={cache_write} read=0 (gap={elapsed:.1}s, compaction={comp_py}) but no break gate fired — the spend is real but the cause is unresolved. Counted as indeterminate, NOT as no_break: a zero-read rebuild must not be filed alongside genuine cache hits."
                ),
            )
        };
        let mut msg =
            String::from("zero read-back on a substantial write, but no break gate could fire");
        if was_compaction {
            msg.push_str(
                " because this round followed a compaction, which is structurally exempt from every break predicate",
            );
        }
        if advertised_rewrite {
            msg.push_str(
                " because an advertised bounded compaction rewrite covered the first prefix change",
            );
        }
        msg.push_str(
            ". The spend is real and counted here; the CAUSE is unresolved — this round is NOT evidence of a healthy cache.",
        );
        return json!({
            "record": { "indeterminate": msg },
            "log_level": log_level,
            "log_message": log_message,
        });
    }
    if is_responses {
        return json!({ "record": null, "log_level": null, "log_message": null });
    }
    if uncached_round(claude, call_count, cr, cache_write, prompt_tokens) {
        let count = markers.and_then(|m| m.get("count")).and_then(Value::as_i64);
        let evidence = match count {
            Some(0) => "no cache_control marker reached the wire, so the client never asked for caching (a client-side breakpoint regression)".to_string(),
            Some(c) if c > 0 => format!(
                "{c} cache_control marker(s) were on the wire, so the gateway dropped them, does not cache this route, or does not report cache usage"
            ),
            _ => "wire markers were not captured, so the client and provider sides cannot be told apart".to_string(),
        };
        let log_message = format!(
            "[CacheTrack] conv={conv_id} call={call_count} UNCACHED: input={prompt_tokens} cache_read=0 cache_write=0 — {evidence}. Counted as uncached, NOT as no_break."
        );
        return json!({
            "record": {
                "uncached": format!(
                    "the provider reported no cache read and no cache write on a cacheable prompt ({prompt_tokens} input tokens), so the whole prompt was billed at the uncached input rate: {evidence}."
                )
            },
            "log_level": "warning",
            "log_message": log_message,
        });
    }
    json!({ "record": null, "log_level": null, "log_message": null })
}

pub fn evaluate_break_gates(payload: &Value) -> Value {
    let call_count = payload
        .get("call_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let was_compaction = payload
        .get("was_compaction")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_covers = payload
        .get("expected_covers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_rewrite_index = payload
        .get("expected_rewrite_index")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let prev_cache_read = payload
        .get("prev_cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_cache_write = payload
        .get("prev_cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_write = payload
        .get("cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let comparable_read = payload.get("comparable_read").and_then(Value::as_i64);
    let is_turn_start = payload
        .get("is_turn_start")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cross_turn_prev_read = payload
        .get("cross_turn_prev_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let wire_available = payload
        .get("wire_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_comparable = payload
        .get("wire_comparable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_bytes_comparable = payload
        .get("wire_bytes_comparable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wire_prefix_changed = payload
        .get("wire_prefix_changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let client_prefix_mutated = payload
        .get("client_prefix_mutated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let first_changed_idx = payload
        .get("first_changed_idx")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let mutation_inside_prior_prefix = payload
        .get("mutation_inside_prior_prefix")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let prev_prefix_tokens = prev_cache_read + prev_cache_write;
    let (mut api_break, mut no_reuse, mut partial_no_reuse) = match comparable_read {
        None => (false, false, false),
        Some(cr) => classify_break(
            call_count,
            was_compaction,
            prev_cache_read,
            cr,
            prev_cache_write,
            cache_write,
            prev_prefix_tokens,
        ),
    };
    let remaining_prefix_floor_miss = comparable_read.is_some_and(|cr| {
        expected_covers
            && expected_rewrite_index > 0
            && prev_cache_read > MIN_CACHE_MISS_TOKENS
            && cr < MIN_CACHE_MISS_TOKENS
    });
    if expected_covers && !remaining_prefix_floor_miss {
        api_break = false;
        no_reuse = false;
        partial_no_reuse = false;
    }

    let turn_boundary_break = comparable_read.is_some_and(|cr| {
        (call_count == 0 || is_turn_start)
            && !was_compaction
            && cross_turn_prev_read > MIN_CACHE_MISS_TOKENS
            && (cr as f64) < (cross_turn_prev_read as f64) * 0.95
            && (cross_turn_prev_read - cr) >= MIN_CACHE_MISS_TOKENS
    });

    let prefix_mutated = if wire_available {
        wire_prefix_changed
    } else {
        client_prefix_mutated
    };
    let wire_proven_identical = wire_comparable && wire_bytes_comparable && !wire_prefix_changed;
    let read_collapsed = api_break;
    let position_known = first_changed_idx >= 0;
    let mutation_is_whole_prefix =
        mutation_inside_prior_prefix || read_collapsed || !position_known;
    let prefix_mutation_break = comparable_read.is_some()
        && prefix_mutated
        && !was_compaction
        && !expected_covers
        && (cache_write >= MIN_CACHE_MISS_TOKENS || (wire_available && read_collapsed))
        && mutation_is_whole_prefix;
    let confirmed =
        api_break || no_reuse || partial_no_reuse || prefix_mutation_break || turn_boundary_break;

    json!({
        "prev_prefix_tokens": prev_prefix_tokens,
        "api_break": api_break,
        "no_reuse": no_reuse,
        "partial_no_reuse": partial_no_reuse,
        "turn_boundary_break": turn_boundary_break,
        "prefix_mutated": prefix_mutated,
        "wire_proven_identical": wire_proven_identical,
        "read_collapsed": read_collapsed,
        "prefix_mutation_break": prefix_mutation_break,
        "confirmed": confirmed,
    })
}

fn is_count(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .is_some_and(|i| (0..=TASK_RESULT_CACHE_FACT_MAXIMUM).contains(&i)),
        _ => false,
    }
}

fn baseline_fits(baseline: &Map<String, Value>) -> bool {
    let encoded = py_json_dumps(&Value::Object(baseline.clone()), true, true, true);
    encoded.len() <= TASK_RESULT_CACHE_BASELINE_MAXIMUM_BYTES
}

pub fn durable_cache_baseline(payload: &Value) -> Value {
    let empty = Map::new();
    let st = payload
        .get("state")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut baseline = Map::new();
    baseline.insert("v".into(), json!(CACHE_BASELINE_VERSION));
    baseline.insert(
        "model".into(),
        Value::String(
            st.get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    let updated_at = st
        .get("last_update_time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    baseline.insert("updated_at".into(), json!(py_round_f64(updated_at, 3)));
    for (dst, src) in [
        ("calls", "call_count"),
        ("messages", "message_count"),
        ("read", "last_cache_read_tokens"),
        ("write", "last_cache_write_tokens"),
    ] {
        let val = st.get(src).cloned().unwrap_or(Value::Null);
        if !is_count(Some(&val)) {
            return Value::Null;
        }
        baseline.insert(dst.into(), val);
    }
    for (name, src_key, fields) in [
        (
            "region",
            "wire_region",
            &["system", "tools", "controls"][..],
        ),
        ("hoisted", "wire_system", &["system", "tools"][..]),
    ] {
        if let Some(src) = st.get(src_key).and_then(Value::as_object) {
            let mut digests = Map::new();
            for f in fields {
                if let Some(s) = src.get(*f).and_then(Value::as_str) {
                    if is_hex_digest(s, 16) {
                        digests.insert((*f).into(), Value::String(s.to_string()));
                    }
                }
            }
            if !digests.is_empty() {
                baseline.insert(name.into(), Value::Object(digests));
            }
        }
    }
    if let Some(routing) = st.get("wire_routing").and_then(Value::as_object) {
        let mut r = Map::new();
        for f in ["key", "beta", "endpoint", "affinity"] {
            let val = routing
                .get(f)
                .filter(|v| !v.is_null())
                .map(value_to_py_str)
                .unwrap_or_default();
            r.insert(f.into(), Value::String(val));
        }
        baseline.insert("routing".into(), Value::Object(r));
    }
    if let Some(controls) = st.get("wire_controls").and_then(Value::as_object) {
        baseline.insert("controls".into(), Value::Object(controls.clone()));
    }
    if baseline_fits(&baseline) {
        return Value::Object(baseline);
    }
    baseline.remove("controls");
    if baseline_fits(&baseline) {
        Value::Object(baseline)
    } else {
        Value::Null
    }
}

pub fn comparable_durable_baseline(raw: Option<&Value>) -> Value {
    let Some(Value::Object(map)) = raw else {
        return Value::Null;
    };
    if map.get("v").and_then(Value::as_i64) != Some(CACHE_BASELINE_VERSION) {
        return Value::Null;
    }
    if !matches!(map.get("model"), Some(Value::String(_))) {
        return Value::Null;
    }
    let Some(updated_at) = map.get("updated_at") else {
        return Value::Null;
    };
    let valid_updated_at = match updated_at {
        Value::Number(n) => n.as_f64().is_some_and(|f| f >= 0.0),
        _ => false,
    };
    if !valid_updated_at {
        return Value::Null;
    }
    for f in ["calls", "messages", "read", "write"] {
        if !is_count(map.get(f)) {
            return Value::Null;
        }
    }
    let mut out = Map::new();
    for k in [
        "v",
        "model",
        "updated_at",
        "calls",
        "messages",
        "read",
        "write",
    ] {
        out.insert(k.into(), map[k].clone());
    }
    for (name, fields) in [
        ("region", &["system", "tools", "controls"][..]),
        ("hoisted", &["system", "tools"][..]),
    ] {
        if let Some(src) = map.get(name).and_then(Value::as_object) {
            let mut digests = Map::new();
            for f in fields {
                if let Some(s) = src.get(*f).and_then(Value::as_str) {
                    if is_hex_digest(s, 16) {
                        digests.insert((*f).into(), Value::String(s.to_string()));
                    }
                }
            }
            out.insert(name.into(), Value::Object(digests));
        }
    }
    if let Some(routing) = map.get("routing").and_then(Value::as_object) {
        let all_str = ["key", "beta", "endpoint", "affinity"]
            .iter()
            .all(|f| matches!(routing.get(*f), Some(Value::String(_))));
        if all_str {
            let mut r = Map::new();
            for f in ["key", "beta", "endpoint", "affinity"] {
                r.insert(f.into(), routing[f].clone());
            }
            out.insert("routing".into(), Value::Object(r));
        }
    }
    if let Some(controls) = map.get("controls").and_then(Value::as_object) {
        out.insert("controls".into(), Value::Object(controls.clone()));
    }
    Value::Object(out)
}

pub fn build_l2_roi_event(payload: &Value) -> Value {
    let empty = Map::new();
    let roi = payload
        .get("roi")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let cache_write_rebilled = payload.get("cache_write_rebilled").and_then(Value::as_i64);
    let following_round = payload
        .get("following_round")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cache_read_next = payload.get("cache_read_next").and_then(Value::as_i64);
    let cache_uncached_next = payload.get("cache_uncached_next").and_then(Value::as_i64);
    let input_next = payload.get("input_next").and_then(Value::as_i64);
    let turn_boundary = payload
        .get("turn_boundary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);

    let dropped = roi
        .get("tokens_dropped")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let read_lost = roi
        .get("cache_read_at_event")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let observed = cache_write_rebilled.is_some();
    let net = cache_write_rebilled.map(|cw| dropped - cw);
    let outcome = if following_round || observed {
        "paired"
    } else {
        "no_following_round"
    };
    let event_time = roi.get("event_time").and_then(Value::as_f64).unwrap_or(now);

    let mut details = Map::new();
    details.insert("user_id".into(), json!(user_id));
    details.insert("conv_id".into(), Value::String(conv_id.to_string()));
    details.insert("outcome".into(), Value::String(outcome.to_string()));
    details.insert("tokens_dropped".into(), json!(dropped));
    details.insert(
        "tokens_before".into(),
        json!(roi
            .get("tokens_before")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    details.insert(
        "tokens_after".into(),
        json!(roi.get("tokens_after").and_then(Value::as_i64).unwrap_or(0)),
    );
    details.insert(
        "msgs_before".into(),
        json!(roi.get("msgs_before").and_then(Value::as_i64).unwrap_or(0)),
    );
    details.insert(
        "msgs_after".into(),
        json!(roi.get("msgs_after").and_then(Value::as_i64).unwrap_or(0)),
    );
    details.insert("cache_read_busted".into(), json!(read_lost));
    details.insert(
        "cache_write_rebilled".into(),
        cache_write_rebilled
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    details.insert(
        "cache_read_next".into(),
        cache_read_next.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    details.insert(
        "cache_uncached_next".into(),
        cache_uncached_next.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    details.insert(
        "input_next".into(),
        input_next.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    details.insert("turn_boundary".into(), Value::Bool(turn_boundary));
    details.insert(
        "net_tokens".into(),
        net.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    details.insert("gap_s".into(), json!(py_round_f64(now - event_time, 2)));
    if !model.is_empty() {
        details.insert("model".into(), Value::String(model.to_string()));
    }
    let cw_str = cache_write_rebilled
        .map(|v| v.to_string())
        .unwrap_or_else(|| "UNOBSERVED".into());
    let net_str = net.map(|v| v.to_string()).unwrap_or_else(|| "n/a".into());
    let tb_suffix = if turn_boundary { " turn-boundary" } else { "" };
    let log_message = format!(
        "[CacheTrack] conv={conv_id} L2 ROI ({outcome}): dropped={dropped} tokens, re-billed={cw_str} + busted read={read_lost} → net={net_str}{tb_suffix}"
    );
    json!({
        "details": details,
        "log_message": log_message,
    })
}

pub fn format_round_cache_stats(payload: &Value) -> Value {
    let usage = payload.get("usage").filter(|v| v.is_object());
    let (cache_read, cache_write, total_input) = if payload.get("total_input").is_some()
        || payload.get("cache_read").is_some()
    {
        (
            payload
                .get("cache_read")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            payload.get("cache_write").and_then(Value::as_i64),
            payload
                .get("total_input")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    } else if let Some(u) = usage {
        let (_, cr, cw) = crate::cache_tracking::round_pipeline::normalize_usage_counts(Some(u));
        let (_, tot) = crate::cache_tracking::round_pipeline::split_input_tokens_raw(Some(u));
        (cr, Some(cw), tot)
    } else {
        return Value::Null;
    };
    if cache_write.unwrap_or(0) == 0 && cache_read == 0 && total_input < MIN_CACHEABLE_PROMPT_TOKENS
    {
        return Value::Null;
    }
    let hit_pct = py_round_i64((cache_read as f64) / (1.max(total_input) as f64) * 100.0);
    let cold = if cache_read == 0 && cache_write == Some(0) {
        " COLD"
    } else {
        ""
    };
    let tid_tag_owned;
    let tid_tag = match payload
        .get("tid_tag")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(t) => t,
        None => match payload
            .get("tid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(tid) => {
                tid_tag_owned = tid
                    .strip_prefix("conversation-attempt:")
                    .unwrap_or(tid)
                    .to_string();
                if tid_tag_owned.is_empty() {
                    "???"
                } else {
                    &tid_tag_owned
                }
            }
            None => "???",
        },
    };
    let conv_id = payload
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("???");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let disp = usage
        .and_then(Value::as_object)
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);
    let key = payload
        .get("dispatch_key")
        .map(value_to_py_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            disp.and_then(|d| d.get("key"))
                .map(value_to_py_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "?".into());
    let retries = payload
        .get("retries")
        .and_then(Value::as_i64)
        .or_else(|| {
            disp.and_then(|d| d.get("429_retries"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0);
    let trace = payload
        .get("trace_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            usage
                .and_then(Value::as_object)
                .and_then(|u| u.get("trace_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("-");
    let cw_str = cache_write
        .map(|v| v.to_string())
        .unwrap_or_else(|| "unknown".into());
    Value::String(format!(
        "[CacheStats] {tid_tag} conv={conv_id} R{} model={model} input={total_input} cache_w={cw_str} cache_r={cache_read} hit={hit_pct}% key={key} retries={retries} trace={trace}{cold}",
        round_num + 1
    ))
}

pub fn aggregate_round_records(lines: &[Value]) -> Value {
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for line_v in lines {
        let Some(line) = line_v.as_str() else {
            continue;
        };
        let Some((_, rest)) = line.split_once("[CacheRoundRecord]") else {
            continue;
        };
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(rest.trim()) else {
            continue;
        };
        if let Some(Value::String(bucket)) = rec.get("bucket") {
            if !bucket.is_empty() {
                *counts.entry(bucket.clone()).or_insert(0) += 1;
            }
        }
    }
    json!(counts)
}

pub fn dispatch_detect(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.validated_wire_region_hash" => {
            let field = payload.get("field").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(validated_wire_region_hash(
                payload.get("region"),
                field,
            )))
        }
        "cache.region_hash_changed" => {
            let field = payload.get("field").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(region_hash_changed(
                payload.get("previous"),
                payload.get("current"),
                field,
            )))
        }
        "cache.prefix_mutation_fingerprints" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let culprits = str_list(payload.get("culprits"));
            let max_report = payload
                .get("max_report")
                .and_then(Value::as_u64)
                .unwrap_or(3) as usize;
            Ok(Value::String(prefix_mutation_content_fingerprints(
                msgs, &culprits, max_report,
            )))
        }
        "cache.build_round_record" => Ok(build_round_record(payload)),
        "cache.enrich_verdict_reasons" => Ok(enrich_verdict_reasons(payload)),
        "cache.unconfirmed_round_record" => Ok(unconfirmed_round_record(payload)),
        "cache.evaluate_break_gates" => Ok(evaluate_break_gates(payload)),
        "cache.durable_baseline" => Ok(durable_cache_baseline(payload)),
        "cache.comparable_durable_baseline" => Ok(comparable_durable_baseline(payload.get("raw"))),
        "cache.baseline_fits" => {
            let fits = payload
                .get("baseline")
                .and_then(Value::as_object)
                .is_some_and(baseline_fits);
            Ok(Value::Bool(fits))
        }
        "cache.build_l2_roi_event" => Ok(build_l2_roi_event(payload)),
        "cache.format_round_cache_stats" => Ok(format_round_cache_stats(payload)),
        "cache.aggregate_round_records" => {
            let lines = payload
                .get("lines")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(aggregate_round_records(lines))
        }
        _ => Err(RpcError::value(format!("unknown cache detect op: {op}"))),
    }
}
