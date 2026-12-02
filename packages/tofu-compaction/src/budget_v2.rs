//! Layer-0 tool result v2 envelope planning, reconciliation & aggregate scheduling (`_budget.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::budget::{
    build_file_read_summary, canonical_view_facts, normalized_recovery_policy,
    result_policy_token_limit, strip_recovery_marker, ARTIFACT_CONTINUATION_MARKER,
    ARTIFACT_RESUME_MARKER, NARROWER_QUERY_MARKER, UNAVAILABLE_RESULT_MARKER,
    UNREADABLE_ARTIFACT_MARKER,
};
use crate::common::{py_is_truthy, strict_int};

pub fn select_recovery_marker(
    has_artifact_ref: bool,
    artifact_reader: bool,
    prefix_resumable: bool,
    source_retry: bool,
) -> &'static str {
    if has_artifact_ref && artifact_reader {
        if prefix_resumable {
            ARTIFACT_RESUME_MARKER
        } else {
            ARTIFACT_CONTINUATION_MARKER
        }
    } else if source_retry {
        NARROWER_QUERY_MARKER
    } else if has_artifact_ref {
        UNREADABLE_ARTIFACT_MARKER
    } else {
        UNAVAILABLE_RESULT_MARKER
    }
}

pub fn resume_cursor(
    artifact_ref: &str,
    candidate_summary: &str,
    recovery_marker: &str,
    artifact_content: &str,
) -> String {
    if artifact_ref.is_empty() {
        return String::new();
    }
    let prefix = candidate_summary
        .strip_suffix(recovery_marker)
        .unwrap_or(candidate_summary);
    if !prefix.is_empty() && !artifact_content.is_empty() && artifact_content.starts_with(prefix) {
        return prefix.len().to_string();
    }
    "0".to_owned()
}

pub fn evidence_id_for_text(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hex_digest = hex::encode(hasher.finalize());
    format!("ev_{}", &hex_digest[..24])
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile_decision(
    old: &Value,
    canonical_exec_status: &str,
    canonical_result_id: &str,
    canonical_source_coverage: &str,
    canonical_retention_coverage: &str,
    canonical_requires_reference: bool,
    canonical_changed: bool,
) -> Value {
    let old_obj = old.as_object().cloned().unwrap_or_default();
    let prior_execution = old_obj
        .get("executionStatus")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            if old_obj.get("status").and_then(Value::as_str) == Some("error") {
                "error"
            } else {
                "ok"
            }
        });
    let old_result_id = old_obj
        .get("resultId")
        .and_then(Value::as_str)
        .unwrap_or(canonical_result_id);
    let old_source_coverage = old_obj
        .get("sourceCoverage")
        .and_then(Value::as_str)
        .unwrap_or(canonical_source_coverage);
    let retained_facts_changed = prior_execution != canonical_exec_status
        || old_result_id != canonical_result_id
        || old_source_coverage != canonical_source_coverage;
    let failed_view_changed = canonical_exec_status != "ok"
        && (old_obj.get("status").and_then(Value::as_str) != Some("error")
            || old_obj.contains_key("programInput"));
    let has_ref = old_obj.get("artifactRef").is_some_and(py_is_truthy);
    let old_retention_unavail =
        old_obj.get("retentionCoverage").and_then(Value::as_str) == Some("unavailable");
    let attempted = (has_ref && retained_facts_changed)
        || (!has_ref
            && canonical_requires_reference
            && (retained_facts_changed || !old_retention_unavail));
    if !(retained_facts_changed || failed_view_changed || attempted || canonical_changed) {
        return json!({
            "needsUpdate": false,
            "attempted": false,
        });
    }
    let value = canonical_view_facts(
        &Value::Object(old_obj.clone()),
        canonical_result_id,
        canonical_exec_status,
        canonical_source_coverage,
        canonical_retention_coverage,
    );
    let observed_at_ms = old_obj
        .get("freshness")
        .and_then(Value::as_object)
        .and_then(|f| f.get("observedAtMs"))
        .and_then(strict_int)
        .unwrap_or(0);
    let unchanged = !attempted && !canonical_changed && value == Value::Object(old_obj);
    json!({
        "needsUpdate": !unchanged,
        "attempted": attempted,
        "value": value,
        "observedAtMs": observed_at_ms,
    })
}

pub fn reconcile_apply_ref(
    value: &Value,
    reference: &str,
    canonical_retention_coverage: &str,
) -> Value {
    let mut out = value.as_object().cloned().unwrap_or_default();
    out.insert("artifactRef".into(), Value::String(reference.to_owned()));
    out.insert(
        "cursor".into(),
        Value::String(if reference.is_empty() { "" } else { "0" }.to_owned()),
    );
    out.insert(
        "retentionCoverage".into(),
        Value::String(
            if reference.is_empty() {
                "unavailable"
            } else {
                canonical_retention_coverage
            }
            .to_owned(),
        ),
    );
    if reference.is_empty() {
        let prev = crate::common::val_to_py_str_or_empty(out.get("summary"));
        out.insert(
            "summary".into(),
            Value::String(format!("[Canonical retention unavailable.]\n{prev}")),
        );
    }
    Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_existing_v2_view(
    value: &Value,
    old: &Value,
    failed_execution: bool,
    retention: &str,
    artifact_ref: &str,
    canonical_exec_status: &str,
    canonical_result_id: &str,
    canonical_source_coverage: &str,
    canonical_retention_coverage: &str,
) -> Value {
    let mut out = value.as_object().cloned().unwrap_or_default();
    let old_obj = old.as_object();
    if failed_execution {
        out.insert("status".into(), Value::String("error".into()));
        out.insert(
            "error".into(),
            old_obj
                .and_then(|o| o.get("error"))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    if let Some(o) = old_obj {
        for key in ["freshness", "recovery", "programInput"] {
            if let Some(v) = o.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
    }
    out.insert(
        "retentionCoverage".into(),
        Value::String(retention.to_owned()),
    );
    if !artifact_ref.is_empty() {
        out.insert("cursor".into(), Value::String("0".into()));
    }
    canonical_view_facts(
        &Value::Object(out),
        canonical_result_id,
        canonical_exec_status,
        canonical_source_coverage,
        canonical_retention_coverage,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_fresh_v2_view(
    value: &Value,
    retention_attempted: bool,
    retained_ref: &str,
    hidden_source: bool,
    artifact_reader: bool,
    failed_execution: bool,
    program_input: Option<&Value>,
    canonical_exec_status: &str,
    canonical_result_id: &str,
    canonical_source_coverage: &str,
    canonical_retention_coverage: &str,
) -> Value {
    let mut out = value.as_object().cloned().unwrap_or_default();
    if retention_attempted && retained_ref.is_empty() {
        out.insert(
            "retentionCoverage".into(),
            Value::String("unavailable".into()),
        );
        let prev = crate::common::val_to_py_str_or_empty(out.get("summary"));
        out.insert(
            "summary".into(),
            Value::String(format!("{prev}\n[Canonical retention unavailable.]")),
        );
    }
    if hidden_source {
        out.insert("truncated".into(), Value::Bool(true));
        out.insert("status".into(), Value::String("partial".into()));
        if out.get("artifactRef").is_some_and(py_is_truthy) && artifact_reader {
            let prev = crate::common::val_to_py_str_or_empty(out.get("summary"));
            out.insert(
                "summary".into(),
                Value::String(format!(
                    "{prev}\n[Original source retained; use search_tool_artifact or read_tool_artifact with artifactRef to inspect it.]"
                )),
            );
        }
    }
    if out.get("artifactRef").is_some_and(py_is_truthy) {
        out.insert("cursor".into(), Value::String("0".into()));
    }
    if failed_execution {
        out.insert("status".into(), Value::String("error".into()));
    } else if let Some(pi) = program_input {
        if !pi.is_null() {
            out.insert("programInput".into(), pi.clone());
        }
    }
    canonical_view_facts(
        &Value::Object(out),
        canonical_result_id,
        canonical_exec_status,
        canonical_source_coverage,
        canonical_retention_coverage,
    )
}

pub fn plan_round_aggregate(
    entries: &[Value],
    max_round_chars: usize,
    exempt_tools: &HashSet<String>,
    exempt_limit_chars: usize,
) -> Value {
    let mut total_chars: usize = 0;
    let mut non_exempt: Vec<(String, usize)> = Vec::new();
    let mut exempt: Vec<(String, usize)> = Vec::new();
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let is_str = obj.get("isStr").and_then(Value::as_bool).unwrap_or(false);
        if !is_str {
            continue;
        }
        let len = obj.get("len").and_then(Value::as_u64).unwrap_or(0) as usize;
        total_chars += len;
        let already_persisted = obj
            .get("alreadyPersisted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if already_persisted {
            continue;
        }
        let tc_id = obj
            .get("tcId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let tool_name = obj.get("toolName").and_then(Value::as_str).unwrap_or("");
        if exempt_tools.contains(tool_name) {
            if len > exempt_limit_chars {
                exempt.push((tc_id, len));
            }
        } else {
            non_exempt.push((tc_id, len));
        }
    }
    if total_chars <= max_round_chars {
        return json!({
            "exceeded": false,
            "totalChars": total_chars,
            "nonExemptOrder": [],
            "exemptOrder": [],
        });
    }
    non_exempt.sort_by_key(|a| std::cmp::Reverse(a.1));
    exempt.sort_by_key(|a| std::cmp::Reverse(a.1));
    json!({
        "exceeded": true,
        "totalChars": total_chars,
        "nonExemptOrder": non_exempt.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
        "exemptOrder": exempt.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
    })
}

pub fn is_compact_error_item(items: &[Value]) -> bool {
    if items.len() != 1 {
        return false;
    }
    let Some(obj) = items[0].as_object() else {
        return false;
    };
    const ALLOWED: &[&str] = &[
        "status",
        "code",
        "message",
        "retryable",
        "nextAction",
        "next_action",
    ];
    obj.keys().all(|k| ALLOWED.contains(&k.as_str()))
}

#[allow(clippy::too_many_arguments)]
pub fn classify_view_v2_recovery(
    producer_metadata: Option<&Value>,
    exceeds_inline_budget: bool,
    structurally_truncated: bool,
    recovery_policy: &str,
    artifact_reader: bool,
    source_retry_safe: bool,
    failed_execution: bool,
    retention_attempted: bool,
    retained_ref: &str,
    preserve_file_identities: bool,
    items_count: usize,
    summary: &str,
) -> Value {
    let producer_truncated = producer_metadata
        .and_then(Value::as_object)
        .is_some_and(|m| {
            m.get("truncated").is_some_and(py_is_truthy)
                || m.get("status").and_then(Value::as_str) == Some("partial")
        });
    let envelope_overflow = exceeds_inline_budget || structurally_truncated;
    let needs_recovery = envelope_overflow || producer_truncated;
    let should_store_artifact =
        envelope_overflow && recovery_policy == "artifact" && !retention_attempted;
    let source_retry = recovery_policy == "source" || (!artifact_reader && source_retry_safe);
    let needs_source_recovery =
        !failed_execution && (producer_truncated || (envelope_overflow && source_retry));

    let unavailable_summary = if preserve_file_identities {
        build_file_read_summary(
            items_count,
            failed_execution,
            recovery_policy,
            artifact_reader,
            true,
        )
    } else if summary.ends_with(UNAVAILABLE_RESULT_MARKER) {
        summary.to_owned()
    } else {
        format!("{summary}{UNAVAILABLE_RESULT_MARKER}")
    };

    json!({
        "producerTruncated": producer_truncated,
        "envelopeOverflow": envelope_overflow,
        "needsRecovery": needs_recovery,
        "shouldStoreArtifact": should_store_artifact,
        "needsSourceRecovery": needs_source_recovery,
        "retainedRef": retained_ref,
        "unavailableSummary": unavailable_summary,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_round_fit_plan(
    value: &Value,
    content_utf8_len: usize,
    content_evidence_id: &str,
    content_str: &str,
    declared: &Value,
    canonical_exec_status: Option<&str>,
    trusted_envelope: bool,
    observed_at_ms: i64,
) -> Value {
    let vobj = value.as_object().cloned().unwrap_or_default();
    let dobj = declared.as_object().cloned().unwrap_or_default();

    let val_exec = vobj.get("executionStatus");
    let failed_execution = canonical_exec_status.is_some_and(|s| s != "ok")
        || vobj.get("status").and_then(Value::as_str) == Some("error")
        || match val_exec {
            None | Some(Value::Null) => false,
            Some(Value::String(s)) => s != "ok" && s != "success",
            Some(_) => true,
        };

    let existing_recovery = vobj
        .get("recovery")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let declared_policy = dobj.get("policy").filter(|v| py_is_truthy(v));
    let fallback_policy = Value::String(
        if existing_recovery.get("kind").and_then(Value::as_str) == Some("source") {
            "source"
        } else {
            "artifact"
        }
        .to_owned(),
    );
    let recovery_policy =
        normalized_recovery_policy(Some(declared_policy.unwrap_or(&fallback_policy)));
    let artifact_reader = dobj.get("artifactReader") != Some(&Value::Bool(false));
    let source_arguments = dobj
        .get("arguments")
        .and_then(Value::as_object)
        .or_else(|| {
            existing_recovery
                .get("arguments")
                .and_then(Value::as_object)
        })
        .cloned()
        .unwrap_or_default();
    let existing_artifact_ref = if recovery_policy == "artifact" {
        crate::common::val_to_py_str_or_empty(vobj.get("artifactRef"))
    } else {
        String::new()
    };
    let source_retry_safe = dobj.get("sourceRetrySafe") == Some(&Value::Bool(true));
    let wants_source_recovery = !failed_execution
        && (recovery_policy == "source" || (!artifact_reader && source_retry_safe));
    let evidence_id = {
        let existing = crate::common::val_to_py_str_or_empty(vobj.get("evidenceId"));
        if existing.is_empty() {
            content_evidence_id.to_owned()
        } else {
            existing
        }
    };
    let raw_bytes_raw = vobj.get("rawBytes").and_then(strict_int).unwrap_or(0);
    let raw_bytes = if raw_bytes_raw != 0 {
        raw_bytes_raw
    } else {
        content_utf8_len as i64
    };
    let source_freshness = vobj
        .get("freshness")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let source_observed_at_ms = source_freshness
        .get("observedAtMs")
        .and_then(strict_int)
        .unwrap_or(0);
    let resolved_observed_at_ms = if source_observed_at_ms != 0 {
        source_observed_at_ms.max(0)
    } else {
        observed_at_ms.max(0)
    };
    let source_world_version =
        crate::common::val_to_py_str_or_empty(source_freshness.get("worldVersion"));
    let base_summary = if trusted_envelope {
        strip_recovery_marker(&crate::common::val_to_py_str_or_empty(vobj.get("summary")))
    } else {
        content_str.to_owned()
    };
    let result_limit = result_policy_token_limit(recovery_policy);

    json!({
        "failedExecution": failed_execution,
        "existingRecovery": Value::Object(existing_recovery),
        "recoveryPolicy": recovery_policy,
        "artifactReader": artifact_reader,
        "sourceArguments": Value::Object(source_arguments),
        "existingArtifactRef": existing_artifact_ref,
        "wantsSourceRecovery": wants_source_recovery,
        "evidenceId": evidence_id,
        "rawBytes": raw_bytes,
        "observedAtMs": resolved_observed_at_ms,
        "worldVersion": source_world_version,
        "baseSummary": base_summary,
        "resultLimit": result_limit,
    })
}

pub fn round_fit_reduced_summary(
    base_summary: &str,
    has_artifact_ref: bool,
    has_recovery: bool,
    failed_execution: bool,
    recovery_policy: &str,
) -> String {
    if !has_artifact_ref && (!has_recovery || failed_execution) {
        let prefix = match recovery_policy {
            "none" => {
                "Result reduced by the shared round budget; this tool declares no overflow recovery.\n"
            }
            "source" => {
                "Diagnostic reduced by the shared round budget; follow the original error's recovery advice.\n"
            }
            _ => {
                "Full aggregate result unavailable because artifact persistence failed; inspect the prior outcome before deciding whether to repeat the operation.\n"
            }
        };
        format!("{prefix}{base_summary}")
    } else {
        base_summary.to_owned()
    }
}

pub fn finalize_round_fit_view(
    reduced_value: &Value,
    source_value: &Value,
    program_input: Option<&Value>,
    has_artifact_ref: bool,
    failed_execution: bool,
    canonical: Option<(&str, &str, &str, &str)>,
) -> Value {
    let mut out = reduced_value.as_object().cloned().unwrap_or_default();
    if let Some(src) = source_value.as_object() {
        for key in [
            "resultId",
            "executionStatus",
            "sourceCoverage",
            "retentionCoverage",
        ] {
            if let Some(v) = src.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
    }
    if !failed_execution {
        if let Some(pi) = program_input {
            if !pi.is_null() {
                out.insert("programInput".into(), pi.clone());
            }
        }
    }
    out.insert("viewCoverage".into(), Value::String("partial".into()));
    if !has_artifact_ref {
        out.insert(
            "retentionCoverage".into(),
            Value::String("unavailable".into()),
        );
    }
    if failed_execution {
        out.insert("status".into(), Value::String("error".into()));
    }
    let val = Value::Object(out);
    if let Some((rid, exec_s, src_cov, ret_cov)) = canonical {
        canonical_view_facts(&val, rid, exec_s, src_cov, ret_cov)
    } else {
        val
    }
}

pub fn reclaim_order(
    prepared_keys: &[String],
    selected_costs: &HashMap<String, i64>,
    minimums: &HashMap<String, i64>,
) -> Vec<String> {
    let mut keys = prepared_keys.to_vec();
    keys.sort_by(|a, b| {
        let da =
            selected_costs.get(a).copied().unwrap_or(0) - minimums.get(a).copied().unwrap_or(0);
        let db =
            selected_costs.get(b).copied().unwrap_or(0) - minimums.get(b).copied().unwrap_or(0);
        da.cmp(&db).then_with(|| a.cmp(b))
    });
    keys
}

pub fn make_screenshot_fallback(content: &Map<String, Value>) -> String {
    let base = content
        .get("_text_fallback")
        .filter(|v| py_is_truthy(v))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "[Image captured — not renderable in this result lane.]".to_owned());
    let note = crate::budget::replay_ref_note(content.get("_modelReplaySources"), 4);
    format!("{base}{note}")
}
