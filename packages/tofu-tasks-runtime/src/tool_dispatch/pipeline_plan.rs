//! Pure-Rust tool dispatch pipeline planning, settlement, approval policy, aggregate budgeting,
//! ordered replay, authority rejection, call-id repair, screenshot projection, parse/hook/contract
//! rejection, flags/cache management, execution helpers, heartbeat planning, and reuse/API planning.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::crypto::{py_json_dumps, py_round_i64};
use crate::rpc::RpcError;
use crate::tool_dispatch::approval::{
    call_id_signature, APPROVAL_RECEIPT_AUTHORITIES, APPROVAL_RECEIPT_MAX,
};
use crate::tool_dispatch::flags_labels_repair::{make_cache_key, tool_label};
use crate::tool_dispatch::ordering_reuse::{
    mutation_paths, plan_cached_presentation, ORDERED_STATE_TOOLS,
};

const WRITE_TOOLS_BASE: [&str; 11] = [
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
    "run_command",
    "create_memory",
    "update_memory",
    "delete_memory",
    "merge_memories",
];

const CACHEABLE_TOOLS_BASE: [&str; 7] = [
    "web_search",
    "fetch_url",
    "read_files",
    "list_dir",
    "search_files",
    "grep_search",
    "find_files",
];

const PROJECT_CACHEABLE_TOOLS: [&str; 6] = [
    "read_files",
    "list_dir",
    "search_files",
    "grep_search",
    "find_files",
    "inspect_image",
];

const WRITE_SENSITIVE_READ_TOOLS: [&str; 6] = [
    "read_files",
    "list_dir",
    "search_files",
    "grep_search",
    "find_files",
    "inspect_image",
];

const SEARCH_EVIDENCE_TOOLS: [&str; 3] = ["web_search", "fetch_url", "browser_read_page"];

const TERMINAL_TOOL_ROUND_STATUSES: [&str; 6] =
    ["done", "error", "rejected", "aborted", "skipped", "unknown"];

const GIT_APPROVAL_HINT_SUFFIX: &str = "\n[git-guard] Syntax or external execution could not be proven ordinary; this is not evidence of a file conflict or active writer. Inspect exact Git options and target/index state. Unknown/signing forms require the existing approval; do not disable protections, force an overwrite or retry unchanged.";

const COLD_REPLAY_IMAGE_FALLBACK: &str =
    "[Image unavailable on cold replay: the source could not be retained.]";

fn str_set(v: Option<&Value>) -> HashSet<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn value_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => py_json_dumps(other, false, false, false),
    }
}

fn first_n_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn last_n_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        chars[chars.len() - n..].iter().collect()
    }
}

/// Exact port of `lib.llm.tool_call_ids.portable_tool_call_id`.
pub fn portable_tool_call_id(stem: &str, suffix: &str) -> String {
    let suffix_len = suffix.chars().count();
    let room = 40usize.saturating_sub(suffix_len + 1);
    let sanitized: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(room)
        .collect();
    if sanitized.is_empty() {
        suffix.to_owned()
    } else {
        format!("{sanitized}_{suffix}")
    }
}

fn extract_spilled_artifact_ref(content: &str) -> Option<String> {
    if !content.contains("\"artifactRef\":\"tool-result:") {
        return None;
    }
    let parsed: Value = serde_json::from_str(content).ok()?;
    let r = parsed.get("artifactRef").and_then(Value::as_str)?;
    if r.is_empty() {
        None
    } else {
        Some(r.to_string())
    }
}

fn apply_artifact_alias_swap(
    internal_envelope: &str,
    model_text: &str,
    alias: Option<&str>,
) -> (Option<String>, String) {
    let art_ref = extract_spilled_artifact_ref(internal_envelope);
    let Some(ref r) = art_ref else {
        return (None, model_text.to_string());
    };
    if !model_text.contains("\"artifactRef\":\"tool-result:") {
        return (art_ref, model_text.to_string());
    }
    let Some(al) = alias.filter(|s| !s.is_empty()) else {
        return (art_ref, model_text.to_string());
    };
    let needle = format!("\"artifactRef\":\"{r}\"");
    if model_text.matches(&needle).count() != 1 {
        return (art_ref, model_text.to_string());
    }
    let swapped = model_text.replace(&needle, &format!("\"artifactRef\":\"{al}\""));
    (art_ref, swapped)
}

fn git_approval_hint(content: &str, has_git_diag: bool) -> String {
    if !has_git_diag {
        content.to_string()
    } else {
        format!("{content}{GIT_APPROVAL_HINT_SUFFIX}")
    }
}

// ── 1. `_pipeline.py`: Settlement, Approval, Aggregate Budget, Replay, Authority, Repair, Screenshots ──

pub fn plan_cache_sync(payload: &Value) -> Value {
    let execution_status = payload
        .get("execution_status")
        .and_then(Value::as_str)
        .unwrap_or("ok");
    let tool_content_is_str = payload
        .get("tool_content_is_str")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let idempotent = payload
        .get("is_idempotent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut sync_cache_entry = false;
    let mut cache_trim_tail_to_6 = false;
    if execution_status == "ok" && tool_content_is_str && idempotent {
        if let Some(cached_len) = payload.get("producer_cached_chars").and_then(Value::as_i64) {
            let has_proj = payload
                .get("producer_has_projection")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_meta = payload
                .get("producer_has_metadata")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let budgeted_chars = payload
                .get("budgeted_content_chars")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if cached_len > budgeted_chars || has_proj || has_meta {
                sync_cache_entry = true;
                cache_trim_tail_to_6 = has_proj || has_meta;
            }
        }
    }
    json!({
        "sync_cache_entry": sync_cache_entry,
        "cache_trim_tail_to_6": cache_trim_tail_to_6,
    })
}

/// Full pure logic of `_settle_tool_result`.
pub fn plan_tool_settlement(payload: &Value) -> Value {
    let empty_map = Map::new();
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let rn = payload.get("rn").and_then(Value::as_i64).unwrap_or(0);
    let round_entry = payload.get("round_entry").and_then(Value::as_object);
    let has_round_entry = round_entry.is_some();
    // `_settle_tool_result` distinguishes `round_entry is not None` (timing and
    // status writes) from a truthy row (content/evidence/token writes). An
    // empty row is present but must not receive producer-owned fields.
    let round_entry_truthy = payload
        .get("round_entry_truthy")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| round_entry.is_some_and(|m| !m.is_empty()));
    let round_obj = round_entry.unwrap_or(&empty_map);

    // Optional sub-modes for intermediate checks (unchanged threshold revert / alias swap)
    if payload.get("mode").and_then(Value::as_str) == Some("unchanged_check") {
        let compacted = payload
            .get("compacted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fresh_tokens = payload
            .get("fresh_result_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let receipt_tokens = payload
            .get("receipt_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let prev_model_tokens = payload
            .get("previous_model_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let paid_baseline = if prev_model_tokens > 0 {
            prev_model_tokens
        } else {
            fresh_tokens
        };
        let revert = compacted
            && fresh_tokens > 0
            && (receipt_tokens <= 0 || receipt_tokens >= paid_baseline);
        return json!({
            "revert": revert,
            "paid_baseline_tokens": paid_baseline,
        });
    }

    if payload.get("mode").and_then(Value::as_str) == Some("alias_swap") {
        let internal = payload
            .get("internal_envelope")
            .and_then(Value::as_str)
            .unwrap_or("");
        let model_text = payload
            .get("model_text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let alias = payload.get("alias").and_then(Value::as_str);
        let (art_ref, swapped) = apply_artifact_alias_swap(internal, model_text, alias);
        let mut evidence = payload.get("evidence").and_then(Value::as_object).cloned();
        if let Some(ref mut ev) = evidence {
            ev.insert("visibleBytes".into(), json!(swapped.len()));
        }
        return json!({
            "artifact_ref": art_ref,
            "model_text": swapped,
            "evidence": evidence.map(Value::Object).unwrap_or(Value::Null),
        });
    }

    let terminal_status = payload
        .get("terminal_status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let tool_content_is_str = payload
        .get("tool_content_is_str")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let tc_content_str = payload
        .get("tc_content_str")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pre_alias_internal = payload
        .get("internal_envelope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let artifact_alias = payload.get("artifact_alias").and_then(Value::as_str);

    let (spilled_artifact_ref, final_content_str) = if !pre_alias_internal.is_empty() {
        apply_artifact_alias_swap(pre_alias_internal, tc_content_str, artifact_alias)
    } else {
        (
            extract_spilled_artifact_ref(tc_content_str),
            tc_content_str.to_string(),
        )
    };
    let final_content_chars = final_content_str.chars().count() as i64;

    // Evidence with visibleBytes updated
    let mut tool_result_evidence = payload
        .get("tool_result_evidence")
        .and_then(Value::as_object)
        .cloned();
    if let Some(ref mut ev) = tool_result_evidence {
        ev.insert("visibleBytes".into(), json!(final_content_str.len()));
    }

    // Producer cache-entry sync eligibility & [:6] tail trim
    let cache_sync = plan_cache_sync(payload);
    let sync_cache_entry = cache_sync["sync_cache_entry"]
        .as_bool()
        .unwrap_or(false);
    let cache_trim_tail_to_6 = cache_sync["cache_trim_tail_to_6"]
        .as_bool()
        .unwrap_or(false);

    // L0 withholding predicate + compaction metadata
    let uses_v2 = payload
        .get("uses_v2_result_contract")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let l0_pre_chars = payload
        .get("l0_pre_chars")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let l0_withheld = !uses_v2
        || tool_result_evidence.is_none()
        || tool_result_evidence
            .as_ref()
            .and_then(|ev| ev.get("truncated"))
            .is_some_and(py_truthy);
    let stamp_l0_compaction = has_round_entry
        && round_entry_truthy
        && tool_content_is_str
        && l0_pre_chars > final_content_chars
        && l0_withheld;

    // Terminal status transition
    let cur_status = round_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let next_status: Option<String> = if let Some(ts) = terminal_status {
        Some(ts.to_string())
    } else if matches!(cur_status, "queued" | "searching" | "executing") {
        Some("done".to_string())
    } else if !cur_status.is_empty() {
        Some(cur_status.to_string())
    } else {
        None
    };

    // Timing resolution
    let now_ms = payload.get("now_ms").cloned().unwrap_or_else(|| json!(0));
    let t_end = match round_obj.get("tEnd") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => now_ms,
    };
    let t_start = match round_obj.get("tStart") {
        Some(v) if !v.is_null() => v.clone(),
        _ => t_end.clone(),
    };

    let tc_tokens = payload
        .get("tc_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let is_transient_runtime = payload
        .get("transient_runtime")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stopped_restart_or_fence = payload
        .get("stopped_by_restart_or_fence")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Round entry patches
    let mut round_patches = Map::new();
    if stamp_l0_compaction {
        round_patches.insert("compactionLayer".into(), Value::String("L0".into()));
        round_patches.insert("compactedFromChars".into(), json!(l0_pre_chars));
        round_patches.insert("compactedToChars".into(), json!(final_content_chars));
    }
    if let Some(ref st) = next_status {
        if has_round_entry {
            round_patches.insert("status".into(), Value::String(st.clone()));
        }
    }
    if round_entry_truthy {
        round_patches.insert(
            "toolContent".into(),
            Value::String(final_content_str.clone()),
        );
        if stopped_restart_or_fence {
            round_patches.insert("_restartCut".into(), Value::Bool(true));
        }
        if let Some(ref ev) = tool_result_evidence {
            round_patches.insert("toolResultEvidence".into(), Value::Object(ev.clone()));
        }
        if tc_tokens > 0 {
            round_patches.insert("toolTokens".into(), json!(tc_tokens));
        }
    }
    if has_round_entry {
        round_patches.insert("tStart".into(), t_start.clone());
        round_patches.insert("tEnd".into(), t_end.clone());
    }

    // Build TOOL_COMPLETE event fields (excluding timestamp/type if caller wraps via build_event)
    let mut evt = Map::new();
    evt.insert("roundNum".into(), json!(rn));
    evt.insert("toolCallId".into(), Value::String(tc_id.to_string()));
    evt.insert("toolName".into(), Value::String(fn_name.to_string()));
    evt.insert(
        "toolContent".into(),
        Value::String(final_content_str.clone()),
    );
    evt.insert("tStart".into(), t_start);
    evt.insert("tEnd".into(), t_end);
    if let Some(ir) = round_obj.get("inspectorRef").and_then(Value::as_object) {
        evt.insert("inspectorRef".into(), Value::Object(ir.clone()));
    }
    if let Some(ref ev) = tool_result_evidence {
        evt.insert("toolResultEvidence".into(), Value::Object(ev.clone()));
    }
    if let Some(tmc) = round_obj.get("toolModelContent").filter(|v| !v.is_null()) {
        if !is_transient_runtime {
            evt.insert("toolModelContent".into(), tmc.clone());
        }
    }
    let wire_status = terminal_status.or(if !cur_status.is_empty() {
        Some(cur_status)
    } else {
        None
    });
    if let Some(st) = wire_status {
        if !matches!(st, "done" | "queued" | "searching" | "executing") {
            evt.insert("status".into(), Value::String(st.to_string()));
        }
    }
    if tc_tokens > 0 {
        evt.insert("toolTokens".into(), json!(tc_tokens));
    }
    let comp_layer = if stamp_l0_compaction {
        Some("L0".to_string())
    } else {
        round_obj
            .get("compactionLayer")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    if let Some(layer) = comp_layer {
        evt.insert("compactionLayer".into(), Value::String(layer));
        evt.insert(
            "compactedFromChars".into(),
            if stamp_l0_compaction {
                json!(l0_pre_chars)
            } else {
                round_obj
                    .get("compactedFromChars")
                    .cloned()
                    .unwrap_or(Value::Null)
            },
        );
        evt.insert(
            "compactedToChars".into(),
            if stamp_l0_compaction {
                json!(final_content_chars)
            } else {
                round_obj
                    .get("compactedToChars")
                    .cloned()
                    .unwrap_or(Value::Null)
            },
        );
        if let Some(rt) = round_obj.get("rawToolTokens").filter(|v| py_truthy(v)) {
            evt.insert("rawToolTokens".into(), rt.clone());
        }
    }

    let final_status = terminal_status
        .or(next_status.as_deref())
        .unwrap_or("done")
        .to_string();
    let call_id_receipt = json!({
        "signature": call_id_signature(fn_name, &fn_args),
        "name": fn_name,
        "status": final_status,
    });

    json!({
        "final_content_str": final_content_str,
        "spilled_artifact_ref": spilled_artifact_ref,
        "sync_cache_entry": sync_cache_entry,
        "cache_trim_tail_to_6": cache_trim_tail_to_6,
        "l0_withheld": l0_withheld,
        "stamp_l0_compaction": stamp_l0_compaction,
        "round_patches": Value::Object(round_patches),
        "tool_complete_event": Value::Object(evt),
        "call_id_receipt": call_id_receipt,
        "final_status": final_status,
    })
}

/// Full decision matrix of `_approval_stops_tool_call` + `git_approval_hint`.
pub fn eval_approval_policy(payload: &Value) -> Value {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let confirmation_tools = str_set(payload.get("confirmation_tools"));
    let write_tools = str_set(payload.get("write_tools"));
    let auto_approval_tools = str_set(payload.get("auto_approval_tools"));
    let attended = payload
        .get("attended")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auto_apply = payload
        .get("auto_apply")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_entry_tool_name = payload
        .get("round_entry_tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_cmd_req_approval = payload
        .get("run_command_requires_approval")
        .and_then(Value::as_bool);
    let browser_access_granted = payload
        .get("browser_access_granted")
        .and_then(Value::as_bool);
    let receipt_required = payload
        .get("receipt_required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let git_diag = payload
        .get("git_approval_diagnostics")
        .filter(|v| py_truthy(v));
    let has_git_diag = git_diag.is_some();

    let in_confirm = confirmation_tools.contains(fn_name);
    let is_auto_allowed = auto_approval_tools.contains(fn_name);
    let is_safe_browser_nav = matches!(
        fn_name,
        "browser_navigate" | "browser_close_tab" | "browser_research_page"
    );

    let demoted_by_exception = if in_confirm {
        if fn_name == "run_command" {
            !run_cmd_req_approval.unwrap_or(true)
        } else if fn_name.starts_with("browser_") {
            is_safe_browser_nav || browser_access_granted.unwrap_or(false)
        } else {
            is_auto_allowed
        }
    } else {
        false
    };

    if in_confirm && auto_apply && !aborted && demoted_by_exception && is_auto_allowed {
        return json!({
            "action": "mint_auto_receipt",
            "authority": "auto_write_mode",
            "requires_confirmation": true,
            "needs_approval": false,
            "demoted_by_exception": true,
        });
    }

    let requires_confirmation = in_confirm && !aborted;
    if requires_confirmation && !attended {
        let base_msg = format!(
            "{fn_name} requires attended human confirmation and was not executed in this unattended task."
        );
        let reject_content = git_approval_hint(&base_msg, has_git_diag);
        let mut desc = Map::new();
        desc.insert("kind".into(), Value::String("confirmation_required".into()));
        desc.insert("tool".into(), Value::String(fn_name.to_string()));
        if let Some(gd) = git_diag {
            desc.insert("gitDiagnostics".into(), gd.clone());
        }
        return json!({
            "action": "reject_unattended",
            "reject_content": reject_content,
            "rejection_descriptor": Value::Object(desc),
            "retryable": false,
            "requires_confirmation": true,
            "needs_approval": true,
        });
    }

    let mut needs_approval = requires_confirmation
        || (write_tools.contains(fn_name)
            && attended
            && !auto_apply
            && !aborted
            && round_entry_tool_name != "code_exec");

    if needs_approval && fn_name == "run_command" {
        needs_approval = run_cmd_req_approval.unwrap_or(true);
    }
    if needs_approval && fn_name.starts_with("browser_") {
        needs_approval = !(is_safe_browser_nav || browser_access_granted.unwrap_or(false));
    }

    if !needs_approval {
        return json!({
            "action": "allow",
            "mint_auto_receipt": receipt_required,
            "authority": "auto_write_mode",
            "requires_confirmation": requires_confirmation,
            "needs_approval": false,
        });
    }

    json!({
        "action": "require_gate",
        "requires_confirmation": requires_confirmation,
        "mint_receipt": requires_confirmation || receipt_required,
        "needs_approval": true,
    })
}

/// Build rejection payloads & git_approval_hint for approval lanes.
pub fn plan_approval_rejection(payload: &Value) -> Value {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let git_diag = payload
        .get("git_approval_diagnostics")
        .filter(|v| py_truthy(v));
    let has_git_diag = git_diag.is_some();

    match kind {
        "git_hint" => {
            let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
            json!({ "content": git_approval_hint(content, has_git_diag) })
        }
        "delegate_verdict" => {
            let verdict = payload.get("verdict").and_then(Value::as_object);
            let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("");
            let approve = verdict
                .and_then(|v| v.get("approve"))
                .and_then(Value::as_bool);
            let reason_raw = verdict
                .and_then(|v| v.get("reason"))
                .filter(|v| py_truthy(v))
                .map(value_str)
                .unwrap_or_default();
            match approve {
                Some(true) => {
                    let reason_300 = first_n_chars(&reason_raw, 300);
                    let reason_160 = first_n_chars(
                        &verdict
                            .and_then(|v| v.get("reason"))
                            .map(value_str)
                            .unwrap_or_else(|| "None".into()),
                        160,
                    );
                    json!({
                        "decision": "approve",
                        "authority": "agent_adjudicator",
                        "approval_delegate": {
                            "decision": "approved",
                            "reason": reason_300,
                            "authority": "agent_adjudicator",
                        },
                        "log_approved": format!("[Task {tid}] {fn_name} approved by adjudicator: {reason_160}"),
                        "log_bind_failed": format!("[Task {tid}] adjudicator approve for {fn_name} could not bind a receipt — human gate decides"),
                    })
                }
                Some(false) => {
                    let display_reason = if reason_raw.is_empty() {
                        "denied by policy".to_string()
                    } else {
                        reason_raw
                    };
                    let reject_content = format!(
                        "⚠️ Approval delegate denied this {fn_name} call: {display_reason}. You may adjust the call to fit the policy, update the policy with set_approval_delegate, or let it reach the human gate by clearing the delegate first."
                    );
                    json!({
                        "decision": "deny",
                        "reject_content": reject_content,
                        "rejection_descriptor": {
                            "kind": "approval_denied",
                            "tool": fn_name,
                            "authority": "agent_adjudicator",
                        },
                        "retryable": true,
                    })
                }
                None => json!({ "decision": "fallthrough" }),
            }
        }
        "human_denied" => {
            let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
            let reject_content = git_approval_hint(content, has_git_diag);
            let mut desc = Map::new();
            desc.insert("kind".into(), Value::String("approval_denied".into()));
            desc.insert("tool".into(), Value::String(fn_name.to_string()));
            if let Some(gd) = git_diag {
                desc.insert("gitDiagnostics".into(), gd.clone());
            }
            let reason = if reject_content.is_empty() {
                "User rejected the tool call.".to_string()
            } else {
                reject_content.clone()
            };
            json!({
                "reject_content": reject_content,
                "rejection_descriptor": Value::Object(desc),
                "reason": reason,
                "retryable": true,
            })
        }
        "git_guard" => {
            let refusal = payload.get("refusal").and_then(Value::as_str).unwrap_or("");
            json!({
                "reject_content": refusal,
                "rejection_descriptor": {
                    "kind": "git_guard",
                    "tool": fn_name,
                    "condition": "active_project_presence_settled",
                    "gitDiagnostics": payload.get("refusal_diagnostics").cloned().unwrap_or(Value::Null),
                    "retryPolicy": {
                        "mode": "after_condition_change",
                        "automatic": false,
                    },
                },
                "reason": refusal,
                "retryable": true,
            })
        }
        _ => json!({ "reject_content": "" }),
    }
}

/// Pure logic of `_apply_round_aggregate_budget` (both prepare and apply phases).
pub fn plan_aggregate_budget_updates(payload: &Value) -> Value {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("apply");

    if phase == "prepare" {
        let mut contract = payload
            .get("result_contract")
            .and_then(Value::as_str)
            .unwrap_or("legacy")
            .to_string();
        let any_canonical = payload
            .get("any_requires_canonical")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if any_canonical {
            contract = "v2".into();
        }
        let round_results = payload
            .get("round_results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let empty_env = Map::new();
        let pending_envelopes = payload
            .get("pending_envelopes")
            .and_then(Value::as_object)
            .unwrap_or(&empty_env);
        let mut aggregate_results = Map::new();
        let mut original_chars = Map::new();
        for item in round_results {
            let Some(arr) = item.as_array() else {
                continue;
            };
            if arr.len() < 3 {
                continue;
            }
            let Some(tc_id) = arr[0].as_str() else {
                continue;
            };
            let Some(content) = arr[1].as_str() else {
                continue;
            };
            let tool_name = arr[2].as_str().unwrap_or("");
            let agg_val = if contract == "v2" {
                pending_envelopes
                    .get(tc_id)
                    .cloned()
                    .unwrap_or_else(|| Value::String(content.to_string()))
            } else {
                Value::String(content.to_string())
            };
            aggregate_results.insert(tc_id.into(), json!([agg_val, tool_name, tc_id]));
            original_chars.insert(tc_id.into(), json!(content.chars().count()));
        }
        return json!({
            "result_contract": contract,
            "aggregate_results": Value::Object(aggregate_results),
            "original_chars_by_call_id": Value::Object(original_chars),
        });
    }

    // phase == "apply" for one message update
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let entry_round_num = payload
        .get("entry_round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let existing_content = payload.get("existing_content").unwrap_or(&Value::Null);
    let new_content_val = payload.get("new_content").unwrap_or(&Value::Null);
    let new_internal = payload
        .get("new_internal_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let original_chars = payload
        .get("original_chars")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tool_tokens = payload
        .get("tool_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let evidence = payload
        .get("tool_result_evidence")
        .and_then(Value::as_object)
        .cloned();

    let existing_text: Option<&Value> = match existing_content {
        Value::Array(blocks) => blocks.iter().rev().find_map(|b| {
            let o = b.as_object()?;
            if o.get("type").and_then(Value::as_str) == Some("text") {
                o.get("text")
            } else {
                None
            }
        }),
        other => Some(other),
    };

    let unchanged = new_content_val == existing_content
        || existing_text.is_some_and(|et| et == new_content_val);
    if unchanged {
        return json!({ "changed": false });
    }

    let (next_message_content, update_model_content) =
        if let (Value::Array(blocks), Value::String(new_str)) = (existing_content, new_content_val)
        {
            let mut kept: Vec<Value> = blocks
                .iter()
                .filter(|b| {
                    !b.as_object()
                        .is_some_and(|o| o.get("type").and_then(Value::as_str) == Some("text"))
                })
                .cloned()
                .collect();
            kept.push(json!({ "type": "text", "text": new_str }));
            (Value::Array(kept), true)
        } else {
            (new_content_val.clone(), false)
        };

    let content_text = match new_content_val {
        Value::String(s) => s.clone(),
        other => value_str(other),
    };
    let compacted_chars = content_text.chars().count() as i64;
    let spilled_artifact_ref = extract_spilled_artifact_ref(new_internal);

    let mut compacted_event = json!({
        "roundNum": entry_round_num,
        "toolCallId": tool_call_id,
        "toolName": tool_name,
        "compactionLayer": "L0",
        "compactedFromChars": original_chars,
        "compactedToChars": compacted_chars,
        "toolTokens": tool_tokens,
        "compactedContent": content_text,
    });
    if let Some(ev) = evidence {
        compacted_event
            .as_object_mut()
            .unwrap()
            .insert("toolResultEvidence".into(), Value::Object(ev));
    }

    let pct_str = if original_chars != 0 {
        let pct = (compacted_chars as f64 / original_chars as f64 - 1.0) * 100.0;
        let rounded = py_round_i64(pct);
        if rounded >= 0 {
            format!("+{rounded}")
        } else {
            format!("{rounded}")
        }
    } else {
        "+0".to_string()
    };
    let tc_disp = if tool_call_id.is_empty() {
        "?"
    } else {
        tool_call_id
    };
    let tn_disp = if tool_name.is_empty() { "?" } else { tool_name };
    let log_message = format!(
        "[L0] tool_compacted emitted: tc_id={tc_disp} tool={tn_disp} round={entry_round_num} {original_chars}ch→{compacted_chars}ch ({pct_str}% chars)"
    );

    json!({
        "changed": true,
        "message_content": next_message_content,
        "update_tool_model_content": update_model_content,
        "content_text": content_text,
        "compacted_chars": compacted_chars,
        "spilled_artifact_ref": spilled_artifact_ref,
        "compacted_event": compacted_event,
        "log_message": log_message,
    })
}

/// Pure message & multimodal block builder for `_append_ordered_tool_replay`.
pub fn plan_ordered_tool_replay(payload: &Value) -> Value {
    let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
    let caller = payload.get("caller").and_then(Value::as_object);
    let content = payload.get("content").cloned().unwrap_or(Value::Null);
    let gw_media_refs: Vec<String> = payload
        .get("gw_media_refs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let has_tool_model_content = payload
        .get("has_tool_model_content")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = payload
        .get("verdict")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            payload
                .get("round_status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("done");

    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("tool".into()));
    msg.insert("tool_call_id".into(), Value::String(tc_id.to_string()));

    let mut new_tool_model_content = Value::Null;
    if !gw_media_refs.is_empty() {
        let mut blocks: Vec<Value> = gw_media_refs
            .iter()
            .map(|r| json!({ "type": "image_url", "image_url": { "url": r } }))
            .collect();
        blocks.push(json!({ "type": "text", "text": value_str(&content) }));
        msg.insert("content".into(), Value::Array(blocks.clone()));
        msg.insert("_modelImageSources".into(), json!(gw_media_refs));
        if !has_tool_model_content {
            new_tool_model_content = Value::Array(blocks);
        }
    } else {
        msg.insert("content".into(), content);
    }

    if let Some(c) = caller {
        msg.insert("caller".into(), Value::Object(c.clone()));
    }

    let is_program_caller =
        caller.and_then(|c| c.get("type")).and_then(Value::as_str) == Some("program");

    json!({
        "tool_message": Value::Object(msg),
        "new_tool_model_content": new_tool_model_content,
        "settle_program_call": is_program_caller,
        "program_status": status,
    })
}

/// Unified 4-lane builder for `_authority_stops_tool_call`.
pub fn plan_authority_rejection(payload: &Value) -> Value {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("");

    let multi_agent_name = payload
        .get("blocked_multi_agent")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !multi_agent_name.is_empty() {
        let blocked = "Tool call rejected: native Multi-agent subagents are read-only. Return the finding to /root; only the root agent may request a state-changing action.";
        return json!({
            "stopped": true,
            "content": blocked,
            "descriptor": {
                "kind": "multi_agent_read_only",
                "agent": multi_agent_name,
                "tool": fn_name,
            },
            "retryable": false,
            "audit_outcome": true,
            "log_level": "warning",
            "log_message": format!("[Task {tid}] Rejected Multi-agent subagent write: agent={multi_agent_name} tool={fn_name}"),
        });
    }

    let coord_denial = payload
        .get("coordinator_denial")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !coord_denial.is_empty() {
        return json!({
            "stopped": true,
            "content": coord_denial,
            "descriptor": {
                "kind": "coordinator_dispatch_only",
                "tool": fn_name,
            },
            "retryable": false,
            "audit_outcome": false,
            "log_level": null,
            "log_message": null,
        });
    }

    let delegate_denial = payload
        .get("delegate_denial")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !delegate_denial.is_empty() {
        return json!({
            "stopped": true,
            "content": delegate_denial,
            "descriptor": {
                "kind": "delegate_orchestration_only",
                "tool": fn_name,
            },
            "retryable": false,
            "audit_outcome": false,
            "log_level": null,
            "log_message": null,
        });
    }

    let plan_denial = payload
        .get("plan_mode_denial")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !plan_denial.is_empty() {
        return json!({
            "stopped": true,
            "content": plan_denial,
            "descriptor": {
                "kind": "plan_mode_read_only",
                "tool": fn_name,
            },
            "retryable": false,
            "audit_outcome": false,
            "log_level": "info",
            "log_message": format!("[Task {tid}] Plan Mode rejected mutating tool call: {fn_name}"),
        });
    }

    json!({ "stopped": false })
}

/// `_mint_fresh_call_id` + `_repair_current_tool_call_identity`.
pub fn plan_call_id_repair(payload: &Value) -> Value {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut tc_id = payload
        .get("tc_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("");
    let historical_used = str_set(payload.get("historical_used_ids"));
    let mut used_ids = str_set(payload.get("used_ids"));
    let claimed_ids = str_set(payload.get("claimed_ids"));
    let receipts = payload.get("receipts").and_then(Value::as_object);
    let direct_receipt = payload.get("receipt").and_then(Value::as_object);
    let random_hexes: Vec<String> = payload
        .get("random_hexes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let mut hex_cursor = 0usize;
    let mut minted_ids: Vec<String> = Vec::new();
    let mut mint_next = |preferred: &str, used: &mut HashSet<String>| -> String {
        let base = if preferred.is_empty() {
            "call"
        } else {
            preferred
        };
        let mut fallback_counter = 0u64;
        loop {
            let token = if hex_cursor < random_hexes.len() {
                let t = random_hexes[hex_cursor].clone();
                hex_cursor += 1;
                t
            } else {
                fallback_counter += 1;
                format!("{:08x}", fallback_counter)
            };
            let suffix = format!("r{round_num}_{token}");
            let candidate = portable_tool_call_id(base, &suffix);
            if !used.contains(&candidate) {
                used.insert(candidate.clone());
                minted_ids.push(candidate.clone());
                return candidate;
            }
        }
    };

    let mut logs: Vec<Value> = Vec::new();
    let mut pop_settled_id: Option<String> = None;
    let mut store_reissued_receipt: Option<Value> = None;
    let mut changed = false;

    if historical_used.contains(&tc_id) {
        let call_signature = call_id_signature(fn_name, &fn_args);
        let receipt = direct_receipt.or_else(|| {
            receipts
                .and_then(|r| r.get(&tc_id))
                .and_then(Value::as_object)
        });
        let exact_reemit = receipt.is_some_and(|r| {
            r.get("signature").and_then(Value::as_str) == Some(call_signature.as_str())
                && r.get("name").and_then(Value::as_str) == Some(fn_name)
        });
        let original_id = tc_id.clone();
        pop_settled_id = Some(original_id.clone());
        tc_id = mint_next(&original_id, &mut used_ids);
        changed = true;
        store_reissued_receipt = Some(json!({
            "call_id": original_id,
            "receipt": {
                "signature": call_signature,
                "name": fn_name,
                "status": "reissued",
            },
        }));
        let orig_short = first_n_chars(&original_id, 12);
        let new_short = last_n_chars(&tc_id, 12);
        if exact_reemit {
            logs.push(json!({
                "level": "info",
                "message": format!(
                    "[Task {tid}] call_id re-emit: {fn_name} id={orig_short} re-issued with identical args — reminted unique id={new_short} and executing LIVE (no receipt replay)"
                ),
            }));
        } else if receipt.is_some() {
            logs.push(json!({
                "level": "warning",
                "message": format!(
                    "[Task {tid}] call_id CONFLICT: {fn_name} id={orig_short} recycled with new args — reminted unique id={new_short} and executing as a fresh call"
                ),
            }));
        } else {
            logs.push(json!({
                "level": "warning",
                "message": format!(
                    "[Task {tid}] historical call_id reuse: {fn_name} id={orig_short} had no retained signature receipt — reminted unique id={new_short} and executing LIVE"
                ),
            }));
        }
    }

    if claimed_ids.contains(&tc_id) {
        let conflicting_id = tc_id.clone();
        tc_id = mint_next(&conflicting_id, &mut used_ids);
        changed = true;
        let conf_short = first_n_chars(&conflicting_id, 12);
        let new_short = last_n_chars(&tc_id, 12);
        logs.push(json!({
            "level": "warning",
            "message": format!(
                "[Task {tid}] duplicate in-batch call_id: {fn_name} id={conf_short} reminted as {new_short} for an independent response occurrence"
            ),
        }));
    }

    json!({
        "tc_id": tc_id,
        "changed": changed,
        "minted_ids": minted_ids,
        "pop_settled_id": pop_settled_id,
        "store_reissued_receipt": store_reissued_receipt,
        "logs": logs,
    })
}

/// Data-URI header extraction & ordinal ref/budget projection for `_prepare_screenshot_replay`.
pub fn plan_screenshot_replay_projection(payload: &Value) -> Value {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("project");
    let blocks = payload
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if phase == "extract_payloads" {
        let mut payloads: Vec<Value> = Vec::new();
        for blk in blocks {
            if blk.get("type").and_then(Value::as_str) == Some("image_url") {
                if let Some(url) = blk
                    .get("image_url")
                    .and_then(Value::as_object)
                    .and_then(|iu| iu.get("url"))
                    .and_then(Value::as_str)
                {
                    if let Some((header, encoded)) = url.split_once(',') {
                        let mime = header
                            .get(5..)
                            .unwrap_or("")
                            .split(';')
                            .next()
                            .unwrap_or("");
                        payloads.push(json!({
                            "mimeType": mime,
                            "data": encoded,
                        }));
                    }
                }
            }
        }
        return json!({ "payloads": payloads });
    }

    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
    let max_single = payload
        .get("max_single_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(256 * 1024);
    let max_turn = payload
        .get("max_turn_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(1024 * 1024);
    let mut inline_used = payload
        .get("inline_used_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut refs_by_ordinal: BTreeMap<i64, String> = BTreeMap::new();
    if let Some(images) = payload.get("tool_model_images").and_then(Value::as_array) {
        for ref_v in images {
            let Some(ref_obj) = ref_v.as_object() else {
                continue;
            };
            if ref_obj.get("toolCallId").and_then(Value::as_str) == Some(call_id)
                && ref_obj.get("sourceTool").and_then(Value::as_str) == Some(tool_name)
            {
                if let (Some(ord), Some(att)) = (
                    ref_obj.get("sourceOrdinal").and_then(Value::as_i64),
                    ref_obj.get("attachmentId").and_then(Value::as_str),
                ) {
                    refs_by_ordinal.insert(ord, att.to_string());
                }
            }
        }
    }

    let mut projected: Vec<Value> = Vec::new();
    let mut live_projected: Vec<Value> = Vec::new();
    let mut replay_sources: Vec<String> = Vec::new();
    let mut ordinal = 0i64;
    for blk in blocks {
        if blk.get("type").and_then(Value::as_str) != Some("image_url") {
            projected.push(blk.clone());
            live_projected.push(blk.clone());
            continue;
        }
        if let Some(att_id) = refs_by_ordinal.get(&ordinal) {
            let media_url = format!("tofu-media:{att_id}");
            projected.push(json!({
                "type": "image_url",
                "image_url": { "url": media_url },
            }));
            replay_sources.push(media_url);
            live_projected.push(blk.clone());
        } else {
            let url = blk
                .get("image_url")
                .and_then(Value::as_object)
                .and_then(|iu| iu.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let encoded_bytes = if (url.chars().count() as i64) <= max_single {
                url.len() as i64
            } else {
                max_single + 1
            };
            if encoded_bytes <= max_single && inline_used + encoded_bytes <= max_turn {
                inline_used += encoded_bytes;
                projected.push(blk.clone());
            } else {
                projected.push(json!({
                    "type": "text",
                    "text": COLD_REPLAY_IMAGE_FALLBACK,
                }));
            }
            live_projected.push(blk.clone());
        }
        ordinal += 1;
    }

    json!({
        "projected": projected,
        "live_projected": live_projected,
        "replay_sources": replay_sources,
        "inline_used_bytes": inline_used,
    })
}

/// Pure error-meta / `run_command`/`code_exec` `notRun` card shaping / `TOOL_RESULT` event construction.
pub fn plan_parse_and_hook_rejection(payload: &Value) -> Value {
    let lane = payload.get("lane").and_then(Value::as_str).unwrap_or("");
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let rn = payload.get("rn").and_then(Value::as_i64).unwrap_or(0);
    let empty_map = Map::new();
    let round_entry = payload
        .get("round_entry")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let fn_args = payload
        .get("fn_args")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let copy_round_ids = |ev: &mut Map<String, Value>| {
        for key in ["taskId", "attemptId", "llmRound"] {
            if let Some(v) = round_entry.get(key).filter(|v| !v.is_null()) {
                ev.insert(key.into(), v.clone());
            }
        }
    };

    match lane {
        "dispatch_contract" => {
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let ce = payload
                .get("contract_error")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            json!({
                "descriptor": {
                    "kind": "tool_contract_invalid",
                    "tool": fn_name,
                    "code": ce.get("code").cloned().unwrap_or(Value::Null),
                    "path": ce.get("path").cloned().unwrap_or(Value::Null),
                    "reason": reason,
                    "retryable": ce.get("retryable").cloned().unwrap_or(Value::Bool(false)),
                },
                "reason": reason,
            })
        }
        "parse_rejection" => {
            let parse_err = payload
                .get("parse_err")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rejected = payload.get("rejected").filter(|v| py_truthy(v));
            let contract_error = round_entry.get("_contractError").filter(|v| py_truthy(v));
            let mut err_meta = Map::new();
            err_meta.insert("type".into(), Value::String("error".into()));
            err_meta.insert("content".into(), Value::String(parse_err.to_string()));
            err_meta.insert("toolName".into(), Value::String(fn_name.to_string()));
            let use_rejected_event = rejected.is_some() || contract_error.is_some();
            if let Some(ce) = contract_error {
                err_meta.insert("contractError".into(), ce.clone());
            }
            let query = round_entry
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or(fn_name);
            let mut event = Map::new();
            if use_rejected_event {
                event.insert("roundNum".into(), json!(rn));
                event.insert(
                    "toolCallId".into(),
                    Value::String(
                        round_entry
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                );
                event.insert("toolName".into(), Value::String(fn_name.to_string()));
                event.insert("query".into(), Value::String(query.to_string()));
                event.insert("status".into(), Value::String("rejected".into()));
                copy_round_ids(&mut event);
                if let Some(ce) = contract_error {
                    event.insert("_contractError".into(), ce.clone());
                }
            }
            let terminal_status = if use_rejected_event {
                "rejected"
            } else {
                round_entry
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("rejected")
            };
            json!({
                "use_rejected_event": use_rejected_event,
                "err_meta": Value::Object(err_meta),
                "event_fields": if use_rejected_event { Value::Object(event) } else { Value::Null },
                "query_override": query,
                "terminal_status": terminal_status,
            })
        }
        "pre_hook_block" => {
            let message = payload
                .get("hook_message")
                .and_then(Value::as_str)
                .unwrap_or("");
            let recovery = payload
                .get("additional_context")
                .and_then(Value::as_str)
                .unwrap_or("");
            let blocked_content = if recovery.is_empty() {
                format!("Tool blocked by pre-execution hook: {message}")
            } else {
                format!("Tool blocked by pre-execution hook: {message}\n\n{recovery}")
            };
            let mut block_meta = Map::new();
            block_meta.insert("type".into(), Value::String("error".into()));
            block_meta.insert("content".into(), Value::String(blocked_content.clone()));
            block_meta.insert("toolName".into(), Value::String(fn_name.to_string()));
            block_meta.insert("source".into(), Value::String("Blocked".into()));
            block_meta.insert("snippet".into(), Value::String(message.to_string()));
            block_meta.insert("badge".into(), Value::String("blocked".into()));
            if matches!(fn_name, "run_command" | "code_exec") {
                let cmd = fn_args
                    .get("command")
                    .filter(|v| py_truthy(v))
                    .map(value_str)
                    .or_else(|| {
                        round_entry
                            .get("query")
                            .filter(|v| py_truthy(v))
                            .map(value_str)
                    })
                    .unwrap_or_default();
                block_meta.insert("command".into(), Value::String(cmd));
                block_meta.insert("notRun".into(), Value::Bool(true));
                block_meta.insert("exitCode".into(), Value::String("not-run".into()));
                block_meta.insert("reason".into(), Value::String(blocked_content.clone()));
            }
            let query = round_entry
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or(fn_name);
            let mut event = Map::new();
            event.insert("roundNum".into(), json!(rn));
            event.insert(
                "toolCallId".into(),
                Value::String(
                    round_entry
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
            );
            event.insert("toolName".into(), Value::String(fn_name.to_string()));
            event.insert("query".into(), Value::String(query.to_string()));
            event.insert("status".into(), Value::String("rejected".into()));
            copy_round_ids(&mut event);

            json!({
                "blocked_content": blocked_content,
                "descriptor": {
                    "kind": "pre_execution_hook",
                    "tool": fn_name,
                },
                "retryable": !recovery.is_empty(),
                "block_meta": Value::Object(block_meta),
                "event_fields": Value::Object(event),
            })
        }
        _ => json!({}),
    }
}

/// `_unbounded_occurrence` + `_unbounded_call`.
pub fn is_unbounded_occurrence(payload: &Value) -> bool {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let write_tools = str_set(payload.get("write_tools"));
    let exempt_wait = payload
        .get("is_exempt_wait")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let check_one = |n: &str, ex: bool| -> bool {
        write_tools.contains(n) || ORDERED_STATE_TOOLS.contains(&n) || ex
    };
    if check_one(name, exempt_wait) {
        return true;
    }
    if let Some(calls) = payload.get("calls").and_then(Value::as_array) {
        for c in calls {
            if let Some(co) = c.as_object() {
                let cn = co.get("name").and_then(Value::as_str).unwrap_or("");
                let c_ex = co
                    .get("is_exempt_wait")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if check_one(cn, c_ex) {
                    return true;
                }
            }
        }
    }
    false
}

/// `_post_tool_snapshot_enabled`.
pub fn post_tool_snapshot_enabled(payload: &Value) -> bool {
    let raw = payload
        .get("env_value")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(raw.as_str(), "1" | "true" | "on" | "yes") {
        return true;
    }
    if matches!(raw.as_str(), "0" | "false" | "off" | "no") {
        return false;
    }
    payload
        .get("attended")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || payload
            .get("has_event_sink")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// `_bounded_tool_env_int`.
pub fn bounded_env_int(payload: &Value) -> Value {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let default = payload.get("default").and_then(Value::as_i64).unwrap_or(0);
    let minimum = payload.get("minimum").and_then(Value::as_i64).unwrap_or(0);
    let maximum = payload
        .get("maximum")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);

    let (val, warning) = if raw.is_empty() {
        (default, None)
    } else {
        match raw.trim().parse::<i64>() {
            Ok(v) => (v, None),
            Err(_) => (
                default,
                Some(format!(
                    "[ToolPipeline] invalid {name}='{raw}'; using {default}"
                )),
            ),
        }
    };
    json!({
        "value": val.clamp(minimum, maximum),
        "warning": warning,
    })
}

/// `_record_round_search_evidence` filter.
pub fn collect_search_evidence_texts(payload: &Value) -> Value {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut texts: Vec<Value> = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let fn_name = obj.get("fn_name").and_then(Value::as_str).unwrap_or("");
        let is_search = obj
            .get("is_search")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_verdict = obj
            .get("verdict")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        let settled = obj.get("tool_content").and_then(Value::as_str);
        if SEARCH_EVIDENCE_TOOLS.contains(&fn_name) && is_search && !has_verdict && status == "done"
        {
            if let Some(text) = settled {
                texts.push(Value::String(text.to_string()));
            }
        }
    }
    Value::Array(texts)
}

// ── 2. `_parse.py`: Preflight & Unified Stamping ────────────────────────────

pub fn plan_parse_tool_calls_preflight(payload: &Value) -> Value {
    let empty_map = Map::new();
    let msg = payload
        .get("assistant_msg")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let tool_calls: Vec<Value> = match msg.get("tool_calls") {
        Some(Value::Array(arr)) => arr.clone(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![other.clone()],
    };
    let model_text = msg
        .get("content")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let thinking = msg
        .get("reasoning_content")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let signature = msg
        .get("thinking_signature")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let responses_items = msg
        .get("_responses_items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let anthropic_blocks = msg
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Also extract _declared_mcp_tool_names
    let mut declared_mcp: BTreeSet<String> = BTreeSet::new();
    if let Some(schemas) = payload.get("tool_schema").and_then(Value::as_array) {
        for sc in schemas {
            if let Some(name) = sc
                .as_object()
                .and_then(|o| o.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                if name.starts_with("mcp__") {
                    declared_mcp.insert(name.to_string());
                }
            }
        }
    }
    if let Some(entries) = payload.get("disclosed_entries").and_then(Value::as_array) {
        for e in entries {
            if let Some(name) = e.get("name").and_then(Value::as_str) {
                if name.starts_with("mcp__") {
                    declared_mcp.insert(name.to_string());
                }
            }
        }
    }

    let has_round_thinking = !model_text.is_empty()
        || !thinking.is_empty()
        || !signature.is_empty()
        || !responses_items.is_empty()
        || !anthropic_blocks.is_empty();

    json!({
        "tool_calls": tool_calls,
        "model_text": model_text,
        "thinking": thinking,
        "signature": signature,
        "responses_items": responses_items,
        "anthropic_blocks": anthropic_blocks,
        "has_round_thinking": has_round_thinking,
        "declared_mcp": declared_mcp.into_iter().collect::<Vec<_>>(),
    })
}

/// Unifies all 3 duplicated `round_entry` + `event_payload` stamping blocks in `_parse.py`.
pub fn plan_tool_round_stamps(payload: &Value) -> Value {
    let empty_map = Map::new();
    let tc = payload
        .get("tc")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let existing_source = payload
        .get("existing_source")
        .and_then(Value::as_str)
        .unwrap_or("");
    let include_event = payload
        .get("include_event")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_num = payload.get("round_num").and_then(Value::as_i64);
    let is_rejected = payload
        .get("is_rejected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let repair_summary = payload.get("repair_summary").filter(|v| py_truthy(v));
    let contract_error = payload.get("contract_error").filter(|v| py_truthy(v));
    let round_state = payload.get("round_state").and_then(Value::as_object);

    let mut round_patches = Map::new();
    let mut event_patches = Map::new();

    if let Some(rn) = round_num {
        round_patches.insert("llmRound".into(), json!(rn));
        if include_event {
            event_patches.insert("llmRound".into(), json!(rn));
        }
    }

    let source = tc
        .get("source")
        .filter(|v| py_truthy(v))
        .map(value_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if !existing_source.is_empty() {
                Some(existing_source.to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "native_direct".into());
    round_patches.insert("source".into(), Value::String(source.clone()));
    if include_event {
        event_patches.insert("source".into(), Value::String(source));
    }

    let mut parent_id = tc
        .get("_presentationParentToolCallId")
        .filter(|v| py_truthy(v))
        .map(value_str)
        .unwrap_or_default();
    if let Some(caller) = tc.get("caller").and_then(Value::as_object) {
        round_patches.insert("caller".into(), Value::Object(caller.clone()));
        if include_event {
            event_patches.insert("caller".into(), Value::Object(caller.clone()));
        }
        if caller.get("type").and_then(Value::as_str) == Some("program") {
            if let Some(cid) = caller.get("caller_id").filter(|v| py_truthy(v)) {
                round_patches.insert("_programCallId".into(), cid.clone());
                if include_event {
                    event_patches.insert("programCallId".into(), cid.clone());
                }
                if parent_id.is_empty() {
                    parent_id = value_str(cid);
                }
            }
        }
    }
    if !parent_id.is_empty() {
        round_patches.insert("parentToolCallId".into(), Value::String(parent_id.clone()));
        if include_event {
            event_patches.insert("parentToolCallId".into(), Value::String(parent_id));
        }
    }

    if let Some(rs) = repair_summary {
        round_patches.insert("_repaired".into(), rs.clone());
        if include_event {
            event_patches.insert("_repaired".into(), rs.clone());
        }
    }
    if is_rejected || contract_error.is_some() {
        round_patches.insert("status".into(), Value::String("rejected".into()));
        if include_event {
            event_patches.insert("status".into(), Value::String("rejected".into()));
        }
    }
    if let Some(ce) = contract_error {
        round_patches.insert("_contractError".into(), ce.clone());
        if include_event {
            event_patches.insert("_contractError".into(), ce.clone());
        }
    }

    if let Some(st) = round_state {
        if let Some(mt) = st
            .get("model_text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            round_patches.insert(
                "assistantModelContent".into(),
                Value::String(mt.to_string()),
            );
        }
        if let Some(pt) = st
            .get("public_text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            round_patches.insert("assistantContent".into(), Value::String(pt.to_string()));
            if include_event {
                event_patches.insert("assistantContent".into(), Value::String(pt.to_string()));
            }
        }
        if let Some(th) = st
            .get("thinking")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            round_patches.insert("thinking".into(), Value::String(th.to_string()));
            if include_event {
                event_patches.insert("thinking".into(), Value::String(th.to_string()));
            }
        }
        if let Some(sig) = st
            .get("signature")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            round_patches.insert("thinkingSignature".into(), Value::String(sig.to_string()));
            if include_event {
                event_patches.insert("thinkingSignature".into(), Value::String(sig.to_string()));
            }
        }
        if let Some(ri) = st
            .get("responses_items")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            round_patches.insert("_responsesItems".into(), Value::Array(ri.clone()));
        }
        if let Some(ab) = st
            .get("anthropic_blocks")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            round_patches.insert("_anthropicContentBlocks".into(), Value::Array(ab.clone()));
        }
    }

    if let Some(ec) = tc.get("extra_content").filter(|v| py_truthy(v)) {
        round_patches.insert("extraContent".into(), ec.clone());
        if include_event {
            event_patches.insert("extraContent".into(), ec.clone());
        }
    }

    json!({
        "round_patches": Value::Object(round_patches),
        "event_patches": Value::Object(event_patches),
    })
}

// ── 3. `_flags.py`: Cache Trim, Invalidation, Unpack, Partitions ────────────

pub fn plan_cache_trim(payload: &Value) -> Value {
    let keys: Vec<String> = payload
        .get("keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let previous = payload
        .get("previous_evictions")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let tag = payload
        .get("log_tag")
        .and_then(Value::as_str)
        .unwrap_or("DedupCache");

    let evict_count = keys.len().saturating_sub(capacity);
    let evict_keys: Vec<String> = keys.into_iter().take(evict_count).collect();
    if evict_count == 0 {
        return json!({
            "evict_keys": [],
            "evicted": 0,
            "total_evictions": previous,
            "log_message": null,
        });
    }
    let total = (previous + evict_count as i64).min(1_000_000_000);
    let is_pow2 = total == 1 || (total > 0 && (total & (total - 1)) == 0);
    let log_message = if is_pow2 {
        Some(format!(
            "[{tag}] task={task_id} evicted={evict_count} total_evictions={total} capacity={capacity}"
        ))
    } else {
        None
    };
    json!({
        "evict_keys": evict_keys,
        "evicted": evict_count,
        "total_evictions": total,
        "log_message": log_message,
    })
}

pub fn plan_project_cache_invalidation(payload: &Value) -> Value {
    let keys = payload
        .get("keys")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let trigger = payload
        .get("trigger")
        .and_then(Value::as_str)
        .unwrap_or("write_op");

    let mut stale_keys: Vec<String> = Vec::new();
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for kv in keys {
        let Some(k) = kv.as_str() else {
            continue;
        };
        let tool_name = k.split("::").next().unwrap_or("");
        if PROJECT_CACHEABLE_TOOLS.contains(&tool_name) {
            stale_keys.push(k.to_string());
            *counts.entry(tool_name.to_string()).or_insert(0) += 1;
        }
    }
    let log_message = if !stale_keys.is_empty() {
        let breakdown = counts
            .iter()
            .map(|(n, c)| format!("{n}={c}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "[DedupInvalidate] {} entries invalidated by {trigger}: {breakdown}",
            stale_keys.len()
        ))
    } else {
        None
    };
    json!({
        "stale_keys": stale_keys,
        "log_message": log_message,
    })
}

pub fn unpack_cache_entry(payload: &Value) -> Value {
    let is_seq = payload
        .get("is_sequence")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let type_name = payload
        .get("type_name")
        .and_then(Value::as_str)
        .unwrap_or("object");
    let is_str_or_dict = payload
        .get("is_str_or_dict")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if !is_seq {
        let (log_level, log_message) = if is_str_or_dict {
            (
                "debug",
                format!("[Dedup] cache value is {type_name} not tuple — wrapping"),
            )
        } else {
            (
                "warning",
                format!("[Dedup] cache value is unexpected type {type_name} (not tuple/str/dict) — wrapping; model will see str() of it"),
            )
        };
        return json!({
            "slots": [
                payload.get("entry").cloned().unwrap_or(Value::Null),
                false, "dedup", null, null, null, null
            ],
            "projection_items": null,
            "producer_metadata": null,
            "log_level": log_level,
            "log_message": log_message,
        });
    }

    let arr = payload
        .get("entry")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let defaults = [
        Value::Null,
        Value::Bool(false),
        Value::String("dedup".into()),
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
    ];
    let mut slots: Vec<Value> = Vec::with_capacity(7);
    for (i, default_val) in defaults.iter().enumerate() {
        slots.push(arr.get(i).cloned().unwrap_or_else(|| default_val.clone()));
    }
    let projection_items = arr
        .get(7)
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or(Value::Null);
    let producer_metadata = arr
        .get(8)
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let (log_level, log_message) = if arr.len() < 2 || arr.len() > 9 {
        (
            Some("warning"),
            Some(format!(
                "[Dedup] cache entry has unexpected length {}",
                arr.len()
            )),
        )
    } else {
        (None, None)
    };
    json!({
        "slots": slots,
        "projection_items": projection_items,
        "producer_metadata": producer_metadata,
        "log_level": log_level,
        "log_message": log_message,
    })
}

pub fn resolve_task_partitions(payload: &Value) -> Value {
    let mut write: BTreeSet<String> = payload
        .get("base_write_tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_else(|| WRITE_TOOLS_BASE.iter().map(|s| (*s).to_string()).collect());
    let mut idem: BTreeSet<String> = payload
        .get("base_idempotent_tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_else(|| {
            CACHEABLE_TOOLS_BASE
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        });

    if let Some(mcp_safety) = payload.get("mcp_tool_safety").and_then(Value::as_object) {
        for (name, read_only) in mcp_safety {
            if !read_only.as_bool().unwrap_or(false) {
                write.insert(name.clone());
            }
        }
    }
    if let Some(ew) = payload.get("env_write_names").and_then(Value::as_array) {
        for n in ew.iter().filter_map(Value::as_str) {
            write.insert(n.to_string());
        }
    }
    if let Some(ei) = payload
        .get("env_idempotent_names")
        .and_then(Value::as_array)
    {
        for n in ei.iter().filter_map(Value::as_str) {
            idem.insert(n.to_string());
        }
    }
    json!({
        "write_tools": write.into_iter().collect::<Vec<_>>(),
        "idempotent_tools": idem.into_iter().collect::<Vec<_>>(),
    })
}

// ── 4. `_execution.py`: Reusable Receipt, Failure Log, Programmatic Batch ────

pub fn build_reusable_receipt_entry(payload: &Value) -> Value {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let has_write = payload
        .get("has_write")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let empty_map = Map::new();
    let row = payload.get("row").and_then(Value::as_object);
    let cacheable_result = row
        .and_then(|r| r.get("_cacheableResult"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !cacheable_result || (has_write && WRITE_SENSITIVE_READ_TOOLS.contains(&name)) {
        return json!({ "eligible": false });
    }
    let fn_args = payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let cache_key = make_cache_key(name, &fn_args);
    let is_search = payload
        .get("is_search")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = payload.get("content").cloned().unwrap_or(Value::Null);

    let mut display = Value::Null;
    let mut engine_breakdown = Value::Null;
    let mut vertical = Value::Null;
    let mut search_diag = Value::Null;
    let row_obj = row.unwrap_or(&empty_map);

    if matches!(name, "web_search" | "fetch_url") {
        if let Some(r) = row_obj.get("results").filter(|v| py_truthy(v)) {
            display = r.clone();
        }
        engine_breakdown = row_obj
            .get("engineBreakdown")
            .cloned()
            .unwrap_or(Value::Null);
        vertical = row_obj
            .get("vertical")
            .filter(|v| py_truthy(v))
            .or_else(|| row_obj.get("verticals"))
            .cloned()
            .unwrap_or(Value::Null);
        search_diag = row_obj.get("searchDiag").cloned().unwrap_or(Value::Null);
    } else if matches!(name, "read_files" | "inspect_image") {
        if let Some(first) = row_obj
            .get("results")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_object)
        {
            if let Some(uris) = first.get("imageDataUris").filter(|v| py_truthy(v)) {
                display = uris.clone();
            }
        }
    }

    let mut entry = vec![
        content,
        Value::Bool(is_search),
        Value::String("dedup".into()),
        display,
        engine_breakdown,
        vertical,
        search_diag,
    ];
    if let Some(proj) = payload.get("projection_items").filter(|v| !v.is_null()) {
        entry.push(proj.clone());
    }

    json!({
        "eligible": true,
        "cache_key": cache_key,
        "entry": entry,
    })
}

pub fn classify_tool_failure_log(payload: &Value) -> Value {
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let error_type = payload
        .get("error_type")
        .and_then(Value::as_str)
        .unwrap_or("Exception");
    let error_str = payload
        .get("error_str")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_aborted = payload
        .get("is_aborted_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_unknown_root = payload
        .get("is_unknown_workspace_root")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if is_aborted {
        json!({
            "level": "warning",
            "exc_info": false,
            "message": format!(
                "[Task {tid}] conv={conv_id} Tool {name} (tc_id={call_id}) refused at round {round_num}: {error_type}: {error_str}"
            ),
        })
    } else if is_unknown_root {
        json!({
            "level": "info",
            "exc_info": false,
            "message": format!(
                "[Task {tid}] conv={conv_id} Tool {name} (tc_id={call_id}) recoverable workspace-root error returned to LLM at round {round_num}: {error_str}"
            ),
        })
    } else {
        json!({
            "level": "error",
            "exc_info": true,
            "message": format!(
                "[Task {tid}] conv={conv_id} Tool {name} (tc_id={call_id}) execution failed at round {round_num} model={model}"
            ),
        })
    }
}

pub fn is_programmatic_batch(payload: &Value) -> bool {
    let calls = payload
        .get("calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    calls.iter().any(|tc| {
        let Some(o) = tc.as_object() else {
            return false;
        };
        let prog_caller = o
            .get("caller")
            .and_then(Value::as_object)
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            == Some("program");
        let prog_source = matches!(
            o.get("source").and_then(Value::as_str),
            Some("execute_program" | "execute_calls")
        );
        prog_caller || prog_source
    })
}

// ── 5. `_approval.py`: Mint Receipt & Handle Outcome ────────────────────────

pub fn approval_mint_receipt(payload: &Value) -> Value {
    let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
    let authority = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tc_id.is_empty() || !APPROVAL_RECEIPT_AUTHORITIES.contains(&authority) {
        return json!({ "valid": false });
    }
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let existing_keys: Vec<String> = payload
        .get("existing_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let max_cap = payload
        .get("max_receipts")
        .and_then(Value::as_u64)
        .unwrap_or(APPROVAL_RECEIPT_MAX as u64) as usize;
    let evict_count = existing_keys
        .len()
        .saturating_sub(max_cap.saturating_sub(1));
    let evict_keys: Vec<String> = existing_keys.into_iter().take(evict_count).collect();
    let sig = call_id_signature(fn_name, &fn_args);
    json!({
        "valid": true,
        "evict_keys": evict_keys,
        "receipt": {
            "signature": sig,
            "minted_at": now,
            "authority": authority,
        },
    })
}

pub fn approval_plan_handle_outcome(payload: &Value) -> Value {
    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    match mode {
        "child_unavailable" => {
            let content = format!(
                "`{fn_name}` requires human approval unavailable to this invocation. Report the blocked operation to the parent without executing it."
            );
            json!({
                "tool_content": content,
                "descriptor": { "kind": "approval_unavailable", "tool": fn_name },
                "retryable": false,
                "meta_patch": { "badge": "rejected", "writeOk": false },
            })
        }
        "user_rejected" => {
            let content = format!("⚠️ User rejected this {fn_name} operation on {path}.");
            json!({
                "tool_content": content,
                "descriptor": { "kind": "approval_denied", "tool": fn_name },
                "retryable": true,
                "meta_patch": { "badge": "rejected", "writeOk": false },
            })
        }
        _ => json!({}),
    }
}

// ── 6. `_prefetch.py`: Identity Hash ────────────────────────────────────────

pub fn prefetch_identity(payload: &Value) -> Value {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let row_id = payload.get("row_id").and_then(Value::as_i64).unwrap_or(0);
    let identity_fields = payload
        .get("identity_fields")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let sig = call_id_signature(name, &identity_fields);
    json!({
        "identity": sig,
        "cache_key": format!("prefetch-occurrence:{name}::{row_id}"),
    })
}

// ── 7. `_heartbeat.py`: Heartbeat Planning ──────────────────────────────────

pub fn plan_tool_heartbeat(payload: &Value) -> Value {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let t0 = payload.get("t0").and_then(Value::as_f64).unwrap_or(0.0);

    let in_flight: Vec<&Map<String, Value>> = items
        .iter()
        .filter_map(Value::as_object)
        .filter(|it| {
            it.get("has_round_entry")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && matches!(
                    it.get("status").and_then(Value::as_str),
                    None | Some("searching" | "executing")
                )
        })
        .collect();

    let all_exempt = !in_flight.is_empty()
        && in_flight.iter().all(|it| {
            it.get("is_exempt")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });

    if aborted {
        return json!({
            "refresh_dispatch_heartbeat": all_exempt,
            "events": [],
            "emitted": 0,
        });
    }

    let elapsed = (now - t0) as i64;
    let mut events: Vec<Value> = Vec::with_capacity(in_flight.len());
    for it in in_flight {
        let fn_name = it.get("fn_name").and_then(Value::as_str).unwrap_or("");
        let round_num = it.get("round_num").and_then(Value::as_i64).unwrap_or(0);
        let tc_id = it.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
        let display_name = it
            .get("round_tool_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(fn_name);
        let is_exempt = it
            .get("is_exempt")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let label = tool_label(fn_name);
        let mut ev = json!({
            "roundNum": round_num,
            "toolCallId": tc_id,
            "toolName": display_name,
            "detail": format!("{label}… ({elapsed}s)"),
            "elapsed": elapsed,
        });
        if !is_exempt {
            ev.as_object_mut()
                .unwrap()
                .insert("_selfTick".into(), Value::Bool(true));
        }
        events.push(ev);
    }
    let emitted = events.len();
    json!({
        "refresh_dispatch_heartbeat": all_exempt,
        "events": events,
        "emitted": emitted,
    })
}

// ── 8. `_unchanged.py`, `_reuse.py`, `api.py`, `_ordering.py` ───────────────

pub fn unchanged_evict_plan(payload: &Value) -> Value {
    let keys: Vec<String> = payload
        .get("keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let previous = payload
        .get("previous_evictions")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let evict_count = keys.len().saturating_sub(capacity);
    let evict_keys: Vec<String> = keys.into_iter().take(evict_count).collect();
    let total = if evict_count > 0 {
        (previous + evict_count as i64).min(1_000_000_000)
    } else {
        previous
    };
    json!({
        "evict_keys": evict_keys,
        "evicted": evict_count,
        "total_evictions": total,
    })
}

pub fn plan_cache_reuse(payload: &Value) -> Value {
    let unpacked = unpack_cache_entry(payload);
    let slots = unpacked["slots"].as_array().cloned().unwrap_or_default();
    let cached_content = slots.first().cloned().unwrap_or(Value::Null);
    let cached_is_search = slots.get(1).and_then(Value::as_bool).unwrap_or(false);
    let cached_source = slots.get(2).and_then(Value::as_str).unwrap_or("dedup");
    let cached_display = slots.get(3).cloned().unwrap_or(Value::Null);
    let cached_engine_bkdn = slots.get(4).cloned().unwrap_or(Value::Null);
    let cached_vertical = slots.get(5).cloned().unwrap_or(Value::Null);
    let cached_search_diag = slots.get(6).cloned().unwrap_or(Value::Null);
    let is_prefetch = cached_source == "prefetch";

    let is_screenshot = cached_content
        .as_object()
        .and_then(|o| o.get("__screenshot__"))
        .is_some_and(py_truthy);
    let (log_len, log_suffix, dedup_content) = if is_screenshot {
        let sz = cached_content
            .as_object()
            .and_then(|o| o.get("compressedSize"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        (sz, " (image)", cached_content.clone())
    } else {
        let s = match &cached_content {
            Value::String(s) => s.clone(),
            other => value_str(other),
        };
        (s.chars().count() as i64, "", Value::String(s))
    };

    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let hit_log = format!(
        "[Task {tid}] conv={conv_id} {} HIT: {fn_name} with same args at round {round_num} — returning {} result ({log_len} chars{log_suffix}) instead of re-executing",
        if is_prefetch { "PREFETCH" } else { "DEDUP" },
        if is_prefetch { "prefetched" } else { "cached" },
    );

    let presentation = plan_cached_presentation(&json!({
        "fn_name": fn_name,
        "fn_args": payload.get("fn_args").cloned().unwrap_or_else(|| json!({})),
        "is_prefetch": is_prefetch,
        "display": cached_display,
        "engine_breakdown": cached_engine_bkdn,
        "vertical": cached_vertical,
        "search_diag": cached_search_diag,
        "search_projection": payload.get("search_projection").cloned().unwrap_or(Value::Null),
        "round_query": payload.get("round_query").cloned().unwrap_or_else(|| Value::String(fn_name.into())),
    }));

    json!({
        "cached_content": cached_content,
        "dedup_content": dedup_content,
        "is_search": cached_is_search,
        "is_prefetch": is_prefetch,
        "display": cached_display,
        "projection_items": unpacked["projection_items"],
        "producer_metadata": unpacked["producer_metadata"],
        "unpack_log_level": unpacked["log_level"],
        "unpack_log_message": unpacked["log_message"],
        "hit_log_message": hit_log,
        "presentation": presentation,
    })
}

pub fn plan_api_preview_and_withdraw(payload: &Value) -> Result<Value, RpcError> {
    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
    match mode {
        "validate_authorize" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let has_parse_error = payload
                .get("has_parse_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let write_tools = str_set(payload.get("write_tools"));
            let confirm_tools = str_set(payload.get("confirmation_tools"));
            if has_parse_error
                || (!write_tools.contains(fn_name) && !confirm_tools.contains(fn_name))
            {
                return Err(RpcError::value(
                    "Prepared approval requires a declared write occurrence",
                ));
            }
            let auto_val = payload.get("auto_apply");
            let auto_apply = match auto_val {
                None | Some(Value::Null) => true,
                Some(Value::Bool(b)) => *b,
                _ => {
                    return Err(RpcError::value(
                        "Prepared approval requires a boolean Auto mode",
                    ))
                }
            };
            Ok(json!({ "valid": true, "auto_apply": auto_apply }))
        }
        "withdraw" => {
            let status = payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("aborted");
            if !matches!(status, "aborted" | "error") {
                return Err(RpcError::value(
                    "Prepared withdrawal requires abort or failure",
                ));
            }
            let row_status = payload
                .get("row_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let already_terminal = TERMINAL_TOOL_ROUND_STATUSES.contains(&row_status);
            Ok(json!({
                "already_terminal": already_terminal,
                "message": "Tool approval did not reach execution.",
                "meta_patch": { "badge": status, "writeOk": false },
            }))
        }
        "republish_preview" => {
            let empty_map = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            if !row.get("_speculativePresentation").is_some_and(py_truthy) {
                return Ok(json!({ "emit": false }));
            }
            let rn = payload.get("rn").and_then(Value::as_i64).unwrap_or(0);
            let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let mut ev = json!({
                "roundNum": rn,
                "toolCallId": call_id,
                "toolName": fn_name,
                "query": row.get("query").and_then(Value::as_str).unwrap_or(fn_name),
                "results": row.get("results").cloned().unwrap_or_else(|| json!([])),
                "status": "executing",
                "tStart": row.get("tStart").cloned().unwrap_or(Value::Null),
                "tEnd": row.get("tEnd").cloned().unwrap_or(Value::Null),
                "reusedCallIds": [call_id],
                "speculativePreview": true,
            });
            if let Some(ir) = row.get("inspectorRef").and_then(Value::as_object) {
                ev.as_object_mut()
                    .unwrap()
                    .insert("inspectorRef".into(), Value::Object(ir.clone()));
            }
            Ok(json!({ "emit": true, "event_fields": ev }))
        }
        other => Err(RpcError::value(format!("unknown api plan mode: {other}"))),
    }
}

pub fn mutation_paths_clean(payload: &Value) -> Value {
    let empty_map = Map::new();
    let args = payload
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let paths: Vec<Value> = mutation_paths(args)
        .into_iter()
        .map(|raw| {
            let stripped = raw.strip_prefix("file://").unwrap_or(&raw).to_string();
            json!({ "raw": raw, "clean": stripped })
        })
        .collect();
    Value::Array(paths)
}

pub fn dispatch_pipeline_plan(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "dispatch.plan_tool_settlement" => Ok(plan_tool_settlement(payload)),
        "dispatch.plan_cache_sync" => Ok(plan_cache_sync(payload)),
        "dispatch.eval_approval_policy" => Ok(eval_approval_policy(payload)),
        "dispatch.plan_approval_rejection" => Ok(plan_approval_rejection(payload)),
        "dispatch.plan_aggregate_budget_updates" => Ok(plan_aggregate_budget_updates(payload)),
        "dispatch.plan_ordered_tool_replay" => Ok(plan_ordered_tool_replay(payload)),
        "dispatch.plan_authority_rejection" => Ok(plan_authority_rejection(payload)),
        "dispatch.plan_call_id_repair" => Ok(plan_call_id_repair(payload)),
        "dispatch.plan_screenshot_replay_projection" => {
            Ok(plan_screenshot_replay_projection(payload))
        }
        "dispatch.plan_parse_and_hook_rejection" => Ok(plan_parse_and_hook_rejection(payload)),
        "dispatch.is_unbounded_occurrence" => Ok(Value::Bool(is_unbounded_occurrence(payload))),
        "dispatch.post_tool_snapshot_enabled" => {
            Ok(Value::Bool(post_tool_snapshot_enabled(payload)))
        }
        "dispatch.bounded_env_int" => Ok(bounded_env_int(payload)),
        "dispatch.collect_search_evidence_texts" => Ok(collect_search_evidence_texts(payload)),
        "dispatch.plan_parse_tool_calls_preflight" => Ok(plan_parse_tool_calls_preflight(payload)),
        "dispatch.plan_tool_round_stamps" => Ok(plan_tool_round_stamps(payload)),
        "dispatch.plan_cache_trim" => Ok(plan_cache_trim(payload)),
        "dispatch.plan_project_cache_invalidation" => Ok(plan_project_cache_invalidation(payload)),
        "dispatch.unpack_cache_entry" => Ok(unpack_cache_entry(payload)),
        "dispatch.resolve_task_partitions" => Ok(resolve_task_partitions(payload)),
        "dispatch.build_reusable_receipt_entry" => Ok(build_reusable_receipt_entry(payload)),
        "dispatch.classify_tool_failure_log" => Ok(classify_tool_failure_log(payload)),
        "dispatch.is_programmatic_batch" => Ok(Value::Bool(is_programmatic_batch(payload))),
        "dispatch.approval_mint_receipt" => Ok(approval_mint_receipt(payload)),
        "dispatch.approval_plan_handle_outcome" => Ok(approval_plan_handle_outcome(payload)),
        "dispatch.prefetch_identity" => Ok(prefetch_identity(payload)),
        "dispatch.plan_tool_heartbeat" => Ok(plan_tool_heartbeat(payload)),
        "dispatch.unchanged_evict_plan" => Ok(unchanged_evict_plan(payload)),
        "dispatch.plan_cache_reuse" => Ok(plan_cache_reuse(payload)),
        "dispatch.plan_api_preview_and_withdraw" => plan_api_preview_and_withdraw(payload),
        "dispatch.mutation_paths_clean" => Ok(mutation_paths_clean(payload)),
        _ => Err(RpcError::unknown_op(op)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settlement_l0_withholding_and_alias_swap() {
        let internal = r#"{"artifactRef":"tool-result:abc123","preview":"hi"}"#;
        let out = plan_tool_settlement(&json!({
            "fn_name": "read_files",
            "tc_id": "c1",
            "fn_args": {"path": "a.py"},
            "rn": 1,
            "round_entry": {"status": "executing", "tStart": 100},
            "tool_content_is_str": true,
            "tc_content_str": internal,
            "internal_envelope": internal,
            "artifact_alias": "tr:read_files:abc",
            "tool_result_evidence": {"truncated": true},
            "uses_v2_result_contract": true,
            "l0_pre_chars": 5000,
            "tc_tokens": 42,
            "now_ms": 250,
            "is_idempotent": true,
            "producer_cached_chars": 5000,
            "budgeted_content_chars": 60,
        }));
        assert_eq!(out["spilled_artifact_ref"], json!("tool-result:abc123"));
        assert!(out["final_content_str"]
            .as_str()
            .unwrap()
            .contains("\"artifactRef\":\"tr:read_files:abc\""));
        assert_eq!(out["stamp_l0_compaction"], json!(true));
        assert_eq!(out["sync_cache_entry"], json!(true));
        assert_eq!(out["round_patches"]["status"], json!("done"));
        assert_eq!(out["tool_complete_event"]["tStart"], json!(100));
        assert_eq!(out["tool_complete_event"]["tEnd"], json!(250));
    }

    #[test]
    fn approval_policy_matrix_and_call_id_repair() {
        let rej = eval_approval_policy(&json!({
            "fn_name": "run_command",
            "confirmation_tools": ["run_command"],
            "write_tools": ["run_command"],
            "auto_approval_tools": [],
            "attended": false,
            "auto_apply": true,
            "aborted": false,
            "run_command_requires_approval": true,
            "git_approval_diagnostics": {"segments": ["git"]},
        }));
        assert_eq!(rej["action"], json!("reject_unattended"));
        assert!(rej["reject_content"]
            .as_str()
            .unwrap()
            .contains("[git-guard]"));

        let rep = plan_call_id_repair(&json!({
            "fn_name": "read_files",
            "fn_args": {"path": "a.py"},
            "tc_id": "read_files_0",
            "round_num": 2,
            "tid": "t1",
            "historical_used_ids": ["read_files_0"],
            "used_ids": ["read_files_0"],
            "claimed_ids": [],
            "random_hexes": ["deadbeef"],
        }));
        assert_eq!(rep["changed"], json!(true));
        assert_eq!(rep["tc_id"], json!("read_files_0_r2_deadbeef"));
        assert_eq!(rep["logs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn aggregate_budget_preserves_multimodal_images_and_screenshot_projection() {
        let agg = plan_aggregate_budget_updates(&json!({
            "phase": "apply",
            "tool_call_id": "c1",
            "tool_name": "execute",
            "entry_round_num": 1,
            "existing_content": [
                {"type": "image_url", "image_url": {"url": "tofu-media:att1"}},
                {"type": "text", "text": "very long text"}
            ],
            "new_content": "short",
            "original_chars": 100,
            "tool_tokens": 5,
        }));
        assert_eq!(agg["changed"], json!(true));
        assert_eq!(agg["message_content"].as_array().unwrap().len(), 2);
        assert_eq!(
            agg["message_content"][0]["image_url"]["url"],
            json!("tofu-media:att1")
        );
        assert_eq!(agg["message_content"][1]["text"], json!("short"));

        let shot = plan_screenshot_replay_projection(&json!({
            "phase": "project",
            "tool_name": "browser_screenshot",
            "call_id": "c2",
            "blocks": [
                {"type": "text", "text": "captured"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,BBBBBBBBBBBBBBBB"}}
            ],
            "tool_model_images": [
                {"toolCallId": "c2", "sourceTool": "browser_screenshot", "sourceOrdinal": 0, "attachmentId": "att99"}
            ],
            "max_single_bytes": 10,
            "max_turn_bytes": 100,
            "inline_used_bytes": 0,
        }));
        assert_eq!(
            shot["projected"][1]["image_url"]["url"],
            json!("tofu-media:att99")
        );
        assert_eq!(
            shot["projected"][2]["text"],
            json!(COLD_REPLAY_IMAGE_FALLBACK)
        );
    }

    #[test]
    fn heartbeat_cache_invalidation_and_api_validation() {
        let hb = plan_tool_heartbeat(&json!({
            "aborted": false,
            "now": 115.0,
            "t0": 100.0,
            "items": [
                {"fn_name": "web_search", "round_num": 1, "tool_call_id": "c1", "has_round_entry": true, "status": "searching", "is_exempt": false},
                {"fn_name": "ask_human", "round_num": 2, "tool_call_id": "c2", "has_round_entry": true, "status": "searching", "is_exempt": true},
            ]
        }));
        assert_eq!(hb["refresh_dispatch_heartbeat"], json!(false));
        assert_eq!(hb["emitted"], json!(2));
        assert_eq!(hb["events"][0]["_selfTick"], json!(true));
        assert!(hb["events"][1].get("_selfTick").is_none());

        let inv = plan_project_cache_invalidation(&json!({
            "keys": ["read_files::a", "web_search::b", "read_files::c"],
            "trigger": "write_file",
        }));
        assert_eq!(inv["stale_keys"].as_array().unwrap().len(), 2);
        assert!(inv["log_message"]
            .as_str()
            .unwrap()
            .contains("read_files=2"));

        let err = plan_api_preview_and_withdraw(&json!({
            "mode": "withdraw",
            "status": "done",
        }));
        assert!(err.is_err());
    }

    #[test]
    fn settlement_terminal_verdict_timing_and_empty_row() {
        // A failed lane keeps its verdict on both the row and the wire, and an
        // existing tEnd is adopted instead of being replaced by "now".
        let failed = plan_tool_settlement(&json!({
            "fn_name": "fetch_url",
            "tc_id": "c9",
            "rn": 3,
            "round_entry": {"status": "executing", "tStart": 10, "tEnd": 90},
            "execution_status": "error",
            "terminal_status": "error",
            "tool_content_is_str": true,
            "tc_content_str": "boom",
            "uses_v2_result_contract": false,
            "l0_pre_chars": 4,
            "now_ms": 500,
        }));
        assert_eq!(failed["round_patches"]["status"], json!("error"));
        assert_eq!(failed["round_patches"]["tEnd"], json!(90));
        assert_eq!(failed["tool_complete_event"]["status"], json!("error"));
        assert_eq!(failed["final_status"], json!("error"));

        // An empty row receives timing but no producer-owned content fields.
        let empty = plan_tool_settlement(&json!({
            "fn_name": "read_files",
            "tc_id": "c10",
            "rn": 4,
            "round_entry": {},
            "round_entry_truthy": false,
            "execution_status": "ok",
            "tool_content_is_str": true,
            "tc_content_str": "body",
            "uses_v2_result_contract": false,
            "l0_pre_chars": 100,
            "now_ms": 700,
        }));
        assert!(empty["round_patches"].get("toolContent").is_none());
        assert!(empty["round_patches"].get("compactionLayer").is_none());
        assert_eq!(empty["round_patches"]["tEnd"], json!(700));

        let sync = plan_cache_sync(&json!({
            "execution_status": "ok",
            "tool_content_is_str": true,
            "is_idempotent": true,
            "producer_cached_chars": 900,
            "budgeted_content_chars": 120,
            "producer_has_projection": true,
        }));
        assert_eq!(sync["sync_cache_entry"], json!(true));
        assert_eq!(sync["cache_trim_tail_to_6"], json!(true));

        let no_sync = plan_cache_sync(&json!({
            "execution_status": "error",
            "tool_content_is_str": true,
            "is_idempotent": true,
            "producer_cached_chars": 900,
            "budgeted_content_chars": 120,
        }));
        assert_eq!(no_sync["sync_cache_entry"], json!(false));
    }

    #[test]
    fn ordered_replay_preserves_caller_and_program_status() {
        let plain = plan_ordered_tool_replay(&json!({
            "tc_id": "c1",
            "caller": {"type": "program", "caller_id": "p1"},
            "content": "visible",
            "verdict": "error",
        }));
        assert_eq!(plain["tool_message"]["content"], json!("visible"));
        assert_eq!(
            plain["tool_message"]["caller"],
            json!({"type": "program", "caller_id": "p1"})
        );
        assert_eq!(plain["settle_program_call"], json!(true));
        assert_eq!(plain["program_status"], json!("error"));

        let media = plan_ordered_tool_replay(&json!({
            "tc_id": "c2",
            "content": "receipt",
            "gw_media_refs": ["tofu-media:att1"],
            "round_status": "done",
        }));
        assert_eq!(
            media["tool_message"]["_modelImageSources"],
            json!(["tofu-media:att1"])
        );
        assert_eq!(media["new_tool_model_content"][1]["text"], json!("receipt"));
        assert_eq!(media["settle_program_call"], json!(false));
        assert_eq!(media["program_status"], json!("done"));
    }

    #[test]
    fn authority_and_hook_rejections_share_one_normalized_shape() {
        let multi = plan_authority_rejection(&json!({
            "fn_name": "write_file",
            "tid": "t1",
            "blocked_multi_agent": "worker-1",
        }));
        assert_eq!(multi["stopped"], json!(true));
        assert_eq!(multi["descriptor"]["kind"], json!("multi_agent_read_only"));
        assert_eq!(multi["descriptor"]["agent"], json!("worker-1"));
        assert_eq!(multi["audit_outcome"], json!(true));

        let plan = plan_authority_rejection(&json!({
            "fn_name": "write_file",
            "blocked_multi_agent": "",
            "plan_mode_denial": "Plan Mode is read-only.",
        }));
        assert_eq!(plan["descriptor"]["kind"], json!("plan_mode_read_only"));
        assert_eq!(plan["log_level"], json!("info"));

        let hook = plan_parse_and_hook_rejection(&json!({
            "lane": "pre_hook_block",
            "fn_name": "run_command",
            "rn": 7,
            "round_entry": {"query": "ls", "toolCallId": "c7", "taskId": "t1"},
            "fn_args": {"command": "rm -rf /"},
            "hook_message": "dangerous",
            "additional_context": "try another path",
        }));
        assert_eq!(
            hook["blocked_content"],
            json!("Tool blocked by pre-execution hook: dangerous\n\ntry another path")
        );
        assert_eq!(hook["block_meta"]["notRun"], json!(true));
        assert_eq!(hook["block_meta"]["exitCode"], json!("not-run"));
        assert_eq!(hook["event_fields"]["toolCallId"], json!("c7"));
        assert_eq!(hook["event_fields"]["taskId"], json!("t1"));
    }

    #[test]
    fn unbounded_occurrence_follows_gateway_children_and_exempt_waits() {
        assert_eq!(
            is_unbounded_occurrence(&json!({
                "name": "read_files",
                "write_tools": [],
            })),
            false
        );
        assert_eq!(
            is_unbounded_occurrence(&json!({
                "name": "execute",
                "write_tools": ["write_file"],
                "calls": [{"name": "write_file", "is_exempt_wait": false}],
            })),
            true
        );
        assert_eq!(
            is_unbounded_occurrence(&json!({
                "name": "ask_human",
                "write_tools": [],
                "is_exempt_wait": true,
            })),
            true
        );
    }
}
