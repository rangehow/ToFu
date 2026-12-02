//! Wave 2 pure-Rust ops for `_budget.py` (ToolResultEnvelopeV2 rendering, classification & round fit).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::budget::{
    allocate_round_allowances, bounded_source_arguments, build_file_read_summary,
    build_file_read_visible_items, candidate_items, normalized_recovery_policy,
    result_policy_token_limit, UNAVAILABLE_RESULT_MARKER,
};
use crate::budget_v2::{
    classify_view_v2_recovery, evidence_id_for_text, finalize_existing_v2_view,
    finalize_fresh_v2_view, finalize_round_fit_view, is_compact_error_item,
    make_screenshot_fallback, prepare_round_fit_plan, reclaim_order, resume_cursor,
    round_fit_reduced_summary,
};
use crate::common::{char_len, coerce_count, json_dumps_spaced, py_is_truthy};

const TOOL_RESULT_CONTRACT_VERSION: &str = "tofu.tool-result/v2";

fn extract_i64_map(v: Option<&Value>) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    if let Some(obj) = v.and_then(Value::as_object) {
        for (k, val) in obj {
            if let Some(i) = val.as_i64() {
                out.insert(k.clone(), i);
            }
        }
    }
    out
}

/// Build and optionally finalize a `ToolResultEnvelopeV2` dictionary in a single call.
pub fn budget_v2_render_envelope(payload: &Value) -> Result<Value, String> {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let raw_status = get("status").and_then(Value::as_str).unwrap_or("ok");
    let truncated = get("truncated").is_some_and(py_is_truthy);
    let auto_partial = get("auto_partial_status")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = if auto_partial && truncated && raw_status == "ok" {
        "partial"
    } else {
        raw_status
    };

    let summary = get("summary").and_then(Value::as_str).unwrap_or("");
    let items: Vec<Value> = if let Some(fr) = get("file_read_params").and_then(Value::as_object) {
        let src_items = fr
            .get("source_items")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let preview_cap = fr.get("preview_cap").and_then(Value::as_u64).unwrap_or(0) as usize;
        let path_limit = fr.get("path_limit").and_then(Value::as_u64).unwrap_or(384) as usize;
        let include_details = fr
            .get("include_details")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        build_file_read_visible_items(src_items, preview_cap, path_limit, include_details)
    } else {
        get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let error_val = get("error").filter(|v| !v.is_null()).cloned();
    let raw_bytes = get("raw_bytes").and_then(Value::as_i64).unwrap_or(0);
    let visible_bytes = get("visible_bytes").and_then(Value::as_i64).unwrap_or(0);

    // Exact `ToolResultEnvelopeV2.__post_init__` invariants
    if items.len() > 64 {
        return Err("ToolResultEnvelopeV2.items may contain at most 64 items".to_owned());
    }
    if status == "error" && error_val.is_none() {
        return Err("error status requires a typed error".to_owned());
    }
    if status != "error" && error_val.is_some() {
        return Err("typed error requires error status".to_owned());
    }
    if status == "ok" && truncated {
        return Err("truncated results must use partial status".to_owned());
    }
    if raw_bytes < 0 || visible_bytes < 0 {
        return Err("byte counts must be non-negative".to_owned());
    }

    let artifact_ref = get("artifact_ref").and_then(Value::as_str).unwrap_or("");
    let cursor = if let Some(c) = get("cursor").and_then(Value::as_str) {
        c.to_owned()
    } else if get("auto_cursor").and_then(Value::as_bool).unwrap_or(false) {
        let marker = get("recovery_marker").and_then(Value::as_str).unwrap_or("");
        let art_content = get("artifact_content")
            .and_then(Value::as_str)
            .unwrap_or("");
        resume_cursor(artifact_ref, summary, marker, art_content)
    } else if get("file_read_cursor")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if artifact_ref.is_empty() {
            String::new()
        } else {
            "0".to_owned()
        }
    } else {
        String::new()
    };

    let observed_at_ms = get("observed_at_ms").and_then(Value::as_i64).unwrap_or(0);
    let world_version = get("world_version").and_then(Value::as_str).unwrap_or("");
    let evidence_id = get("evidence_id").and_then(Value::as_str).unwrap_or("");

    let mut env = Map::new();
    env.insert(
        "contractVersion".into(),
        Value::String(TOOL_RESULT_CONTRACT_VERSION.to_owned()),
    );
    env.insert("status".into(), Value::String(status.to_owned()));
    env.insert("summary".into(), Value::String(summary.to_owned()));
    env.insert("items".into(), Value::Array(items));
    env.insert("artifactRef".into(), Value::String(artifact_ref.to_owned()));
    env.insert("cursor".into(), Value::String(cursor.clone()));
    env.insert("truncated".into(), Value::Bool(truncated));
    env.insert("rawBytes".into(), Value::from(raw_bytes));
    env.insert("visibleBytes".into(), Value::from(visible_bytes));
    env.insert(
        "freshness".into(),
        json!({
            "observedAtMs": observed_at_ms,
            "worldVersion": world_version,
        }),
    );
    env.insert("evidenceId".into(), Value::String(evidence_id.to_owned()));
    env.insert("error".into(), error_val.unwrap_or(Value::Null));

    if let Some(rec) = get("recovery").filter(|v| !v.is_null()) {
        env.insert("recovery".into(), rec.clone());
    }
    if let Some(pi) = get("program_input").filter(|v| !v.is_null()) {
        env.insert("programInput".into(), pi.clone());
    }

    let mut value = Value::Object(env);

    if let Some(fin) = get("finalize").and_then(Value::as_object) {
        let mode = fin.get("mode").and_then(Value::as_str).unwrap_or("");
        if mode == "existing" {
            let old = fin.get("old").unwrap_or(&Value::Null);
            value = finalize_existing_v2_view(
                &value,
                old,
                fin.get("failed_execution").is_some_and(py_is_truthy),
                fin.get("retention").and_then(Value::as_str).unwrap_or(""),
                fin.get("artifact_ref")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                fin.get("canonical_exec_status")
                    .and_then(Value::as_str)
                    .unwrap_or("ok"),
                fin.get("canonical_result_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                fin.get("canonical_source_coverage")
                    .and_then(Value::as_str)
                    .unwrap_or("complete"),
                fin.get("canonical_retention_coverage")
                    .and_then(Value::as_str)
                    .unwrap_or("complete"),
            );
        } else if mode == "fresh" {
            value = finalize_fresh_v2_view(
                &value,
                fin.get("retention_attempted").is_some_and(py_is_truthy),
                fin.get("retained_ref")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                fin.get("hidden_source").is_some_and(py_is_truthy),
                fin.get("artifact_reader")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                fin.get("failed_execution").is_some_and(py_is_truthy),
                fin.get("program_input"),
                fin.get("canonical_exec_status")
                    .and_then(Value::as_str)
                    .unwrap_or("ok"),
                fin.get("canonical_result_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                fin.get("canonical_source_coverage")
                    .and_then(Value::as_str)
                    .unwrap_or("complete"),
                fin.get("canonical_retention_coverage")
                    .and_then(Value::as_str)
                    .unwrap_or("complete"),
            );
        } else if mode == "round_fit" {
            let source_value = fin.get("source_value").unwrap_or(&Value::Null);
            let canon = fin.get("canonical").and_then(Value::as_object).map(|c| {
                (
                    c.get("resultId").and_then(Value::as_str).unwrap_or(""),
                    c.get("executionStatus")
                        .and_then(Value::as_str)
                        .unwrap_or("ok"),
                    c.get("sourceCoverage")
                        .and_then(Value::as_str)
                        .unwrap_or("complete"),
                    c.get("retentionCoverage")
                        .and_then(Value::as_str)
                        .unwrap_or("complete"),
                )
            });
            value = finalize_round_fit_view(
                &value,
                source_value,
                fin.get("program_input"),
                fin.get("has_artifact_ref").is_some_and(py_is_truthy),
                fin.get("failed_execution").is_some_and(py_is_truthy),
                canon,
            );
        }
    }

    Ok(json!({
        "value": value,
        "cursor": cursor,
    }))
}

/// Filter file-read source items, compute max preview length, and return the 4-stage schedule.
pub fn budget_v2_file_read_stage(
    items: &[Value],
    has_error: bool,
    failed_execution: bool,
    max_preview_chars: Option<&Value>,
) -> Value {
    let source_items: Vec<Value> = items
        .iter()
        .filter(|item| item.is_object())
        .take(64)
        .cloned()
        .collect();

    let mut high: usize = source_items
        .iter()
        .map(|item| {
            let preview = match item.as_object().and_then(|o| o.get("preview")) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(false)) => String::new(),
                Some(Value::Bool(true)) => "True".to_owned(),
                Some(other) if py_is_truthy(other) => other.to_string(),
                _ => String::new(),
            };
            char_len(&preview)
        })
        .max()
        .unwrap_or(0);

    if let Some(cap_val) = max_preview_chars.filter(|v| !v.is_null()) {
        let cap = coerce_count(Some(cap_val)) as usize;
        high = high.min(cap);
    }

    let fallback_summary = if has_error || failed_execution {
        "File diagnostics reduced; follow the original error's recovery advice."
    } else {
        "Batch read result; re-read named files as needed."
    };

    json!({
        "sourceItems": source_items,
        "maxPreviewHigh": high,
        "stages": [
            {"pathLimit": 384, "includeDetails": true, "summaryMode": "fit", "summaryBudget": 768},
            {"pathLimit": 160, "includeDetails": false, "summaryMode": "keep"},
            {"pathLimit": 48, "includeDetails": false, "summaryMode": "fit", "summaryBudget": 128},
            {"pathLimit": 24, "includeDetails": false, "summaryMode": "fixed", "fixedSummary": fallback_summary},
        ],
    })
}

/// Pure planning for the existing-envelope branch of `budget_tool_result_v2`.
#[allow(clippy::too_many_arguments)]
pub fn budget_v2_existing_plan(
    content: &str,
    producer_metadata: Option<&Value>,
    recovery_policy: Option<&Value>,
    retention_attempted: bool,
    canonical_exec_status: &str,
    canonical_retention_coverage: &str,
    has_retained_error: bool,
) -> Value {
    let meta = producer_metadata.and_then(Value::as_object);
    let source_coverage = if meta
        .and_then(|m| m.get("truncated"))
        .is_some_and(py_is_truthy)
    {
        Value::String("partial".to_owned())
    } else {
        meta.and_then(|m| m.get("sourceCoverage"))
            .cloned()
            .unwrap_or(Value::Null)
    };

    let policy = normalized_recovery_policy(recovery_policy);
    let limit = result_policy_token_limit(policy);

    let old_val = serde_json::from_str::<Value>(content).unwrap_or_else(|_| json!({}));
    let old_obj = old_val.as_object();

    let artifact_ref = old_obj
        .and_then(|o| o.get("artifactRef"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let retention = old_obj
        .and_then(|o| o.get("retentionCoverage"))
        .and_then(Value::as_str)
        .unwrap_or(canonical_retention_coverage)
        .to_owned();
    let summary = old_obj
        .and_then(|o| o.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let should_store_artifact =
        artifact_ref.is_empty() && policy == "artifact" && !retention_attempted;
    let unavailable_summary = if !retention_attempted {
        format!("[Canonical retention unavailable.]\n{summary}")
    } else {
        summary.clone()
    };

    let observed_at_ms = coerce_count(old_obj.and_then(|o| o.get("observedAtMs")));
    let raw_bytes = coerce_count(old_obj.and_then(|o| o.get("rawBytes")));
    let world_version = old_obj
        .and_then(|o| o.get("worldVersion"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let evidence_id = old_obj
        .and_then(|o| o.get("evidenceId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let items = old_obj
        .and_then(|o| o.get("items"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let old_status = old_obj
        .and_then(|o| o.get("status"))
        .and_then(Value::as_str);
    let failed_execution = canonical_exec_status != "ok" || old_status == Some("error");
    let view_status = if old_status == Some("error") && !has_retained_error {
        "partial"
    } else {
        old_status.unwrap_or("partial")
    };

    json!({
        "sourceCoverage": source_coverage,
        "policy": policy,
        "limit": limit,
        "old": old_val,
        "artifactRef": artifact_ref,
        "retention": retention,
        "summary": summary,
        "unavailableSummary": unavailable_summary,
        "shouldStoreArtifact": should_store_artifact,
        "observedAtMs": observed_at_ms,
        "rawBytes": raw_bytes,
        "worldVersion": world_version,
        "evidenceId": evidence_id,
        "items": items,
        "failedExecution": failed_execution,
        "viewStatus": view_status,
    })
}

/// Pure planning for the fresh-result branch of `budget_tool_result_v2`.
#[allow(clippy::too_many_arguments)]
pub fn budget_v2_fresh_plan(
    producer_metadata: Option<&Value>,
    user_id: i64,
    canonical_private_children: bool,
    canonical_source_omitted: Option<bool>,
    canonical_projection_normalized: bool,
    projection_changed: bool,
    canonical_parts_len: usize,
    canonical_requires_reference: bool,
    canonical_exec_status: &str,
) -> Value {
    let meta = producer_metadata.and_then(Value::as_object);
    let meta_truncated = meta
        .and_then(|m| m.get("truncated"))
        .is_some_and(py_is_truthy);
    let source_coverage = if meta_truncated {
        Value::String("partial".to_owned())
    } else {
        meta.and_then(|m| m.get("sourceCoverage"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let hidden_source = !canonical_private_children && canonical_source_omitted == Some(true);
    let retain_formatted = user_id > 0
        && !canonical_private_children
        && (canonical_projection_normalized || projection_changed || canonical_parts_len > 1);
    let retention_attempted =
        canonical_requires_reference || hidden_source || meta_truncated || retain_formatted;
    let failed_execution = canonical_exec_status != "ok";

    json!({
        "sourceCoverage": source_coverage,
        "hiddenSource": hidden_source,
        "retainFormatted": retain_formatted,
        "retentionAttempted": retention_attempted,
        "failedExecution": failed_execution,
    })
}

/// Prepare text, policy, evidenceId, candidate items, and compact-error override for `_budget_tool_result_view_v2`.
pub fn budget_v2_prepare_view(
    recovery_policy: Option<&Value>,
    content: &Value,
    is_trusted_envelope: bool,
    error_message: Option<&str>,
    error_code: Option<&str>,
) -> Value {
    let policy = normalized_recovery_policy(recovery_policy);
    let token_budget = result_policy_token_limit(policy);

    let content_str = if let Some(obj) = content.as_object() {
        if obj.get("__screenshot__").is_some_and(py_is_truthy) {
            make_screenshot_fallback(obj)
        } else {
            json_dumps_spaced(content)
        }
    } else if let Some(s) = content.as_str() {
        s.to_owned()
    } else {
        json_dumps_spaced(content)
    };

    let existing_is_v2 = is_trusted_envelope
        && char_len(&content_str) < 100_000
        && serde_json::from_str::<Value>(&content_str)
            .ok()
            .and_then(|v| {
                v.as_object()
                    .and_then(|o| o.get("contractVersion"))
                    .and_then(Value::as_str)
                    .map(|s| s == TOOL_RESULT_CONTRACT_VERSION)
            })
            .unwrap_or(false);

    let raw_bytes = content_str.len();
    let evidence_id = evidence_id_for_text(&content_str);
    let cand = candidate_items(&content_str);
    let mut summary = cand
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut items = cand
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let structurally_truncated = cand
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let has_error = error_message.is_some() || error_code.is_some();
    if has_error && is_compact_error_item(&items) {
        let em = error_message.unwrap_or("");
        summary = if !em.is_empty() {
            em.to_owned()
        } else {
            error_code.unwrap_or("").to_owned()
        };
        items.clear();
    }

    json!({
        "recoveryPolicy": policy,
        "tokenBudget": token_budget,
        "contentStr": content_str,
        "existingIsV2": existing_is_v2,
        "rawBytes": raw_bytes,
        "evidenceId": evidence_id,
        "summary": summary,
        "items": items,
        "structurallyTruncated": structurally_truncated,
    })
}

/// Classify view recovery, apply `read_files` identity summary, and build source recovery arguments.
pub fn budget_v2_classify_and_plan(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let tool_name = get("tool_name").and_then(Value::as_str).unwrap_or("");
    let exceeds_inline_budget = get("exceeds_inline_budget").is_some_and(py_is_truthy);
    let mut structurally_truncated = get("structurally_truncated").is_some_and(py_is_truthy);
    let recovery_policy = get("recovery_policy")
        .and_then(Value::as_str)
        .unwrap_or("artifact");
    let artifact_reader = get("artifact_reader")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let source_retry_safe = get("source_retry_safe").is_some_and(py_is_truthy);
    let failed_execution = get("failed_execution").is_some_and(py_is_truthy);
    let retention_attempted = get("retention_attempted").is_some_and(py_is_truthy);
    let retained_ref = get("retained_ref").and_then(Value::as_str).unwrap_or("");
    let has_error = get("has_error").is_some_and(py_is_truthy);

    let mut summary = get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut items_count = get("items_count").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut preserve_file_identities = false;

    if tool_name == "read_files" && exceeds_inline_budget {
        if let Some(fi) = get("file_items").and_then(Value::as_array) {
            let min_needed = if recovery_policy == "source" { 0 } else { 1 };
            if fi.len() > min_needed {
                items_count = fi.len();
                summary = build_file_read_summary(
                    fi.len(),
                    failed_execution,
                    recovery_policy,
                    artifact_reader,
                    false,
                );
                structurally_truncated = true;
                preserve_file_identities = true;
            }
        }
    }

    let cls = classify_view_v2_recovery(
        get("producer_metadata"),
        exceeds_inline_budget,
        structurally_truncated,
        recovery_policy,
        artifact_reader,
        source_retry_safe,
        failed_execution,
        retention_attempted,
        retained_ref,
        preserve_file_identities,
        items_count,
        &summary,
    );

    let needs_recovery = cls
        .get("needsRecovery")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let needs_source_recovery = cls
        .get("needsSourceRecovery")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let source_recovery = if needs_source_recovery {
        json!({
            "kind": "source",
            "tool": if tool_name.is_empty() { "source_tool" } else { tool_name },
            "arguments": bounded_source_arguments(tool_name, get("tool_arguments")),
            "observation": "new",
            "historicalRecovery": false,
        })
    } else {
        Value::Null
    };
    let view_status = if has_error {
        "error"
    } else if preserve_file_identities || needs_recovery {
        "partial"
    } else {
        "ok"
    };

    let mut out = cls.as_object().cloned().unwrap_or_default();
    out.insert(
        "preserveFileIdentities".into(),
        Value::Bool(preserve_file_identities),
    );
    out.insert(
        "structurallyTruncated".into(),
        Value::Bool(structurally_truncated),
    );
    out.insert("summary".into(), Value::String(summary));
    out.insert("sourceRecovery".into(), source_recovery);
    out.insert("viewStatus".into(), Value::String(view_status.to_owned()));
    Value::Object(out)
}

/// Full pure preparation for `_prepare_round_result_fit` before artifact persistence.
pub fn budget_v2_prepare_round_fit_full(
    content: &str,
    trusted_envelope: bool,
    declared: Option<&Value>,
    canonical_exec_status: Option<&str>,
    observed_at_ms: i64,
    retention_attempted: bool,
) -> Value {
    let parsed_value = if trusted_envelope {
        serde_json::from_str::<Value>(content)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    let content_utf8_len = content.len();
    let content_ev_id = evidence_id_for_text(content);
    let declared_val = declared.cloned().unwrap_or_else(|| json!({}));

    let plan = prepare_round_fit_plan(
        &parsed_value,
        content_utf8_len,
        &content_ev_id,
        if trusted_envelope { "" } else { content },
        &declared_val,
        canonical_exec_status,
        trusted_envelope,
        observed_at_ms,
    );

    let existing_artifact_ref = plan
        .get("existingArtifactRef")
        .and_then(Value::as_str)
        .unwrap_or("");
    let recovery_policy = plan
        .get("recoveryPolicy")
        .and_then(Value::as_str)
        .unwrap_or("artifact");
    let should_store_artifact =
        existing_artifact_ref.is_empty() && recovery_policy == "artifact" && !retention_attempted;

    let mut source_value = Map::new();
    if let Some(pobj) = parsed_value.as_object() {
        for key in [
            "resultId",
            "executionStatus",
            "sourceCoverage",
            "retentionCoverage",
        ] {
            if let Some(v) = pobj.get(key) {
                source_value.insert(key.into(), v.clone());
            }
        }
    }

    let existing_rec = plan.get("existingRecovery").and_then(Value::as_object);
    let existing_recovery_valid = existing_rec.is_some_and(|rec| {
        !rec.is_empty()
            && rec.get("kind").and_then(Value::as_str) == Some("source")
            && rec
                .get("tool")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            && rec.get("arguments").is_none_or(Value::is_object)
            && rec.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "kind" | "tool" | "arguments" | "observation" | "historicalRecovery"
                )
            })
    });

    let mut out = plan.as_object().cloned().unwrap_or_default();
    out.insert(
        "shouldStoreArtifact".into(),
        Value::Bool(should_store_artifact),
    );
    out.insert("sourceValue".into(), Value::Object(source_value));
    out.insert(
        "programInputRaw".into(),
        parsed_value
            .as_object()
            .and_then(|o| o.get("programInput"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "sourceItems".into(),
        parsed_value
            .as_object()
            .and_then(|o| o.get("items"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("parsedValue".into(), parsed_value);
    out.insert(
        "existingRecoveryValid".into(),
        Value::Bool(existing_recovery_valid),
    );
    Value::Object(out)
}

/// Post-artifact-store planning for `_prepare_round_result_fit`.
#[allow(clippy::too_many_arguments)]
pub fn budget_v2_round_fit_after_artifact(
    tool_name: &str,
    require_retention: bool,
    artifact_ref: &str,
    wants_source_recovery: bool,
    source_arguments: Option<&Value>,
    has_supplied_error_recovery: bool,
    base_summary: &str,
    failed_execution: bool,
    recovery_policy: &str,
    has_retained_error: bool,
    is_file_read_proj: bool,
    result_limit: i64,
) -> Value {
    if require_retention && artifact_ref.is_empty() {
        return json!({"abort": true});
    }
    let source_recovery_args = if wants_source_recovery {
        bounded_source_arguments(tool_name, source_arguments)
    } else {
        Value::Null
    };
    let has_recovery = wants_source_recovery || has_supplied_error_recovery;
    let reduced_summary = round_fit_reduced_summary(
        base_summary,
        !artifact_ref.is_empty(),
        has_recovery,
        failed_execution,
        recovery_policy,
    );
    let reduced_status = if has_retained_error {
        "error"
    } else {
        "partial"
    };
    let minimum_summary = if !artifact_ref.is_empty() || has_recovery || has_retained_error {
        ""
    } else {
        UNAVAILABLE_RESULT_MARKER
    };
    let minimum_budget = if is_file_read_proj {
        1
    } else {
        result_limit.max(1)
    };
    let needs_file_read_fallback = !failed_execution
        && recovery_policy == "source"
        && tool_name == "read_files"
        && !is_file_read_proj;

    json!({
        "abort": false,
        "sourceRecoveryArgs": source_recovery_args,
        "reducedSummary": reduced_summary,
        "reducedStatus": reduced_status,
        "minimumSummary": minimum_summary,
        "minimumBudget": minimum_budget,
        "needsFileReadFallback": needs_file_read_fallback,
    })
}

/// Allocation loop step OR reclaim phase step for `enforce_round_aggregate_budget_v2`.
pub fn budget_v2_reclaim_step(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let mode = get("mode").and_then(Value::as_str).unwrap_or("reclaim");
    let limit = get("limit").and_then(Value::as_i64).unwrap_or(0);
    let minimums = extract_i64_map(get("minimums"));
    let original_costs = extract_i64_map(get("original_costs"));

    if mode == "allocation_step" {
        let demands = extract_i64_map(get("demands"));
        let prepared_set: HashSet<String> = get("prepared_keys")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let allowances = allocate_round_allowances(&demands, &minimums, limit);
        let mut pending: Vec<String> = original_costs
            .iter()
            .filter(|(k, &orig)| {
                !prepared_set.contains(*k) && allowances.get(*k).copied().unwrap_or(0) < orig
            })
            .map(|(k, _)| k.clone())
            .collect();
        pending.sort();
        return json!({
            "allowances": allowances,
            "pending": pending,
        });
    }

    let prepared_keys: Vec<String> = get("prepared_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let selected_costs = extract_i64_map(get("selected_costs"));
    let token_limits = extract_i64_map(get("token_limits"));
    let used: i64 = selected_costs.values().sum();
    let remaining = (limit - used).max(0);
    let order = reclaim_order(&prepared_keys, &selected_costs, &minimums);
    let mut caps = Map::new();
    for k in &order {
        let orig = original_costs.get(k).copied().unwrap_or(0);
        let min_v = minimums.get(k).copied().unwrap_or(0);
        let tok_lim = token_limits.get(k).copied().unwrap_or(0);
        let cap = orig.min(min_v.max(tok_lim));
        caps.insert(k.clone(), Value::from(cap));
    }

    json!({
        "remaining": remaining,
        "reclaimOrder": order,
        "maxAllowanceCaps": Value::Object(caps),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::rpc::{dispatch_op, RpcState};

    #[test]
    fn budget_v2_ops_and_bounded_source_args() {
        let mut st = RpcState::new();

        // Verify folded _project_source_args keeps "0" and "False" strings verbatim.
        let src_args = dispatch_op(
            &mut st,
            "budget_bounded_source_args",
            &json!({
                "tool_name": "read_files",
                "tool_arguments": {"path": 0, "limit": 50},
            }),
        )
        .unwrap();
        assert_eq!(src_args["path"], "0");

        let env = dispatch_op(
            &mut st,
            "budget_v2_render_envelope",
            &json!({
                "tool_name": "run_command",
                "call_id": "call-1",
                "result_id": "res-1",
                "status": "ok",
                "execution_status": "completed",
                "source_coverage": "complete",
                "view_coverage": "complete",
                "retention_coverage": "complete",
                "summary": "all tests passed",
                "items": [],
                "artifact_ref": "",
                "recovery_policy": "artifact",
                "artifact_reader": true,
                "token_limit": 2000,
                "observed_at_ms": 1_700_000_000_000i64,
            }),
        )
        .unwrap();
        assert_eq!(env["value"]["summary"], "all tests passed");

        let stage = dispatch_op(
            &mut st,
            "budget_v2_file_read_stage",
            &json!({
                "items": [{"path": "a.py", "content": "print(1)"}],
                "has_error": false,
                "failed_execution": false,
                "max_preview_chars": 500,
            }),
        )
        .unwrap();
        assert!(stage.is_object());

        let existing = dispatch_op(
            &mut st,
            "budget_v2_existing_plan",
            &json!({
                "content": "{\"resultContractVersion\":\"tofu.tool-result/v2\",\"status\":\"ok\",\"summary\":\"hi\"}",
                "recovery_policy": "artifact",
                "retention_attempted": false,
                "canonical_exec_status": "completed",
                "canonical_retention_coverage": "complete",
                "has_retained_error": false,
            }),
        )
        .unwrap();
        assert!(existing.is_object());

        let fresh = dispatch_op(
            &mut st,
            "budget_v2_fresh_plan",
            &json!({
                "user_id": 1,
                "canonical_private_children": false,
                "canonical_projection_normalized": false,
                "projection_changed": false,
                "canonical_parts_len": 1,
                "canonical_requires_reference": false,
                "canonical_exec_status": "completed",
            }),
        )
        .unwrap();
        assert!(fresh.is_object());

        let prep = dispatch_op(
            &mut st,
            "budget_v2_prepare_view",
            &json!({
                "recovery_policy": "artifact",
                "content": "hello output",
                "is_trusted_envelope": false,
            }),
        )
        .unwrap();
        assert_eq!(prep["recoveryPolicy"], "artifact");

        let cls = dispatch_op(
            &mut st,
            "budget_v2_classify_and_plan",
            &json!({
                "exceeds_inline_budget": true,
                "structurally_truncated": false,
                "recovery_policy": "artifact",
                "artifact_reader": true,
                "source_retry_safe": false,
                "failed_execution": false,
                "retention_attempted": false,
                "retained_ref": "",
                "preserve_file_identities": false,
                "items_count": 0,
                "summary": "long output",
            }),
        )
        .unwrap();
        assert!(cls.is_object());

        let rf = dispatch_op(
            &mut st,
            "budget_v2_prepare_round_fit_full",
            &json!({
                "content": "big tool output",
                "trusted_envelope": false,
                "observed_at_ms": 1_700_000_000_000i64,
                "retention_attempted": false,
            }),
        )
        .unwrap();
        assert!(rf.is_object());

        let after_art = dispatch_op(
            &mut st,
            "budget_v2_round_fit_after_artifact",
            &json!({
                "tool_name": "run_command",
                "require_retention": true,
                "artifact_ref": format!("tool-result:{}", "a".repeat(64)),
                "wants_source_recovery": false,
                "has_supplied_error_recovery": false,
                "base_summary": "output summary",
                "failed_execution": false,
                "recovery_policy": "artifact",
                "has_retained_error": false,
                "is_file_read_proj": false,
                "result_limit": 4000,
            }),
        )
        .unwrap();
        assert!(after_art.is_object());

        let reclaim = dispatch_op(
            &mut st,
            "budget_v2_reclaim_step",
            &json!({
                "prepared_keys": ["k1", "k2"],
                "selected_costs": {"k1": 5000, "k2": 2000},
                "minimums": {"k1": 500, "k2": 500},
                "original_costs": {"k1": 6000, "k2": 2000},
                "token_limits": {"k1": 4000, "k2": 4000},
                "limit": 10_000,
            }),
        )
        .unwrap();
        assert_eq!(reclaim["remaining"], 3000);
        assert_eq!(reclaim["reclaimOrder"][0], "k2");
    }
}
