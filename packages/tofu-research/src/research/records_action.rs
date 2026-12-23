//! Pure domain logic for research persistence, run records, workspaces,
//! context projection, protocol drafting, action budgets, and action result
//! application (ports pure logic from `persistence`, `records`,
//! `workspace`, `context`, `draft`, `action_budget`, `action`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    as_exact_i64, canonical_json_sorted, canonical_json_unsorted, python_json_dumps_default,
    sha256_hex, truncate_chars,
};
use crate::research::discovery_lit::{nonnegative_integer, scaffold_source_files};
use crate::research::execution_observation::{
    command_stdout, error_body, extract_execution_observation, iter_execution_states,
    normalize_execution_observation, provider_scope_for_tool, reduce_execution_state,
};
use crate::research::observation_audit::{
    decode_observation_json, normalize_decision_rule, observation_contract,
};
use crate::research::program::{
    claim_evidence_digest, default_program_fields, dependency_digests,
    empty_receipt_page_reference, hypothesis_identity_payload, normalize_program_fields,
    normalize_run_evidence, normalize_source_path, normalize_tool_receipts, run_result_identity,
    scientific_dependency_digest, source_tree_digest, MAX_TEXT, MAX_TOOL_RECEIPTS,
    PROGRAM_CONTRACT_VERSION,
};
use crate::research::quality_eval::aggregate_research_usage;
use crate::research::science_reduction::{
    failed_observation_body, failed_scientific_marker, run_has_measurement,
};
use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const DIRECTION_NS: &str = "tofu-research-direction:v1:";
pub const MAX_PAPERS: usize = 200;
pub const MAX_CITATION_EDGES: usize = 800;
pub const ACTION_OUTPUT_TOKEN_CEILING: i64 = 8_000;
const MAX_SURVEY_EXCERPT_CHARS: usize = 12_000;
const MAX_IDEA_FIELD_CHARS: usize = 2_000;

// ── Persistence helpers (`packages/tofu-research/src/research`) ─────────────────────

fn py_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            _ => {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

pub fn research_direction_hash(direction: &Value) -> String {
    let Some(s) = direction.as_str() else {
        return String::new();
    };
    let norm = py_casefold(&s.split_whitespace().collect::<Vec<_>>().join(" "));
    if norm.is_empty() {
        return String::new();
    }
    let full = sha256_hex(format!("{DIRECTION_NS}{norm}").as_bytes());
    full[..32].to_string()
}

pub fn direction_read_candidates(direction: &str) -> Vec<(String, String)> {
    let primary = research_direction_hash(&Value::String(direction.to_string()));
    if primary.is_empty() {
        return Vec::new();
    }
    let mut candidates = vec![(primary.clone(), direction.to_string())];
    if direction.contains('%') {
        let decoded = percent_decode_str(direction)
            .decode_utf8_lossy()
            .into_owned();
        if decoded != direction {
            let alternate = research_direction_hash(&Value::String(decoded.clone()));
            if !alternate.is_empty() && alternate != primary {
                candidates.push((alternate, decoded));
            }
        }
    }
    candidates
}

pub fn ideate_digest(artifact: &Value) -> String {
    let obj = artifact.as_object();
    let acc = obj
        .and_then(|o| o.get("accepted"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rej = obj
        .and_then(|o| o.get("rejected"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines = vec![
        format!(
            "# Auto-research ideas ({} accepted / {} rejected)",
            acc.len(),
            rej.len()
        ),
        String::new(),
    ];
    for idea in &acc {
        let title = idea
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("(untitled)");
        lines.push(format!("## {title}"));
        if let Some(mech) = idea.get("core_mechanism").and_then(Value::as_str) {
            if !mech.is_empty() {
                lines.push(format!("**Mechanism:** {mech}"));
            }
        }
        if let Some(ov) = idea.get("overall") {
            if !ov.is_null() {
                let ov_s = match ov {
                    Value::String(s) => s.clone(),
                    _ => ov.to_string(),
                };
                lines.push(format!("**Score:** {ov_s}"));
            }
        }
        lines.push(String::new());
    }
    if acc.is_empty() {
        lines.push("_No idea cleared the gate._".to_string());
    }
    lines.join("\n")
}

pub fn fold_research_artifacts(direction: &str, lang: &str, rows: &[Value]) -> Value {
    let mut out = Map::new();
    out.insert("found".into(), json!(false));
    out.insert("direction".into(), json!(direction));
    out.insert("lang".into(), json!(lang));
    out.insert("survey_md".into(), json!(""));
    out.insert("open_gaps".into(), json!({}));
    out.insert("accepted".into(), json!([]));
    out.insert("rejected".into(), json!([]));
    out.insert("threshold".into(), Value::Null);
    out.insert("gate_reached".into(), json!(""));
    out.insert("degraded".into(), json!(false));
    out.insert("degraded_reason".into(), json!(""));
    out.insert("evaluation".into(), json!({}));
    out.insert("usage".into(), json!({}));

    let mut stage_harvest = json!({});
    let mut stage_survey = json!({});
    let mut stage_ideate = json!({});
    let mut stage_evaluate: Option<Value> = None;

    for row in rows {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let Some(meta) = row_obj.get("meta").and_then(Value::as_object) else {
            continue;
        };
        out.insert("found".into(), json!(true));
        match meta.get("kind").and_then(Value::as_str) {
            Some("survey") => {
                out.insert(
                    "survey_md".into(),
                    row_obj
                        .get("report")
                        .filter(|v| !v.is_null())
                        .cloned()
                        .unwrap_or_else(|| json!("")),
                );
                out.insert(
                    "open_gaps".into(),
                    meta.get("open_gaps")
                        .filter(|v| !v.is_null() && !matches!(v, Value::Bool(false)))
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                );
                if let Some(u) = meta.get("usage").filter(|v| v.is_object()) {
                    stage_survey = u.clone();
                }
                if let Some(u) = meta.get("harvest_usage").filter(|v| v.is_object()) {
                    stage_harvest = u.clone();
                }
            }
            Some("ideate") => {
                out.insert(
                    "accepted".into(),
                    meta.get("accepted")
                        .filter(|v| v.is_array())
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                );
                out.insert(
                    "rejected".into(),
                    meta.get("rejected")
                        .filter(|v| v.is_array())
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                );
                out.insert(
                    "threshold".into(),
                    meta.get("threshold").cloned().unwrap_or(Value::Null),
                );
                out.insert(
                    "gate_reached".into(),
                    meta.get("gate_reached")
                        .and_then(Value::as_str)
                        .map(|s| json!(s))
                        .unwrap_or_else(|| json!("")),
                );
                let degraded = meta
                    .get("degraded")
                    .map(|v| match v {
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                        Value::String(s) => !s.is_empty(),
                        _ => false,
                    })
                    .unwrap_or(false);
                out.insert("degraded".into(), json!(degraded));
                out.insert(
                    "degraded_reason".into(),
                    meta.get("degraded_reason")
                        .and_then(Value::as_str)
                        .map(|s| json!(s))
                        .unwrap_or_else(|| json!("")),
                );
                if let Some(rc) = meta.get("research_cycle").filter(|v| v.is_object()) {
                    out.insert("research_cycle".into(), rc.clone());
                }
                for key in ["candidate_audit", "repair_records", "retired"] {
                    if let Some(v) = meta.get(key).filter(|v| v.is_array()) {
                        out.insert(key.into(), v.clone());
                    }
                }
                if let Some(u) = meta.get("usage").filter(|v| v.is_object()) {
                    stage_ideate = u.clone();
                }
                if let Some(ev) = meta.get("evaluation").filter(|v| v.is_object()) {
                    out.insert("evaluation".into(), ev.clone());
                    stage_evaluate =
                        if let Some(eu) = meta.get("evaluation_usage").filter(|v| v.is_object()) {
                            Some(eu.clone())
                        } else {
                            Some(
                                ev.get("usage")
                                    .filter(|v| v.is_object())
                                    .cloned()
                                    .unwrap_or_else(|| json!({})),
                            )
                        };
                }
            }
            _ => {}
        }
    }

    let has_usage = stage_harvest.as_object().is_some_and(|m| !m.is_empty())
        || stage_survey.as_object().is_some_and(|m| !m.is_empty())
        || stage_ideate.as_object().is_some_and(|m| !m.is_empty())
        || stage_evaluate
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
    if has_usage {
        out.insert(
            "usage".into(),
            aggregate_research_usage(
                &stage_survey,
                &stage_ideate,
                stage_evaluate.as_ref(),
                Some(&stage_harvest),
            ),
        );
    }

    Value::Object(out)
}

// ── Records helpers (`packages/tofu-research/src/research`) ─────────────────────────────

fn paper_field_alias(field: &str) -> &str {
    match field {
        "arxivId" => "arxiv_id",
        "paperId" => "paper_id",
        "semanticScholarId" => "semantic_scholar_id",
        "citationCount" => "citation_count",
        "metadataSource" => "metadata_source",
        "citationCountSource" => "citation_count_source",
        other => other,
    }
}

pub fn paper_projection(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return json!({"arxivId": "", "paperId": ""});
    };
    let mut paper = Map::new();
    for (field, limit) in [
        ("arxivId", 160),
        ("paperId", 320),
        ("doi", 256),
        ("semanticScholarId", 64),
        ("phash", 128),
        ("title", 500),
        ("status", 40),
        ("error", 500),
        ("venue", 500),
        ("metadataSource", 80),
        ("citationCountSource", 80),
    ] {
        let v = obj.get(field).or_else(|| obj.get(paper_field_alias(field)));
        if let Some(s) = v.and_then(Value::as_str) {
            paper.insert(field.into(), Value::String(truncate_chars(s, limit)));
        }
    }
    for field in ["year", "citationCount", "pageCount", "textLength"] {
        let a = paper_field_alias(field);
        if obj.contains_key(field) || obj.contains_key(a) {
            let raw_v = obj
                .get(field)
                .or_else(|| obj.get(a))
                .unwrap_or(&Value::Null);
            let mut value = nonnegative_integer(raw_v);
            if field == "year" {
                if let Some(y) = value {
                    if y > 9999 {
                        value = None;
                    }
                }
            }
            if field == "year" || field == "citationCount" {
                paper.insert(field.into(), value.map(|n| json!(n)).unwrap_or(Value::Null));
            } else {
                paper.insert(field.into(), json!(value.unwrap_or(0)));
            }
        }
    }
    if let Some(deg) = obj.get("degraded") {
        let b = match deg {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            _ => false,
        };
        paper.insert("degraded".into(), json!(b));
    }
    paper
        .entry("arxivId".to_string())
        .or_insert_with(|| Value::String(String::new()));
    if !paper.contains_key("paperId") {
        let pid = if let Some(doi) = paper
            .get("doi")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            format!("doi:{doi}")
        } else if let Some(aid) = paper
            .get("arxivId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            format!("arxiv:{aid}")
        } else if let Some(s2) = paper
            .get("semanticScholarId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            format!("s2:{s2}")
        } else {
            String::new()
        };
        paper.insert("paperId".into(), Value::String(pid));
    }
    Value::Object(paper)
}

pub fn merge_paper(papers: &mut Vec<Value>, raw: &Value) -> ResearchResult<Option<Value>> {
    let paper = paper_projection(raw);
    let Some(pobj) = paper.as_object() else {
        return Ok(None);
    };
    let has_pid = pobj
        .get("paperId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_aid = pobj
        .get("arxivId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_pid && !has_aid {
        return Ok(None);
    }
    let mut prev_idx = None;
    for (idx, p) in papers.iter().enumerate() {
        let Some(po) = p.as_object() else {
            continue;
        };
        let matched = ["paperId", "arxivId", "doi", "semanticScholarId"]
            .iter()
            .any(|k| {
                let pv = po.get(*k).and_then(Value::as_str).unwrap_or("");
                let nv = pobj.get(*k).and_then(Value::as_str).unwrap_or("");
                !pv.is_empty() && pv == nv
            });
        if matched {
            prev_idx = Some(idx);
            break;
        }
    }
    if let Some(idx) = prev_idx {
        if let Some(prev) = papers.get_mut(idx).and_then(Value::as_object_mut) {
            let canonical = prev
                .get("paperId")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let status = prev
                .get("status")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            for (k, v) in pobj {
                if !v.is_null() && v.as_str() != Some("") {
                    prev.insert(k.clone(), v.clone());
                }
            }
            if let Some(c) = canonical.filter(|s| !s.is_empty()) {
                prev.insert("paperId".into(), Value::String(c));
            }
            let new_status = pobj.get("status").and_then(Value::as_str);
            if let Some(st) = status.filter(|s| !s.is_empty()) {
                if st != "discovered"
                    && st != "metadata_only"
                    && matches!(new_status, Some("discovered" | "metadata_only"))
                {
                    prev.insert("status".into(), Value::String(st));
                }
            }
            return Ok(Some(papers[idx].clone()));
        }
    }
    if papers.len() < MAX_PAPERS {
        papers.push(paper.clone());
        return Ok(Some(paper));
    }
    Err(ResearchError::value_error(
        "research paper record ceiling exceeded",
    ))
}

pub fn literature_projection(discovery: &Value) -> ResearchResult<Value> {
    let mut papers = Vec::new();
    if let Some(raw_papers) = discovery.get("papers").and_then(Value::as_array) {
        for raw in raw_papers.iter().take(MAX_PAPERS) {
            if raw.is_object() {
                let mut paper = paper_projection(raw);
                if let Some(po) = paper.as_object_mut() {
                    po.entry("year".to_string()).or_insert(Value::Null);
                    po.entry("citationCount".to_string()).or_insert(Value::Null);
                    for field in ["venue", "metadataSource", "citationCountSource"] {
                        po.entry(field.to_string())
                            .or_insert_with(|| Value::String(String::new()));
                    }
                    let default_st = if po
                        .get("arxivId")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        "discovered"
                    } else {
                        "metadata_only"
                    };
                    po.entry("status".to_string())
                        .or_insert_with(|| Value::String(default_st.to_string()));
                }
                merge_paper(&mut papers, &paper)?;
            }
        }
    }
    let ids: HashSet<String> = papers
        .iter()
        .filter_map(|p| {
            p.get("paperId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    let mut edges: Vec<Value> = Vec::new();
    if let Some(raw_edges) = discovery.get("citation_edges").and_then(Value::as_array) {
        for edge in raw_edges.iter().take(MAX_CITATION_EDGES) {
            let Some(eo) = edge.as_object() else {
                continue;
            };
            let rel = eo.get("relation").and_then(Value::as_str);
            let from = eo.get("from").and_then(Value::as_str);
            let to = eo.get("to").and_then(Value::as_str);
            if rel == Some("cites") {
                if let (Some(f), Some(t)) = (from, to) {
                    if ids.contains(f) && ids.contains(t) && f != t {
                        let clean = json!({"from": f, "to": t, "relation": "cites"});
                        if !edges.contains(&clean) {
                            edges.push(clean);
                        }
                    }
                }
            }
        }
    }
    let mut statuses = Vec::new();
    if let Some(raw_st) = discovery.get("source_statuses").and_then(Value::as_array) {
        for raw in raw_st.iter().take(64) {
            let Some(ro) = raw.as_object() else {
                continue;
            };
            let mut receipt = Map::new();
            for (k, v) in ro {
                if matches!(k.as_str(), "source" | "operation" | "status" | "error") {
                    if let Some(s) = v.as_str() {
                        let limit = if k == "error" { 500 } else { 80 };
                        receipt.insert(k.clone(), Value::String(truncate_chars(s, limit)));
                    }
                }
            }
            if let Some(ret) = ro.get("retrieved").and_then(as_exact_i64) {
                receipt.insert("retrieved".into(), json!(ret.max(0)));
            }
            statuses.push(Value::Object(receipt));
        }
    }
    Ok(json!({
        "papers": papers,
        "citation_edges": edges,
        "source_statuses": statuses,
    }))
}

pub fn survey_failure_projection(rows: &Value) -> Vec<Value> {
    let Some(arr) = rows.as_array() else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for row in arr.iter().take(200) {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let Some(batch) = ro.get("batch").and_then(as_exact_i64) else {
            continue;
        };
        if !(0..200).contains(&batch) {
            continue;
        }
        let Some(ids) = ro.get("paper_ids").and_then(Value::as_array) else {
            continue;
        };
        let clean_ids: Vec<Value> = ids
            .iter()
            .take(25)
            .filter_map(|v| v.as_str().map(|s| Value::String(truncate_chars(s, 160))))
            .collect();
        let err = ro
            .get("error")
            .map(|v| match v {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        result.push(json!({
            "batch": batch,
            "paper_ids": clean_ids,
            "error": truncate_chars(&err, 300),
        }));
    }
    result
}

pub fn error_text(error: &Value) -> String {
    if let Some(obj) = error.as_object() {
        let mut parts: Vec<String> = Vec::new();
        for k in ["message", "detail"] {
            if let Some(v) = obj.get(k) {
                let s = match v {
                    Value::Null | Value::Bool(false) => String::new(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !s.is_empty() {
                    let trunc = truncate_chars(&s, 2000);
                    if !parts.contains(&trunc) {
                        parts.push(trunc);
                    }
                }
            }
        }
        if !parts.is_empty() {
            return truncate_chars(&parts.join(": "), 2000);
        }
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        return truncate_chars(kind, 2000);
    }
    match error {
        Value::Null | Value::Bool(false) => String::new(),
        Value::String(s) => truncate_chars(s, 2000),
        other => truncate_chars(&other.to_string(), 2000),
    }
}

pub fn recover_evidence(record: &mut Value) -> ResearchResult<()> {
    let Some(rec) = record.as_object_mut() else {
        return Ok(());
    };
    let stages = rec
        .get("checkpoint")
        .and_then(Value::as_object)
        .and_then(|c| c.get("stages"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let discovery = stages
        .get("harvest")
        .and_then(Value::as_object)
        .and_then(|h| h.get("artifact"))
        .and_then(Value::as_object)
        .and_then(|a| a.get("discovery"))
        .cloned();
    if let Some(disc) = discovery.filter(|v| v.is_object()) {
        let mut projection = literature_projection(&disc)?;
        if let Some(po) = projection.as_object_mut() {
            let discovered = po
                .remove("papers")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let old = rec
                .get("papers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let has_edges = rec
                .get("citation_edges")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let mut merged_papers = if has_edges {
                old.into_iter().take(MAX_PAPERS).collect::<Vec<_>>()
            } else {
                discovered.clone()
            };
            let to_merge = if has_edges {
                discovered
            } else {
                rec.get("papers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .take(MAX_PAPERS)
                    .collect()
            };
            for paper in &to_merge {
                merge_paper(&mut merged_papers, paper)?;
            }
            rec.insert("papers".into(), Value::Array(merged_papers));
            for (k, v) in po.iter() {
                let empty_existing = rec.get(k).is_none_or(|ev| {
                    ev.is_null()
                        || ev.as_array().is_some_and(Vec::is_empty)
                        || ev.as_str().is_some_and(str::is_empty)
                });
                if empty_existing {
                    rec.insert(k.clone(), v.clone());
                }
            }
        }
    }
    let st = rec
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if matches!(st.as_str(), "error" | "interrupted" | "aborted") {
        let prog_stage = rec
            .get("research_progress")
            .and_then(Value::as_object)
            .filter(|p| p.get("activity").and_then(Value::as_str) == Some("stage_failed"))
            .and_then(|p| p.get("stage").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(|s| truncate_chars(s, 80));
        if let Some(stage_str) = prog_stage {
            rec.entry("failed_stage".to_string())
                .or_insert_with(|| Value::String(stage_str));
        }
        for (stage, receipt) in stages.iter().take(20) {
            if let Some(ro) = receipt.as_object() {
                if let Some(err) = ro
                    .get("error")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    let err_s = match err {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    rec.entry("error".to_string())
                        .or_insert_with(|| Value::String(truncate_chars(&err_s, 2000)));
                    rec.entry("failed_stage".to_string())
                        .or_insert_with(|| Value::String(truncate_chars(stage, 80)));
                }
            }
        }
    }
    Ok(())
}

// ── Workspace pure helpers (`packages/tofu-research/src/research`) ────────────────────

fn text_trim_max(value: Option<&Value>, maximum: usize) -> String {
    let s = match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    truncate_chars(s.trim(), maximum)
}

pub fn empty_workspace(direction: &str, lang: &str) -> Value {
    let mut base = Map::new();
    base.insert("contract_version".into(), json!(PROGRAM_CONTRACT_VERSION));
    base.insert("revision".into(), json!(0));
    base.insert(
        "direction".into(),
        Value::String(truncate_chars(direction.trim(), 2_000)),
    );
    base.insert("lang".into(), json!(if lang == "zh" { "zh" } else { "en" }));
    base.insert("stage".into(), json!("selection"));
    base.insert("selected_idea_id".into(), json!(""));
    base.insert("selected_idea_source_task_id".into(), json!(""));
    base.insert("hypothesis".into(), json!(""));
    if let Some(pf) = default_program_fields().as_object() {
        for (k, v) in pf {
            base.insert(k.clone(), v.clone());
        }
    }
    base.insert("updated_at".into(), json!(0));
    Value::Object(base)
}

pub fn normalize_workspace(
    direction: &str,
    lang: &str,
    raw: &Value,
    revision: i64,
) -> ResearchResult<Value> {
    let mut base = match empty_workspace(direction, lang) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let raw_obj = raw.as_object();
    base.insert("revision".into(), json!(revision.max(0)));
    if let Some(ro) = raw_obj {
        let stage = text_trim_max(ro.get("stage"), 40);
        if matches!(
            stage.as_str(),
            "selection" | "experiment" | "evidence" | "writing" | "submission"
        ) {
            base.insert("stage".into(), Value::String(stage));
        }
        base.insert(
            "selected_idea_id".into(),
            Value::String(text_trim_max(ro.get("selected_idea_id"), 160)),
        );
        let source_task_id = match ro.get("selected_idea_source_task_id") {
            None => "",
            Some(Value::String(s)) if s.chars().count() <= 160 => s.as_str(),
            _ => {
                return Err(ResearchError::value_error(
                    "invalid selected research idea source identity",
                ))
            }
        };
        base.insert(
            "selected_idea_source_task_id".into(),
            Value::String(source_task_id.to_string()),
        );
        base.insert(
            "hypothesis".into(),
            Value::String(text_trim_max(ro.get("hypothesis"), MAX_TEXT)),
        );
        let pf = normalize_program_fields(raw)?;
        if let Some(pfo) = pf.as_object() {
            for (k, v) in pfo {
                base.insert(k.clone(), v.clone());
            }
        }
        let updated_at = ro
            .get("updated_at")
            .and_then(|v| match v {
                Value::Null => Some(0),
                Value::Bool(b) => Some(if *b { 1 } else { 0 }),
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(0)
            .max(0);
        base.insert("updated_at".into(), json!(updated_at));
    }
    Ok(Value::Object(base))
}

/// Validates workspace save invariants (immutable completed runs, server-owned
/// receipt fields, paged receipt history invariants).
pub fn validate_workspace_save_runs(
    candidate_runs: &Value,
    prior_runs: &Value,
    settled_failure: Option<&str>,
    settled_success: Option<&str>,
    pre_settlement_only: bool,
) -> ResearchResult<()> {
    let incoming_vec = normalize_run_evidence(candidate_runs)?;
    let prior_vec = normalize_run_evidence(prior_runs)?;
    let incoming_map: HashMap<String, &Value> = incoming_vec
        .iter()
        .filter_map(|r| {
            r.get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), r))
        })
        .collect();
    let prior_map: HashMap<String, &Value> = prior_vec
        .iter()
        .filter_map(|r| {
            r.get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), r))
        })
        .collect();

    if pre_settlement_only {
        for obs in &prior_vec {
            let id = obs.get("id").and_then(Value::as_str).unwrap_or("");
            if protected_observation(obs) && incoming_map.get(id).copied() != Some(obs) {
                return Err(ResearchError::bad_request(
                    "Recorded research observations cannot be removed or rewritten. Retain the original and add a new result.",
                    "runs",
                ));
            }
        }
        for run in incoming_map.values() {
            let id = run.get("id").and_then(Value::as_str).unwrap_or("");
            let old = prior_map.get(id).copied();
            let old_prog = old.and_then(|o| o.get("receipt_progress"));
            if run.get("receipt_progress") != old_prog {
                return Err(ResearchError::bad_request(
                    "Research receipt progress is server-owned",
                    "receipt_progress",
                ));
            }
            let old_ev = old.and_then(|o| o.get("receipt_evidence"));
            if run.get("receipt_evidence") != old_ev {
                return Err(ResearchError::bad_request(
                    "Research complete receipt evidence is server-owned",
                    "receipt_evidence",
                ));
            }
        }
        return Ok(());
    }

    let empty_ref = empty_receipt_page_reference();
    for run in incoming_map.values() {
        let id = run.get("id").and_then(Value::as_str).unwrap_or("");
        let old = prior_map.get(id).copied();
        let reference = run.get("receipt_history").unwrap_or(&empty_ref);
        let published = old
            .and_then(|o| o.get("receipt_history"))
            .unwrap_or(&empty_ref);
        if reference != published {
            return Err(ResearchError::value_error(
                "Research receipt history is server-owned",
            ));
        }
        let has_head = published
            .get("head")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if has_head {
            let Some(old) = old else {
                return Err(ResearchError::value_error(
                    "Research receipt history is server-owned",
                ));
            };
            let old_st = old
                .get("execution_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let run_st = run
                .get("execution_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if old_st == "failed" {
                if *run != old {
                    return Err(ResearchError::value_error(
                        "Failed paged research observations cannot be rewritten",
                    ));
                }
            } else if !matches!(run_st, "planned" | "queued" | "running")
                && !(settled_failure == Some(id) && run_st == "failed")
                && !(settled_success == Some(id) && run_st == "completed")
                && !(old_st == "completed" && *run == old)
            {
                return Err(ResearchError::value_error(
                    "Research paged receipt settlement requires complete evidence reduction",
                ));
            }
            let old_receipts = old
                .get("tool_receipts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let run_receipts = run
                .get("tool_receipts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if run_receipts.len() < old_receipts.len()
                || run_receipts[..old_receipts.len()] != *old_receipts
                || run.get("hypothesis_digest") != old.get("hypothesis_digest")
                || run.get("protocol_digest") != old.get("protocol_digest")
            {
                return Err(ResearchError::value_error(
                    "Research published pending receipts cannot be rewritten",
                ));
            }
        }
    }
    for (id, old) in &prior_map {
        let has_head = old
            .get("receipt_history")
            .and_then(|h| h.get("head"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if has_head && !incoming_map.contains_key(id) {
            return Err(ResearchError::value_error(
                "Research published pending receipts cannot be removed",
            ));
        }
    }
    Ok(())
}

// ── Context projection (`packages/tofu-research/src/research`) ──────────────────────────

pub fn output_budget_for_window(window: i64) -> i64 {
    ACTION_OUTPUT_TOKEN_CEILING.min(512.max(window / 8))
}

pub fn project_workspace(workspace: &Value, action: &str) -> Value {
    let mut ctx = workspace.as_object().cloned().unwrap_or_default();
    ctx.remove("publication");
    ctx.remove("capability_bindings");
    let mut omitted: HashSet<&str> = HashSet::new();
    if !matches!(action, "manuscript" | "compile" | "publish") {
        ctx.remove("source_files");
    }
    if let Some(runs) = ctx.get_mut("runs").and_then(Value::as_array_mut) {
        for run in runs {
            if let Some(receipts) = run.get_mut("tool_receipts").and_then(Value::as_array_mut) {
                for receipt in receipts {
                    if let Some(ro) = receipt.as_object_mut() {
                        let has_excerpt = ro
                            .get("result_excerpt")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                        if has_excerpt {
                            ro.remove("result_excerpt");
                            ro.insert("excerpt_omitted".into(), json!(true));
                            omitted.insert("historical_receipt_excerpts");
                        }
                    }
                }
            }
        }
    }
    let mut omitted_vec: Vec<&str> = omitted.into_iter().collect();
    omitted_vec.sort_unstable();
    ctx.insert(
        "context_projection".into(),
        json!({
            "omitted": omitted_vec,
            "note": "Use recorded artifact references to inspect original evidence; omitted text is not verified.",
        }),
    );
    Value::Object(ctx)
}

// ── Protocol draft pure helpers (`packages/tofu-research/src/research`) ───────────────────

pub fn find_idea(accepted: &Value, idea_id: &str) -> Option<Value> {
    let arr = accepted.as_array()?;
    for (idx, row) in arr.iter().enumerate() {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let cand = ro
            .get("id")
            .and_then(|v| match v {
                Value::Null | Value::Bool(false) => None,
                Value::String(s) if s.is_empty() => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
            .unwrap_or_else(|| format!("idea-{}", idx + 1));
        if cand == idea_id {
            return Some(row.clone());
        }
    }
    None
}

pub fn find_gap(open_gaps: &Value, gap_id: &str) -> Value {
    if gap_id.is_empty() {
        return json!({});
    }
    let Some(rows) = open_gaps.get("open_gaps").and_then(Value::as_array) else {
        return json!({});
    };
    for row in rows {
        if row.is_object() && row.get("id").and_then(Value::as_str) == Some(gap_id) {
            return row.clone();
        }
    }
    json!({})
}

pub fn idea_packet(idea: &Value) -> Value {
    let mut out = Map::new();
    let Some(io) = idea.as_object() else {
        return Value::Object(out);
    };
    for key in [
        "title",
        "kind",
        "corpus_anchor_id",
        "corpus_delta",
        "failure_cause",
        "new_invariant",
        "intervention_level",
        "core_mechanism",
        "shared_assumption_broken",
        "formal_claim",
        "distinguishing_ablation",
        "closest_neighbor",
        "novelty_claim",
        "falsifiable_prediction",
        "why_not_AB",
    ] {
        let raw = io
            .get(key)
            .map(|v| match v {
                Value::Null | Value::Bool(false) => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if !raw.trim().is_empty() {
            out.insert(
                key.into(),
                Value::String(truncate_chars(&raw, MAX_IDEA_FIELD_CHARS)),
            );
        }
    }
    Value::Object(out)
}

pub fn draft_messages(
    direction: &str,
    lang: &str,
    idea: &Value,
    gap: &Value,
    survey_md: &str,
    decision_rule_schema: &Value,
) -> Vec<Value> {
    let language = if lang == "zh" { "Chinese" } else { "English" };
    let system = format!(
        "You are Tofu Research Foundry. Turn one accepted research idea into \
a decisive experiment and a prioritized program of follow-up comparisons. \
Ground every field in the provided survey, gap and idea — \
never invent a paper, dataset, baseline or metric the evidence does \
not support; when the surveyed literature establishes a standard \
choice, name it. The falsifier is the concrete observed result that \
would kill the hypothesis. Write all prose in {language}. \
Return ONLY one JSON object, without markdown fences: \
{{\"hypothesis\":str,\"primary_metric\":str,\"baseline\":str,\"dataset\":str,\
\"falsifier\":str,\"evaluation_protocol\":str,\"environment\":str,\
\"random_seeds\":[int],\"stop_conditions\":[str],\"resources\":str}}. \
Propose decision_rule only when metric direction, minimum oriented effect and positive SE multiplier are grounded and explicit. \
Use the supplied scientific_decision_rule_contract. Omit the rule when those choices are unknown; do not guess defaults from a metric name. \
The rule is a proposal for review and freezing before execution, not a measured verdict or formal confidence interval. \
Use paired distinct random_seeds across systems. Record the supplied compute, wall-time and data allowances in resources. \
Mark unknown resources explicitly. Never infer an allowance from hardware or a prior paper. \
Also return matched_budget, exploratory_plan, validation_plan strings. \
Return competing_hypotheses [{{id,statement,prediction,scope}}] and \
discriminating_experiments [{{id,hypothesis_ids,design,decision_rule,\
expected_information,expected_value,cost}}] in priority order. Costs and \
expected information/value are qualitative estimates, not invented probabilities. \
Start with the strongest comparable baseline, the proposed distinguishing_ablation and an \
explicit falsifier with matched total budgets including detector, tool, \
token, compute, wall-time and data costs. \
PEER-FRONTIER MODEL & DATASET CURRENCY (MANDATORY): Inspect the surveyed peer papers' \
newest models and datasets first; select current-generation open-weight or API backbones \
at the target parameter scale (NEVER pick superseded 2+ year-old checkpoints such as \
Gemma-2, Qwen2.5, or Llama-3.1 merely because they already sit in a local cache when newer \
same-size releases exist), and pair classic benchmarks with at least one contemporary \
peer benchmark from the past 18–24 months. Name exact model versions and dataset editions \
in `environment` and `dataset`. Separate exploratory tuning \
from held-out validation, freeze the decision threshold before validation, \
and specify supported/refuted/inconclusive decision rules with uncertainty. \
Allocate remaining authorized resources by expected information to independent replications, \
boundary cases and cost-quality curves. For each design specify the competing prediction it tests, \
what is held fixed, cost in declared units when known and a stopping condition. Preserve null results. \
Do not launch jobs or imply that execution completion supports a hypothesis."
    );
    let payload = json!({
        "scientific_decision_rule_contract": decision_rule_schema,
        "direction": direction,
        "language": language,
        "idea": idea_packet(idea),
        "linked_gap": gap.as_object().cloned().map(Value::Object).unwrap_or_else(|| json!({})),
        "survey_excerpt": truncate_chars(survey_md, MAX_SURVEY_EXCERPT_CHARS),
    });
    let user_content = canonical_json_unsorted(&payload);
    vec![
        json!({"role": "system", "content": system}),
        json!({"role": "user", "content": user_content}),
    ]
}

pub fn finalize_draft_protocol(
    parsed: &Value,
    idea: &Value,
    clean_idea_id: &str,
    source_task_id: Option<&str>,
) -> ResearchResult<Value> {
    if !parsed.is_object() {
        return Err(ResearchError::value_error(
            "protocol draft returned no valid JSON object",
        ));
    }
    let norm = normalize_program_fields(&json!({"protocol": parsed}))?;
    let protocol = norm.get("protocol").cloned().unwrap_or_else(|| json!({}));
    let mut hypothesis = text_trim_max(parsed.get("hypothesis"), 12_000);
    if hypothesis.is_empty() {
        let fallback = idea
            .get("falsifiable_prediction")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                idea.get("novelty_claim")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        hypothesis = truncate_chars(fallback, 12_000);
    }
    let any_proto_val = protocol
        .as_object()
        .is_some_and(|m| m.values().any(is_truthy_json));
    if hypothesis.is_empty() && !any_proto_val {
        return Err(ResearchError::value_error(
            "protocol draft returned an empty protocol",
        ));
    }
    let mut out = Map::new();
    if let Some(st) = source_task_id {
        out.insert("source_task_id".into(), Value::String(st.to_string()));
    }
    out.insert("idea_id".into(), Value::String(clean_idea_id.to_string()));
    out.insert("hypothesis".into(), Value::String(hypothesis));
    out.insert("protocol".into(), protocol);
    Ok(Value::Object(out))
}

fn is_truthy_json(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

// ── Action logical budget (`packages/tofu-research/src/research`) ─────────────────

pub fn normalize_action_logical_budget(value: Option<&Value>) -> ResearchResult<Value> {
    let mut token_budget: i64 = 0;
    let mut dispatch_budget: i64 = 0;
    if let Some(v) = value {
        if !v.is_null() {
            let Some(obj) = v.as_object() else {
                return Err(ResearchError::bad_request(
                    "logical_budget must be an object",
                    "logical_budget",
                ));
            };
            for (k, val) in obj {
                if k != "token_budget" && k != "dispatch_budget" {
                    return Err(ResearchError::bad_request(
                        format!(
                            "logical_budget: Additional properties are not allowed ('{k}' was unexpected)"
                        ),
                        "logical_budget",
                    ));
                }
                let Some(n) = as_exact_i64(val) else {
                    return Err(ResearchError::bad_request(
                        "logical_budget values must be integers",
                        "logical_budget",
                    ));
                };
                if n < 0 {
                    return Err(ResearchError::bad_request(
                        format!("logical_budget: {n} is less than the minimum of 0"),
                        "logical_budget",
                    ));
                }
                if k == "token_budget" {
                    token_budget = n;
                } else {
                    dispatch_budget = n;
                }
            }
        }
    }
    Ok(json!({
        "token_budget": token_budget,
        "dispatch_budget": dispatch_budget,
    }))
}

// ── Action domain logic (`packages/tofu-research/src/research`) ──────────────────────────

pub fn binding_applies(action: &str, capability: &str) -> bool {
    let prefixes: &[&str] = match action {
        "experiment" => &["experiment.", "compute.", "evaluation.", "literature."],
        "analyze" => &[
            "experiment.status",
            "experiment.artifacts",
            "evaluation.",
            "figure.",
            "literature.",
        ],
        "manuscript" => &["literature."],
        "publish" => &["publication.push"],
        _ => return false,
    };
    prefixes
        .iter()
        .any(|p| capability == *p || capability.starts_with(p))
}

pub fn action_instructions(action: &str) -> ResearchResult<String> {
    let common = "Return one JSON object only, without markdown fences. Never invent a \
paper, citation, metric, artifact, tool call, or project URL. Keep \
claims falsifiable and distinguish observed evidence from inference. \
Use only tools visible in this request. A tool call is not evidence \
until its result returns successfully. \
A frozen protocol decision_rule governs scientific_outcome; do not invent or change its direction, threshold, or uncertainty multiplier after measuring. \
Execution completion is not scientific support. Report scientific_outcome \
as supported, refuted, or inconclusive only from measured results. \
Claims must declare outcome_scope (supported/refuted/inconclusive): a \
negative result supports only a scoped negative claim, not the original \
hypothesis. Follow the current decision and prioritized next_actions; \
never execute a follow-up without owner confirmation. Structured result \
scientific_audit checks baseline_fairness, uncertainty, seeds and \
validation_split require evidence_refs and computable scientific_observations; \
a claimed verified status is not proof. Emit measurements in the tool result, \
not only the final model proposal. For run_command, emit one complete JSON \
object on stdout and send diagnostic logs to stderr; only an observed \
zero-exit result can supply measurements. Use the supplied scientific observation \
contract, actual paired metric values, the frozen protocol seeds and named \
baseline, and complete disjoint half-open dataset partition intervals. \
Report full-precision mean differences and standard errors; the server \
recomputes them. Consistency does not establish independent reproduction. \
Align measured {seed,value} records and validate the paired observation payload; \
supply observed comparison identities and partitions explicitly rather than omitting them. \
When measurement_scope freezes candidate_digest and baseline_digest, report \
the inspected executed generations in comparison.method.system_digest and \
comparison.baseline.system_digest. Compare them with the expected identities; \
do not copy expected digests without inspecting the actual generation or hide \
a mismatch. Unknown generation identities remain unverified. \
Compare a baseline and a falsifier under matched budgets including \
detector, tool, token, compute and wall-time costs. Separate exploratory \
tuning from held-out validation; do not tune on validation results. ";
    let specific = match action {
        "experiment" => "Execute the complete authorized frozen comparison covering every paired seed and control. Use comparison_plan to reconcile per-system budgets and coverage. Report incomplete pairs, failed runs and actual costs. Never multiply the allowance by seed count or execute proposed followups without confirmation. A changed plan requires a new confirmed workspace revision. Return {\"summary\":str,\"run\":\
{\"id\":str,\"label\":str,\"status\":\"passed|failed|inconclusive\",\
\"metric\":str,\"baseline\":str,\"delta\":str,\"backend\":str,\
\"remote_job_id\":str,\"artifact_refs\":[str],\"notes\":str},\
\"claims\":[{\"id\":str,\"text\":str,\"status\":str,\
\"evidence_refs\":[str]}]}.",
        "analyze" => "Compare observed runs with comparison_plan. Identify missing controls and seed pairs. For matched data report paired effects and uncertainty, boundary failures and cost-quality tradeoffs where measured. Compare the mechanism against the strongest competing explanation. Separate estimates, null results and untested followups. Design reproducible figures and tables. Return \
{\"summary\":str,\"claims\":[...],\"figures\":[{\"id\":str,\
\"title\":str,\"caption\":str,\"data_ref\":str,\"script_ref\":str,\
\"output_ref\":str,\"status\":str}],\"tables\":[same shape]}.",
        "manuscript" => "Write at top-conference standard: precise novelty positioning, \
reproducible method, quantitative results, honest limitations. \
Return {\"summary\":str,\"manuscript\":{\"title\":str,\"venue\":str,\
\"abstract\":str,\"keywords\":str,\"introduction\":str,\
\"related_work\":str,\"method\":str,\"experiments\":str,\
\"results\":str,\"limitations\":str,\"conclusion\":str,\
\"ethics\":str},\"source_updates\":[{\"path\":str,\"content\":str}]}.",
        "publish" => "Create or synchronize the exact current source tree using the \
bound publication tool. Return {\"summary\":str,\"status\":\
\"published|conflict|failed\",\"provider\":str,\"project_ref\":str,\
\"project_url\":str,\"detail\":str}. Published is accepted only \
when the bound tool completed in this action.",
        other => {
            return Err(ResearchError::key_error(format!(
                "unsupported action instructions: {other}"
            )))
        }
    };
    Ok(format!("{common}{specific}"))
}

pub fn project_research_context(artifacts: &Value, source_task_id: &str, idea_id: &str) -> Value {
    let accepted = if !source_task_id.is_empty() {
        artifacts
            .get("accepted")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|idea| {
                        idea.is_object()
                            && idea.get("id").and_then(Value::as_str).unwrap_or("") == idea_id
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        artifacts
            .get("accepted")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().take(12).cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let survey = artifacts
        .get("survey_md")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gaps = artifacts
        .get("open_gaps")
        .and_then(|g| g.get("open_gaps"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let survey_chars = survey.chars().count();
    let survey_limit = if !source_task_id.is_empty() {
        survey_chars
    } else {
        16_000
    };
    let projected_gaps: Vec<Value> = if !source_task_id.is_empty() {
        gaps.clone()
    } else {
        gaps.iter().take(20).cloned().collect()
    };
    let rc = artifacts.get("research_cycle").and_then(Value::as_object);
    let mut out = Map::new();
    if !source_task_id.is_empty() {
        out.insert(
            "source_task_id".into(),
            Value::String(source_task_id.to_string()),
        );
    }
    out.insert(
        "survey_markdown".into(),
        Value::String(truncate_chars(survey, survey_limit)),
    );
    out.insert("gap_map".into(), Value::Array(projected_gaps.clone()));
    out.insert(
        "context_projection".into(),
        json!({
            "survey_total_chars": survey_chars,
            "survey_omitted_chars": survey_chars.saturating_sub(survey_limit),
            "gap_total_count": gaps.len(),
            "gap_source_range": {"start": 0, "end": projected_gaps.len()},
            "gap_omitted_count": gaps.len().saturating_sub(projected_gaps.len()),
            "instruction": "Omitted evidence is not observed. Do not infer full-source coverage from this excerpt.",
        }),
    );
    out.insert(
        "coverage".into(),
        artifacts
            .get("open_gaps")
            .and_then(|g| g.get("coverage"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    out.insert(
        "research_cycle".into(),
        json!({
            "status": rc.and_then(|m| m.get("status")).cloned().unwrap_or(Value::Null),
            "issues": rc.and_then(|m| m.get("issues")).cloned().unwrap_or(Value::Null),
            "next_action": rc.and_then(|m| m.get("next_action")).cloned().unwrap_or(Value::Null),
        }),
    );
    out.insert("accepted".into(), Value::Array(accepted));
    out.insert(
        "corpus_size".into(),
        artifacts.get("corpus_size").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "updated_at".into(),
        artifacts.get("updated_at").cloned().unwrap_or(Value::Null),
    );
    Value::Object(out)
}

pub fn build_action_messages(
    action: &str,
    direction: &str,
    lang: &str,
    workspace: &Value,
    research_artifacts: &Value,
    bindings: &[Value],
    observation_base_schema: Option<&Value>,
) -> ResearchResult<Vec<Value>> {
    let mut payload = Map::new();
    payload.insert("action".into(), json!(action));
    payload.insert("direction".into(), json!(direction));
    payload.insert("language".into(), json!(lang));
    payload.insert("workspace".into(), project_workspace(workspace, action));
    payload.insert("research_artifacts".into(), research_artifacts.clone());
    payload.insert(
        "capability_bindings".into(),
        Value::Array(bindings.to_vec()),
    );
    if action == "experiment" || action == "analyze" {
        payload.insert(
            "comparison_plan".into(),
            super::protocol_draft::comparison_plan(&workspace["protocol"]),
        );
        if let Some(base_schema) = observation_base_schema {
            payload.insert(
                "scientific_observation_contract".into(),
                observation_contract(base_schema, workspace.get("protocol"))?,
            );
        }
    }
    let user_content = canonical_json_unsorted(&Value::Object(payload));
    Ok(vec![
        json!({
            "role": "system",
            "content": format!(
                "You are Tofu Research Foundry, an evidence-first autonomous research agent. {}",
                action_instructions(action)?
            )
        }),
        json!({
            "role": "user",
            "content": user_content,
        }),
    ])
}

fn parse_command_result_status(content: &str) -> Option<(i64, bool, bool)> {
    let marker = "\n[exit code: ";
    let idx = content.rfind(marker)?;
    let tail = &content[idx + marker.len()..];
    let end = tail.find(']')?;
    let inside = &tail[..end];
    let code_str = inside
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .next()?;
    let exit_code = code_str.parse::<i64>().ok()?;
    let lower = inside.to_ascii_lowercase();
    let timed_out = lower.contains("timed out") || lower.contains("timeout");
    let interrupted = lower.contains("interrupted") || lower.contains("aborted");
    Some((exit_code, timed_out, interrupted))
}

pub fn observed_tool_payload(
    row: &Value,
    content: &str,
    effective_run_cmd: &str,
    command_outcome: Option<&Value>,
    display_command: Option<&str>,
) -> (Option<Value>, Option<String>) {
    let mut command_state: Option<String> = None;
    let mut body: &str = content;
    let tool_name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    if (tool_name == "run_command" || tool_name == effective_run_cmd) && content.starts_with("$ ") {
        let outcome = if let Some(co) = command_outcome {
            if co.is_null() || co.as_object().is_some_and(|m| m.is_empty()) {
                None
            } else {
                let ec = co.get("exitCode").and_then(Value::as_i64).unwrap_or(1);
                let to = co.get("timedOut").and_then(Value::as_bool).unwrap_or(false);
                let intr = co
                    .get("interrupted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Some((ec, to, intr))
            }
        } else {
            parse_command_result_status(content)
        };
        let Some((exit_code, timed_out, interrupted)) = outcome else {
            return (None, Some("pending".to_string()));
        };
        // Keep a complete scientific report from a failed command even when
        // it falls beyond the retained stdout preview. Exit status still wins.
        let failed = exit_code != 0 || timed_out || interrupted;
        command_state = Some(if failed { "error" } else { "done" }.to_string());
        let Some(stdout) = command_stdout(content, display_command) else {
            return (None, Some("error".to_string()));
        };
        body = stdout;
    }
    match decode_observation_json(body) {
        Ok(val) => (Some(val), command_state),
        Err(_) => (None, command_state),
    }
}

pub fn build_tool_receipts(
    rounds: &[Value],
    observed_at: i64,
    effective_run_cmd: &str,
    command_outcomes: Option<&[Value]>,
    display_commands: Option<&[Value]>,
) -> ResearchResult<Vec<Value>> {
    if rounds.len() > MAX_TOOL_RECEIPTS {
        return Err(ResearchError::value_error(
            "research_tool_receipts_overflow: complete evidence requires paged receipt storage",
        ));
    }
    let mut receipts = Vec::with_capacity(rounds.len());
    for (idx, row) in rounds.iter().enumerate() {
        let Some(ro) = row.as_object() else {
            continue;
        };
        if let Some(captured) = ro.get("_researchReceipt").and_then(Value::as_object) {
            let mut receipt = captured.clone();
            let artifact = ro.get("outputArtifact").and_then(Value::as_object);
            let reference = ro
                .get("toolResultArtifactRef")
                .filter(|v| is_truthy_json(v))
                .or_else(|| {
                    artifact
                        .and_then(|a| a.get("artifactRef"))
                        .filter(|v| is_truthy_json(v))
                });
            if let Some(r) = reference {
                let rs = match r {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                receipt.insert("artifact_ref".into(), Value::String(rs));
            }
            receipts.push(Value::Object(receipt));
            continue;
        }
        let content = ro
            .get("toolContent")
            .map(|v| match v {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let excerpt = truncate_chars(&content, 4_000);
        let status = ro
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let co = command_outcomes.and_then(|a| a.get(idx));
        let dc = display_commands
            .and_then(|a| a.get(idx))
            .and_then(Value::as_str);
        let (structured, command_state) =
            observed_tool_payload(row, &content, effective_run_cmd, co, dc);
        let structured_error = structured
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|s| {
                s.get("isError") == Some(&Value::Bool(true))
                    || s.get("ok") == Some(&Value::Bool(false))
                    || s.get("success") == Some(&Value::Bool(false))
                    || s.get("error").is_some_and(is_truthy_json)
                    || matches!(
                        s.get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_lowercase()
                            .as_str(),
                        "error" | "failed" | "rejected"
                    )
            });
        let prefix_error = error_body(&excerpt).is_some();
        let normalized_status = if status == "rejected" {
            "rejected"
        } else if command_state.as_deref() == Some("error")
            || matches!(
                status.as_str(),
                "error" | "failed" | "aborted" | "cancelled" | "canceled"
            )
            || structured_error
            || prefix_error
        {
            "error"
        } else if command_state.as_deref() == Some("pending") {
            "pending"
        } else if status == "done" {
            "done"
        } else {
            "pending"
        };
        let digest = sha256_hex(content.as_bytes());
        let output_artifact = ro.get("outputArtifact").and_then(Value::as_object);
        let mut artifact_ref = ro
            .get("toolResultArtifactRef")
            .filter(|v| is_truthy_json(v))
            .or_else(|| {
                output_artifact
                    .and_then(|a| a.get("artifactRef"))
                    .filter(|v| is_truthy_json(v))
            })
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if artifact_ref.is_empty() && normalized_status == "done" {
            artifact_ref = format!("evidence:{}", &digest[..24]);
        }
        let mut receipt = Map::new();
        receipt.insert(
            "tool".into(),
            Value::String(
                ro.get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
        );
        receipt.insert(
            "call_id".into(),
            Value::String(
                ro.get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
        );
        receipt.insert(
            "status".into(),
            Value::String(normalized_status.to_string()),
        );
        receipt.insert("artifact_ref".into(), Value::String(artifact_ref));
        receipt.insert("result_digest".into(), Value::String(digest));
        receipt.insert("result_excerpt".into(), Value::String(excerpt));
        receipt.insert("observed_at".into(), json!(observed_at));

        let mut execution = if command_state.as_deref() == Some("error") {
            None
        } else {
            structured.as_ref().and_then(extract_execution_observation)
        };
        if execution.is_none() {
            if let Some(cs) = command_state.as_deref() {
                let st = match cs {
                    "done" => "completed",
                    "error" => "failed",
                    _ => "planned",
                };
                execution = Some(json!({"state": st}));
            }
        }
        if let Some(ex) = execution {
            receipt.insert("execution_observation".into(), ex);
        }
        if let Some(so) = structured.as_ref().and_then(Value::as_object) {
            let scientific_keys = [
                "scientific_observations",
                "scientific_audit",
                "scientific_outcome",
            ];
            if scientific_keys.iter().any(|k| so.contains_key(*k)) {
                let mut meas = Map::new();
                for k in scientific_keys {
                    if let Some(v) = so.get(k) {
                        meas.insert(k.into(), v.clone());
                    }
                }
                let compact = canonical_json_unsorted(&Value::Object(meas));
                if compact.chars().count() <= 4_000 {
                    receipt.insert("observation_excerpt".into(), Value::String(compact));
                } else {
                    receipt.insert("observation_incomplete".into(), json!(true));
                }
            }
        }
        // Capture a damaged report before preview truncation, independently
        // of process status. A successful exit cannot certify a JSON result.
        if !receipt.contains_key("observation_excerpt")
            && failed_observation_body(&content, dc).is_some_and(failed_scientific_marker)
        {
            receipt.insert("observation_incomplete".into(), json!(true));
        }
        receipts.push(Value::Object(receipt));
    }
    Ok(receipts)
}

pub fn merge_by_id(existing: &Value, proposed: &Value, prefix: &str) -> Vec<Value> {
    let mut keys: Vec<String> = Vec::new();
    let mut map: HashMap<String, Value> = HashMap::new();
    if let Some(arr) = existing.as_array() {
        for (idx, row) in arr.iter().enumerate() {
            if let Some(ro) = row.as_object() {
                let key = ro
                    .get("id")
                    .and_then(|v| match v {
                        Value::Null | Value::Bool(false) => None,
                        Value::String(s) if s.is_empty() => None,
                        Value::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    })
                    .unwrap_or_else(|| format!("{prefix}-{}", idx + 1));
                if !map.contains_key(&key) {
                    keys.push(key.clone());
                }
                map.insert(key, row.clone());
            }
        }
    }
    if let Some(arr) = proposed.as_array() {
        for (idx, row) in arr.iter().enumerate() {
            if let Some(ro) = row.as_object() {
                let key = ro
                    .get("id")
                    .and_then(|v| match v {
                        Value::Null | Value::Bool(false) => None,
                        Value::String(s) if s.is_empty() => None,
                        Value::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    })
                    .unwrap_or_else(|| format!("{prefix}-{}", map.len() + idx + 1));
                let mut item = ro.clone();
                item.insert("id".into(), Value::String(key.clone()));
                if !map.contains_key(&key) {
                    keys.push(key.clone());
                }
                map.insert(key, Value::Object(item));
            }
        }
    }
    keys.into_iter().filter_map(|k| map.remove(&k)).collect()
}

pub fn merge_bound_arguments(
    name: &str,
    effective_name: &str,
    arguments: &Value,
    bindings: &[Value],
) -> Value {
    let mut merged = Map::new();
    for binding in bindings {
        let tool = binding.get("tool").and_then(Value::as_str).unwrap_or("");
        if tool == name || tool == effective_name {
            if let Some(defaults) = binding.get("argument_defaults").and_then(Value::as_object) {
                for (k, v) in defaults {
                    merged.insert(k.clone(), v.clone());
                }
            }
            break;
        }
    }
    if let Some(args) = arguments.as_object() {
        for (k, v) in args {
            merged.insert(k.clone(), v.clone());
        }
    }
    Value::Object(merged)
}

pub fn observed_reference(
    value: &Value,
    receipts: &[Value],
    allowed_refs: Option<&HashSet<String>>,
) -> String {
    let reference = text_trim_max(Some(value), 1_000);
    if reference.is_empty() {
        return String::new();
    }
    let mut known: HashSet<String> = allowed_refs.cloned().unwrap_or_default();
    for row in receipts {
        if row.get("status").and_then(Value::as_str) == Some("done") {
            if let Some(ar) = row.get("artifact_ref").and_then(Value::as_str) {
                if !ar.is_empty() {
                    known.insert(ar.to_string());
                }
            }
        }
    }
    if known.contains(&reference) {
        return reference;
    }
    for row in receipts {
        if row.get("status").and_then(Value::as_str) != Some("done") {
            continue;
        }
        if row
            .get("execution_observation")
            .and_then(|e| e.get("job_id"))
            .and_then(Value::as_str)
            == Some(reference.as_str())
        {
            return reference;
        }
        let excerpt = row
            .get("result_excerpt")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Ok(observed) = decode_observation_json(excerpt) else {
            continue;
        };
        let mut stack = vec![observed];
        while let Some(v) = stack.pop() {
            match v {
                Value::String(s) if s == reference => return reference,
                Value::Object(m) => {
                    for (_, val) in m {
                        stack.push(val);
                    }
                }
                Value::Array(a) => {
                    for val in a {
                        stack.push(val);
                    }
                }
                _ => {}
            }
        }
    }
    String::new()
}

pub fn sanitize_claims(
    proposed: &Value,
    receipts: &[Value],
    allowed_refs: &HashSet<String>,
) -> Vec<Value> {
    let Some(arr) = proposed.as_array() else {
        return Vec::new();
    };
    let mut claims = Vec::new();
    for row in arr.iter().take(32) {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let mut claim = ro.clone();
        let mut refs: Vec<String> = Vec::new();
        if let Some(ev_refs) = ro.get("evidence_refs").and_then(Value::as_array) {
            for r in ev_refs.iter().take(24) {
                let obs = observed_reference(r, receipts, Some(allowed_refs));
                if !obs.is_empty() && !refs.contains(&obs) {
                    refs.push(obs);
                }
            }
        }
        if claim.get("status").and_then(Value::as_str) == Some("supported") && refs.is_empty() {
            claim.insert("status".into(), json!("draft"));
        }
        claim.insert(
            "evidence_refs".into(),
            Value::Array(refs.into_iter().map(Value::String).collect()),
        );
        claims.push(Value::Object(claim));
    }
    claims
}

pub fn sanitize_visuals(
    proposed: &Value,
    receipts: &[Value],
    allowed_refs: &HashSet<String>,
) -> Vec<Value> {
    let Some(arr) = proposed.as_array() else {
        return Vec::new();
    };
    let mut visuals = Vec::new();
    for row in arr.iter().take(24) {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let mut visual = ro.clone();
        for field in ["data_ref", "script_ref", "output_ref"] {
            let obs = observed_reference(
                ro.get(field).unwrap_or(&Value::Null),
                receipts,
                Some(allowed_refs),
            );
            visual.insert(field.into(), Value::String(obs));
        }
        let has_data = visual
            .get("data_ref")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_script = visual
            .get("script_ref")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_output = visual
            .get("output_ref")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let st = visual.get("status").and_then(Value::as_str).unwrap_or("");
        if st == "verified" && !(has_data && has_script && has_output) {
            visual.insert(
                "status".into(),
                json!(if has_output { "generated" } else { "planned" }),
            );
        } else if st == "generated" && !has_output {
            visual.insert("status".into(), json!("planned"));
        }
        visuals.push(Value::Object(visual));
    }
    visuals
}

pub fn retain_completed_run(workspace: &Value, run: &Value) -> ResearchResult<Value> {
    let mut existing: HashMap<String, &Value> = HashMap::new();
    if let Some(runs) = workspace.get("runs").and_then(Value::as_array) {
        for r in runs {
            if let Some(ro) = r.as_object() {
                if let Some(id) = ro.get("id").and_then(Value::as_str) {
                    existing.insert(id.to_string(), r);
                }
            }
        }
    }
    let run_id = run.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(prior) = existing.get(run_id).copied() else {
        return Ok(run.clone());
    };
    let prior_exec = prior
        .get("execution_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prior_st = prior.get("status").and_then(Value::as_str).unwrap_or("");
    let completed = protected_observation(prior)
        || (prior_exec.is_empty() && matches!(prior_st, "passed" | "inconclusive"));
    if !completed {
        return Ok(run.clone());
    }
    let identity = run_result_identity(run)?;
    if run_result_identity(prior)? == identity {
        return Ok(prior.clone());
    }
    let witness = canonical_json_unsorted(&json!([run_id, identity]));
    let new_id = format!("run-{}", &sha256_hex(witness.as_bytes())[..40]);
    let mut retained = run.as_object().cloned().unwrap_or_default();
    retained.insert("id".into(), Value::String(new_id.clone()));
    if let Some(collision) = existing.get(&new_id).copied() {
        if run_result_identity(collision)? != identity {
            return Err(ResearchError::value_error(
                "Research result identity conflicts with retained evidence",
            ));
        }
        return Ok(collision.clone());
    }
    Ok(Value::Object(retained))
}

fn receipt_facts(row: &Value) -> Value {
    let mut m = row.as_object().cloned().unwrap_or_default();
    m.remove("observed_at");
    Value::Object(m)
}

fn protected_observation(run: &Value) -> bool {
    match run.get("execution_status").and_then(Value::as_str) {
        Some("completed") => true,
        Some("failed") => run_has_measurement(run),
        _ => false,
    }
}

fn explicit_source(row: &Value) -> Option<(&str, &str)> {
    let task = row.get("source_task_id")?.as_str()?;
    let call = row.get("call_id")?.as_str()?;
    (!task.is_empty() && !call.is_empty()).then_some((task, call))
}

/// Consume an explicit source once. A fresh call in the same batch cannot
/// reattach an old measurement to a new run or a different hypothesis.
fn fresh_receipts(runs: &[Value], receipts: &[Value]) -> ResearchResult<Vec<Value>> {
    let mut sources: HashMap<(&str, &str), Vec<&Value>> = HashMap::new();
    for run in runs.iter().filter(|r| protected_observation(r)) {
        for row in run["tool_receipts"].as_array().into_iter().flatten() {
            if let Some(source) = explicit_source(row) {
                sources.entry(source).or_default().push(row);
            }
        }
    }
    let mut fresh = Vec::new();
    for row in receipts {
        if let Some(source) = explicit_source(row) {
            let matches = sources.entry(source).or_default();
            if !matches.is_empty() {
                let facts = receipt_facts(row);
                if matches.iter().any(|prior| receipt_facts(prior) != facts) {
                    return Err(ResearchError::value_error(
                        "Research receipt source identity conflicts with retained observation",
                    ));
                }
                continue;
            }
            matches.push(row);
        }
        fresh.push(row.clone());
    }
    Ok(fresh)
}

pub fn completed_receipt_replay(runs: &[Value], receipts: &[Value]) -> ResearchResult<bool> {
    Ok(!receipts.is_empty() && fresh_receipts(runs, receipts)?.is_empty())
}

pub fn continue_pending_receipts_inline(
    prior: Option<&Value>,
    receipts: &[Value],
    workspace: &Value,
) -> ResearchResult<Vec<Value>> {
    let Some(prior) = prior else {
        return Ok(receipts.to_vec());
    };
    let prior_exec = prior
        .get("execution_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(prior_exec, "planned" | "queued" | "running") {
        return Ok(receipts.to_vec());
    }
    let paged = prior
        .get("receipt_history")
        .and_then(|h| h.get("head"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if paged {
        return Err(ResearchError::value_error(
            "Research paged receipt continuation requires a complete streamed evidence reducer",
        ));
    }
    let basis = dependency_digests(workspace)?;
    for (k, v) in [
        ("protocol_digest", basis.protocol_digest.as_str()),
        ("hypothesis_digest", basis.hypothesis_digest.as_str()),
    ] {
        if let Some(pv) = prior.get(k).and_then(Value::as_str) {
            if !pv.is_empty() && pv != v {
                return Err(ResearchError::value_error(
                    "Research pending run cannot be rebound to a different scientific basis",
                ));
            }
        }
    }
    merge_pending_receipt_rows(prior, receipts)
}

pub fn merge_pending_receipt_rows(prior: &Value, receipts: &[Value]) -> ResearchResult<Vec<Value>> {
    let mut merged = prior
        .get("tool_receipts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for incoming in receipts {
        let st = incoming
            .get("source_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ci = incoming
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let matches: Vec<&Value> = if !st.is_empty() && !ci.is_empty() {
            merged
                .iter()
                .filter(|r| {
                    r.get("source_task_id").and_then(Value::as_str) == Some(st)
                        && r.get("call_id").and_then(Value::as_str) == Some(ci)
                })
                .collect()
        } else {
            Vec::new()
        };
        if !matches.is_empty() {
            let inc_facts = receipt_facts(incoming);
            if matches.iter().any(|r| receipt_facts(r) != inc_facts) {
                return Err(ResearchError::value_error(
                    "Research receipt source identity conflicts with retained observation",
                ));
            }
            continue;
        }
        merged.push(incoming.clone());
    }
    if merged.len() > MAX_TOOL_RECEIPTS {
        return Err(ResearchError::value_error(
            "research_tool_receipts_overflow: complete evidence requires paged receipt storage",
        ));
    }
    Ok(merged)
}

pub fn frozen_basis_identity(value: &Value, _kind: &str) -> ResearchResult<String> {
    let encoded = canonical_json_sorted(value);
    Ok(sha256_hex(encoded.as_bytes()))
}

pub fn frozen_hypothesis_identity(workspace: &Value) -> ResearchResult<String> {
    let payload = hypothesis_identity_payload(workspace);
    frozen_basis_identity(&payload, "hypothesis")
}

pub fn require_experiment_decision_rule(workspace: &Value) -> ResearchResult<()> {
    let protocol = workspace.get("protocol").and_then(Value::as_object);
    let Some(po) = protocol else {
        return Err(ResearchError::bad_request(
            "research_decision_rule_required: freeze metric direction, effect threshold and SE multiplier before execution",
            "decision_rule",
        ));
    };
    let Some(rule) = po.get("decision_rule") else {
        return Err(ResearchError::bad_request(
            "research_decision_rule_required: freeze metric direction, effect threshold and SE multiplier before execution",
            "decision_rule",
        ));
    };
    normalize_decision_rule(rule)?;
    let seeds = po.get("random_seeds").and_then(Value::as_array);
    let valid_seeds = seeds.is_some_and(|arr| {
        if !(2..=32).contains(&arr.len()) {
            return false;
        }
        let mut seen = HashSet::new();
        for s in arr {
            let Some(n) = as_exact_i64(s) else {
                return false;
            };
            if !seen.insert(n) {
                return false;
            }
        }
        true
    });
    if !valid_seeds {
        return Err(ResearchError::bad_request(
            "research_paired_seeds_required: freeze 2..32 distinct integer seeds before execution",
            "random_seeds",
        ));
    }
    let missing: Vec<&str> = ["dataset", "primary_metric", "baseline"]
        .into_iter()
        .filter(|k| {
            po.get(*k)
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
        })
        .collect();
    if !missing.is_empty() {
        return Err(ResearchError::bad_request(
            format!(
                "research_measurement_context_required: freeze {} before execution",
                missing.join(", ")
            ),
            "protocol",
        ));
    }
    Ok(())
}

pub fn stamp_experiment_receipts(
    receipts: &[Value],
    task_id: &str,
    bindings: &[Value],
) -> ResearchResult<Vec<Value>> {
    let mut out = Vec::with_capacity(receipts.len());
    for receipt in receipts {
        let mut r = receipt.as_object().cloned().unwrap_or_default();
        if r.get("source_task_id")
            .is_some_and(|v| v.as_str() != Some(task_id))
        {
            return Err(ResearchError::value_error(
                "Research execution cannot replace the source task of a receipt",
            ));
        }
        r.insert("source_task_id".into(), Value::String(task_id.to_string()));
        if let Some(obs) = r.get("execution_observation").and_then(Value::as_object) {
            let mut obs_m = obs.clone();
            let tool = r.get("tool").and_then(Value::as_str).unwrap_or("");
            let scope = provider_scope_for_tool(tool, bindings);
            if let Some(existing_scope) = obs_m.get("provider_scope") {
                if !existing_scope.is_null() && existing_scope.as_str() != Some(scope.as_str()) {
                    return Err(ResearchError::value_error(
                        "Research execution observation cannot replace its provider scope",
                    ));
                }
            }
            obs_m.insert("provider_scope".into(), Value::String(scope));
            let norm = normalize_execution_observation(&Value::Object(obs_m))?;
            r.insert("execution_observation".into(), norm);
        }
        out.push(Value::Object(r));
    }
    Ok(out)
}

pub fn apply_action_result_core(
    action: &str,
    workspace: &Value,
    payload: &Value,
    receipts: &[Value],
    task_id: &str,
    bindings: &[Value],
    now: i64,
    consumed_replay: bool,
    pre_continued_receipts: Option<&[Value]>,
    pre_execution_status: Option<&str>,
    parsed_publish_provider: Option<&str>,
    effective_run_cmd: &str,
) -> ResearchResult<Value> {
    let mut draft = workspace.as_object().cloned().unwrap_or_default();
    let done: Vec<Value> = receipts
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("done"))
        .cloned()
        .collect();
    let mut stamped_claims: Vec<Value> = Vec::new();

    match action {
        "experiment" => {
            let norm_runs = normalize_run_evidence(draft.get("runs").unwrap_or(&Value::Null))?;
            draft.insert("runs".into(), Value::Array(norm_runs.clone()));
            let proposed = payload
                .get("run")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let default_run_id = format!("run-{}", &sha256_hex(task_id.as_bytes())[..40]);
            let run_id = truncate_chars(
                proposed
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&default_run_id),
                96,
            );
            let stamped = if let Some(pre) = pre_continued_receipts {
                pre.to_vec()
            } else {
                stamp_experiment_receipts(receipts, task_id, bindings)?
            };
            let prior = norm_runs
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(run_id.as_str()));
            let paged_pending = prior.is_some_and(|p| {
                p.get("receipt_history")
                    .and_then(|h| h.get("head"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    && matches!(
                        p.get("execution_status").and_then(Value::as_str),
                        Some("planned" | "queued" | "running")
                    )
            });
            let inline_delivery = pre_continued_receipts.is_none() && !stamped.is_empty();
            let stamped = if inline_delivery {
                fresh_receipts(&norm_runs, &stamped)?
            } else {
                stamped
            };
            if pre_continued_receipts.is_none()
                && (consumed_replay || (inline_delivery && stamped.is_empty()))
            {
                let norm = normalize_program_fields(&Value::Object(draft.clone()))?;
                if let Some(no) = norm.as_object() {
                    for (k, v) in no {
                        draft.insert(k.clone(), v.clone());
                    }
                }
                return Ok(Value::Object(draft));
            }
            let effective_receipts = if pre_continued_receipts.is_some() {
                stamped
            } else {
                continue_pending_receipts_inline(prior, &stamped, workspace)?
            };
            let parsed_states =
                iter_execution_states(&effective_receipts, bindings, effective_run_cmd)?;
            let execution_receipts: Vec<Value> =
                parsed_states.iter().map(|(r, _)| r.clone()).collect();
            let execution_status = if let Some(st) = pre_execution_status {
                st.to_string()
            } else {
                reduce_execution_state(&parsed_states)?
            };
            let mut evidence_receipts: Vec<Value> = parsed_states
                .iter()
                .filter(|(r, st)| {
                    st == "completed" && r.get("status").and_then(Value::as_str) == Some("done")
                })
                .map(|(r, _)| r.clone())
                .collect();
            if execution_status != "completed" {
                evidence_receipts.clear();
            }
            let mut evidence_refs: Vec<String> = Vec::new();
            for row in &evidence_receipts {
                if let Some(ar) = row.get("artifact_ref").and_then(Value::as_str) {
                    if !ar.is_empty() && !evidence_refs.contains(&ar.to_string()) {
                        evidence_refs.push(ar.to_string());
                    }
                }
            }
            if let Some(prop_refs) = proposed.get("artifact_refs").and_then(Value::as_array) {
                for r in prop_refs.iter().take(24) {
                    let obs = observed_reference(r, &evidence_receipts, None);
                    if !obs.is_empty() && !evidence_refs.contains(&obs) {
                        evidence_refs.push(obs);
                    }
                }
            }
            let mut requested_status = proposed
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("inconclusive")
                .to_string();
            if !matches!(
                requested_status.as_str(),
                "passed" | "failed" | "inconclusive"
            ) {
                requested_status = "inconclusive".to_string();
            }
            if evidence_receipts.is_empty() {
                requested_status = "planned".to_string();
            } else if requested_status == "passed" && evidence_refs.is_empty() {
                requested_status = "inconclusive".to_string();
            }
            if execution_status == "failed"
                && prior.is_some_and(|p| {
                    p.get("receipt_history")
                        .and_then(|h| h.get("head"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                })
            {
                requested_status = "failed".to_string();
            }
            let spec_val = json!({
                "hypothesis": draft.get("hypothesis").cloned().unwrap_or(Value::Null),
                "protocol": draft.get("protocol").cloned().unwrap_or(Value::Null),
                "label": proposed.get("label").cloned().unwrap_or(Value::Null),
            });
            let spec_json = python_json_dumps_default(&spec_val);
            let spec_digest = sha256_hex(spec_json.as_bytes());
            let remote_job_id = observed_reference(
                proposed.get("remote_job_id").unwrap_or(&Value::Null),
                &execution_receipts,
                None,
            );
            let backend = execution_receipts
                .iter()
                .find_map(|r| {
                    r.get("tool")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .unwrap_or_default();
            let mut reducer = crate::research::science_reduction::ScientificReceiptReducer::new(
                workspace["protocol"].clone(),
                Vec::new(),
                false,
            );
            if execution_status == "completed" {
                for (receipt, state) in &parsed_states {
                    reducer.observe_execution(receipt, state, None);
                }
            }
            let outcome = reducer.reported_outcome();
            let deps = dependency_digests(workspace)?;
            let mut run = proposed;
            run.insert("id".into(), Value::String(run_id.clone()));
            run.insert("status".into(), Value::String(requested_status));
            run.insert(
                "protocol_digest".into(),
                Value::String(deps.protocol_digest),
            );
            run.insert(
                "hypothesis_digest".into(),
                Value::String(deps.hypothesis_digest),
            );
            run.insert(
                "execution_status".into(),
                Value::String(execution_status.clone()),
            );
            run.insert("scientific_outcome".into(), Value::String(outcome));
            run.insert(
                "artifact_ref".into(),
                Value::String(evidence_refs.first().cloned().unwrap_or_default()),
            );
            run.insert(
                "artifact_refs".into(),
                Value::Array(evidence_refs.iter().cloned().map(Value::String).collect()),
            );
            run.insert("task_id".into(), Value::String(task_id.to_string()));
            run.insert("backend".into(), Value::String(backend));
            run.insert("remote_job_id".into(), Value::String(remote_job_id));
            run.insert("spec_digest".into(), Value::String(spec_digest));
            run.insert("tool_receipts".into(), Value::Array(effective_receipts));
            run.insert(
                "finished_at".into(),
                json!(
                    if matches!(execution_status.as_str(), "completed" | "failed") {
                        now
                    } else {
                        0
                    }
                ),
            );
            run.insert("updated_at".into(), json!(now));
            run.remove("receipt_evidence");
            run.remove("receipt_progress");
            if paged_pending {
                if let Some(rh) = prior.and_then(|p| p.get("receipt_history")) {
                    run.insert("receipt_history".into(), rh.clone());
                }
                if let Some(rp) = prior
                    .and_then(|p| p.get("receipt_progress"))
                    .filter(|v| is_truthy_json(v))
                {
                    run.insert("receipt_progress".into(), rp.clone());
                }
            } else {
                run.remove("receipt_history");
            }
            let retained_run =
                retain_completed_run(&Value::Object(draft.clone()), &Value::Object(run))?;
            let final_run_id = retained_run
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(&run_id)
                .to_string();
            let merged_runs = merge_by_id(
                draft.get("runs").unwrap_or(&Value::Null),
                &Value::Array(vec![retained_run]),
                "run",
            );
            draft.insert("runs".into(), Value::Array(merged_runs));

            let mut proposed_claims = payload.get("claims").cloned().unwrap_or_else(|| json!([]));
            if final_run_id != run_id {
                if let Some(arr) = proposed_claims.as_array_mut() {
                    for claim in arr {
                        if let Some(co) = claim.as_object_mut() {
                            if let Some(er) = co.get("evidence_refs").and_then(Value::as_array) {
                                let mapped: Vec<Value> = er
                                    .iter()
                                    .map(|r| {
                                        if r.as_str() == Some(run_id.as_str()) {
                                            Value::String(final_run_id.clone())
                                        } else {
                                            r.clone()
                                        }
                                    })
                                    .collect();
                                co.insert("evidence_refs".into(), Value::Array(mapped));
                            }
                        }
                    }
                }
            }
            let mut allowed_refs: HashSet<String> = evidence_refs.into_iter().collect();
            allowed_refs.insert(final_run_id);
            allowed_refs.insert(task_id.to_string());
            let claims = sanitize_claims(&proposed_claims, &evidence_receipts, &allowed_refs);
            stamped_claims = claims.clone();
            let merged_claims = merge_by_id(
                draft.get("claims").unwrap_or(&Value::Null),
                &Value::Array(claims),
                "claim",
            );
            draft.insert("claims".into(), Value::Array(merged_claims));
            draft.insert(
                "stage".into(),
                json!(if !evidence_receipts.is_empty() {
                    "evidence"
                } else {
                    "experiment"
                }),
            );
        }
        "analyze" => {
            let mut allowed_refs: HashSet<String> = HashSet::new();
            if let Some(runs) = draft.get("runs").and_then(Value::as_array) {
                for run in runs {
                    if let Some(ro) = run.as_object() {
                        if let Some(ar) = ro.get("artifact_refs").and_then(Value::as_array) {
                            for r in ar {
                                let s = text_trim_max(Some(r), 1_000);
                                if !s.is_empty() {
                                    allowed_refs.insert(s);
                                }
                            }
                        }
                        for k in ["artifact_ref", "id", "task_id"] {
                            let s = text_trim_max(ro.get(k), 1_000);
                            if !s.is_empty() {
                                allowed_refs.insert(s);
                            }
                        }
                    }
                }
            }
            let claims = sanitize_claims(
                payload.get("claims").unwrap_or(&Value::Null),
                &done,
                &allowed_refs,
            );
            let figures = sanitize_visuals(
                payload.get("figures").unwrap_or(&Value::Null),
                &done,
                &allowed_refs,
            );
            let tables = sanitize_visuals(
                payload.get("tables").unwrap_or(&Value::Null),
                &done,
                &allowed_refs,
            );
            stamped_claims = claims.clone();
            draft.insert(
                "claims".into(),
                Value::Array(merge_by_id(
                    draft.get("claims").unwrap_or(&Value::Null),
                    &Value::Array(claims),
                    "claim",
                )),
            );
            draft.insert(
                "figures".into(),
                Value::Array(merge_by_id(
                    draft.get("figures").unwrap_or(&Value::Null),
                    &Value::Array(figures),
                    "figure",
                )),
            );
            draft.insert(
                "tables".into(),
                Value::Array(merge_by_id(
                    draft.get("tables").unwrap_or(&Value::Null),
                    &Value::Array(tables),
                    "table",
                )),
            );
            draft.insert("stage".into(), json!("evidence"));
        }
        "manuscript" => {
            let proposed = payload.get("manuscript").and_then(Value::as_object);
            let mut reviewed =
                proposed.is_some_and(|p| p.keys().any(|k| k != "scientific_dependency_digest"));
            if let Some(po) = proposed {
                let mut ms = draft
                    .get("manuscript")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (k, v) in po {
                    ms.insert(k.clone(), v.clone());
                }
                draft.insert("manuscript".into(), Value::Object(ms));
            }
            let mut path_order: Vec<String> = Vec::new();
            let mut current: HashMap<String, Value> = HashMap::new();
            if let Some(sfs) = draft.get("source_files").and_then(Value::as_array) {
                for row in sfs {
                    if let Some(p) = row
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if !current.contains_key(p) {
                            path_order.push(p.to_string());
                        }
                        current.insert(p.to_string(), row.clone());
                    }
                }
            }
            if let Some(updates) = payload.get("source_updates").and_then(Value::as_array) {
                for row in updates.iter().take(24) {
                    if let Some(ro) = row.as_object() {
                        let path = normalize_source_path(ro.get("path").unwrap_or(&Value::Null));
                        if !path.is_empty() {
                            reviewed = true;
                            if !current.contains_key(&path) {
                                path_order.push(path.clone());
                            }
                            let content = ro
                                .get("content")
                                .map(|v| match v {
                                    Value::Null => String::new(),
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                })
                                .unwrap_or_default();
                            current.insert(
                                path.clone(),
                                json!({
                                    "path": path,
                                    "content": content,
                                    "updated_at": now,
                                }),
                            );
                        }
                    }
                }
            }
            let cur_files: Vec<Value> = path_order
                .into_iter()
                .filter_map(|p| current.remove(&p))
                .collect();
            draft.insert("source_files".into(), Value::Array(cur_files));
            let scaffolded = scaffold_source_files(&Value::Object(draft.clone()), now)?;
            draft.insert("source_files".into(), Value::Array(scaffolded));

            let dep_digest = if reviewed {
                scientific_dependency_digest(&Value::Object(draft.clone()))?
            } else {
                workspace
                    .get("manuscript")
                    .and_then(|m| m.get("scientific_dependency_digest"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let ms = draft
                .entry("manuscript".to_string())
                .or_insert_with(|| json!({}));
            if let Some(mso) = ms.as_object_mut() {
                mso.insert(
                    "scientific_dependency_digest".into(),
                    Value::String(dep_digest),
                );
            }
            draft.insert("stage".into(), json!("writing"));
        }
        "compile" => {
            return Err(ResearchError::value_error(
                "Model output cannot create a Research compilation receipt",
            ));
        }
        "publish" => {
            let publish_binding = bindings
                .iter()
                .find(|b| b.get("capability").and_then(Value::as_str) == Some("publication.push"));
            let bound_tool = publish_binding
                .and_then(|b| b.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let publication_receipts: Vec<Value> = receipts
                .iter()
                .filter(|r| {
                    r.get("status").and_then(Value::as_str) == Some("done")
                        && r.get("tool").and_then(Value::as_str) == Some(bound_tool)
                        && !bound_tool.is_empty()
                })
                .cloned()
                .collect();
            let published = !publication_receipts.is_empty();
            let requested = payload
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("failed");
            let status = if requested == "published" && published {
                "published"
            } else if matches!(requested, "conflict" | "failed") {
                requested
            } else {
                "failed"
            };
            let provider = parsed_publish_provider
                .filter(|s| !s.is_empty())
                .unwrap_or(bound_tool);
            let detail = payload
                .get("detail")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| payload.get("summary").and_then(Value::as_str))
                .unwrap_or("");
            draft.insert(
                "publication".into(),
                json!({
                    "provider": provider,
                    "status": status,
                    "project_ref": observed_reference(
                        payload.get("project_ref").unwrap_or(&Value::Null),
                        &publication_receipts,
                        None,
                    ),
                    "project_url": observed_reference(
                        payload.get("project_url").unwrap_or(&Value::Null),
                        &publication_receipts,
                        None,
                    ),
                    "source_digest": source_tree_digest(draft.get("source_files").unwrap_or(&Value::Null)),
                    "published_at": if status == "published" { now } else { 0 },
                    "detail": detail,
                }),
            );
            draft.insert("stage".into(), json!("submission"));
        }
        _ => {}
    }

    if action == "experiment" || action == "analyze" {
        let proposed_ids: HashSet<String> = stamped_claims
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_str).map(ToString::to_string))
            .collect();
        let draft_val = Value::Object(draft.clone());
        let normalized_runs_val = normalize_program_fields(&draft_val)?;
        let normalized_runs = normalized_runs_val
            .get("runs")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let deps = dependency_digests(&draft_val)?;
        if let Some(claims) = draft.get_mut("claims").and_then(Value::as_array_mut) {
            for claim in claims {
                let cid = claim
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if proposed_ids.contains(&cid) {
                    if let Some(co) = claim.as_object_mut() {
                        co.insert(
                            "protocol_digest".into(),
                            Value::String(deps.protocol_digest.clone()),
                        );
                        co.insert(
                            "hypothesis_digest".into(),
                            Value::String(deps.hypothesis_digest.clone()),
                        );
                    }
                    let ev_dig = claim_evidence_digest(claim, normalized_runs);
                    if let Some(co) = claim.as_object_mut() {
                        co.insert("evidence_digest".into(), Value::String(ev_dig));
                    }
                }
            }
        }
    }

    let normalized = normalize_program_fields(&Value::Object(draft.clone()))?;
    if let Some(no) = normalized.as_object() {
        for (k, v) in no {
            draft.insert(k.clone(), v.clone());
        }
    }
    Ok(Value::Object(draft))
}

pub fn normalize_and_dedup_pending_receipts(
    prior: &Value,
    receipts: &[Value],
    seen_identities: &HashSet<(String, String)>,
) -> ResearchResult<Vec<Value>> {
    let norm = normalize_tool_receipts(&Value::Array(receipts.to_vec()))?;
    let filtered: Vec<Value> = norm
        .into_iter()
        .filter(|row| {
            let st = row
                .get("source_task_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ci = row.get("call_id").and_then(Value::as_str).unwrap_or("");
            !seen_identities.contains(&(st.to_string(), ci.to_string()))
        })
        .collect();
    merge_pending_receipt_rows(prior, &filtered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_v9_failed_command_keeps_measurement_outside_the_log_preview() {
        let content = format!(
            "$ train\n{}\n[exit code: 1]",
            json!({"log":"x".repeat(4100), "scientific_outcome":"refuted", "state":"completed"})
        );
        let receipts = build_tool_receipts(
            &[json!({"toolName":"run_command","toolContent":content,"status":"done"})],
            10,
            "run_command",
            None,
            Some(&[json!("train")]),
        )
        .unwrap();
        let receipt = &receipts[0];
        assert_eq!(receipt["status"], "error");
        assert_eq!(receipt["execution_observation"]["state"], "failed");
        assert_eq!(receipt["artifact_ref"], "");
        assert_eq!(
            receipt["observation_excerpt"],
            r#"{"scientific_outcome":"refuted"}"#
        );
    }

    #[test]
    fn audit_v9_failed_command_marks_unreadable_science_before_truncating_the_log() {
        let content = format!(
            "$ train\n{}\n{{\"scientific_observations\":NaN}}\n[exit code: 1]",
            "x".repeat(4100),
        );
        let rows = build_tool_receipts(
            &[json!({"toolName":"run_command","toolContent":content,"status":"done"})],
            10,
            "run_command",
            None,
            Some(&[json!("train")]),
        )
        .unwrap();
        let receipt = &rows[0];
        assert_eq!(receipt["status"], "error");
        assert!(!receipt["result_excerpt"]
            .as_str()
            .unwrap()
            .contains("scientific"));
        assert_eq!(receipt["observation_incomplete"], true);
    }

    #[test]
    fn audit_v9_failed_measurements_cannot_be_selected_away_by_a_successful_retry() {
        use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;
        use crate::research::science_reduction::reduce_scientific_receipts;

        let (protocol, _, good) = sample_protocol_and_observation(&[0.9, 0.91], &[0.7, 0.72], "r1");
        let (_, _, mut failed) = sample_protocol_and_observation(&[0.7, 0.72], &[0.9, 0.91], "r2");
        failed["call_id"] = json!("call-failed");
        failed["result_digest"] = json!("c".repeat(64));
        let workspace = json!({"protocol":protocol,"hypothesis":"Our approach improves accuracy."});
        let apply = |prior: Value| {
            let result = apply_action_result_core(
                "experiment",
                &workspace,
                &json!({"run":{"status":"passed","id":"run-1","label":"paired"}}),
                &[prior, good.clone()],
                "exp-task-1",
                &[],
                10,
                false,
                None,
                None,
                None,
                "run_command",
            )
            .unwrap();
            result["runs"][0].clone()
        };
        for status in ["error", "done"] {
            failed["status"] = json!(status);
            failed["execution_observation"] = json!({"state":"failed"});
            let run = apply(failed.clone());
            assert_eq!(run["execution_status"], "completed");
            assert_eq!(run["artifact_refs"], json!(["r1"]));
            assert_eq!(run["scientific_outcome"], "inconclusive", "{status}");
            let replay = reduce_scientific_receipts(
                run["tool_receipts"].as_array().unwrap(),
                "supported",
                protocol.clone(),
                vec!["r1".into()],
                None,
            );
            assert_eq!(replay["scientific_outcome"], "inconclusive");
            assert_eq!(replay["outcome_consistent"], false);
        }
        // A failed setup command supplied no measurement to select away.
        failed["status"] = json!("error");
        failed["result_excerpt"] = json!("setup failed");
        assert_eq!(apply(failed.clone())["scientific_outcome"], "supported");
        failed["result_excerpt"] = json!(r#"unknown option "scientific_outcome""#);
        assert_eq!(apply(failed.clone())["scientific_outcome"], "supported");
        failed["result_excerpt"] = json!(r#"{"scientific_\u006futcome":"refuted"}"#);
        assert_eq!(apply(failed)["scientific_outcome"], "inconclusive");

        for body in [
            r#"{"scientific_outcome":"refuted""#,
            r#"{"scientific_outcome":"supported","scientific_outcome":"refuted"}"#,
            "starting trial\n{\"scientific_observations\":NaN}",
        ] {
            let content = format!("$ train\n{body}\n[exit code: 1]");
            let mut receipts = build_tool_receipts(
                &[json!({"toolName":"run_command","toolContent":content,"status":"done"})],
                10,
                "run_command",
                None,
                None,
            )
            .unwrap();
            let run = apply(receipts.remove(0));
            assert_eq!(run["scientific_outcome"], "inconclusive", "{body}");
            let replay = reduce_scientific_receipts(
                run["tool_receipts"].as_array().unwrap(),
                "supported",
                protocol.clone(),
                vec!["r1".into()],
                None,
            );
            assert_eq!(replay["outcome_consistent"], false, "{body}");
        }
    }

    #[test]
    fn experiment_replay_preserves_measured_failures_without_turning_them_into_refutations() {
        use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;
        let (protocol, _, measured) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        let workspace = json!({"protocol":protocol,"hypothesis":"Registered hypothesis"});
        let apply = |workspace: &Value, task: &str, run: &str, receipts: &[Value]| {
            apply_action_result_core(
                "experiment",
                workspace,
                &json!({
                    "run":{"id":run,"status":"passed"},
                    "claims":[{"id":"c","status":"supported","text":"Measured improvement",
                        "evidence_refs":["art-pos"]}]
                }),
                receipts,
                task,
                &[],
                10,
                false,
                None,
                None,
                None,
                "run_command",
            )
            .unwrap()
        };
        let failed = |body: &str| {
            let raw = json!({"toolName":"run_command","toolCallId":"call-1","status":"done",
                "toolContent": format!("$ train\n{body}\n[exit code: 1]")});
            let rows = build_tool_receipts(&[raw], 10, "run_command", None, None).unwrap();
            apply(&workspace, "old-task", "trial", &rows)
        };
        let failed_trial = failed(r#"{"scientific_outcome":"refuted"}"#);
        assert_eq!(failed_trial["runs"][0]["execution_status"], "failed");
        for run_id in ["retry", "trial"] {
            let result = apply(
                &failed_trial,
                "exp-task-1",
                run_id,
                std::slice::from_ref(&measured),
            );
            assert_eq!(result["runs"].as_array().unwrap().len(), 2);
            assert_eq!(result["runs"][0], failed_trial["runs"][0]);
            assert_eq!(result["decision"]["status"], "inconclusive");
            assert_eq!(result["claims"][0]["status"], "contested");
            assert_eq!(result["manuscript_audit"]["passed"], false);
        }
        assert!(
            validate_workspace_save_runs(&json!([]), &failed_trial["runs"], None, None, true)
                .is_err()
        );
        let setup = failed("environment unavailable");
        let recovered = apply(&setup, "exp-task-1", "trial", &[measured]);
        assert_eq!(recovered["decision"]["status"], "retain");
        assert_eq!(recovered["claims"][0]["status"], "supported");
        assert_eq!(recovered["manuscript_audit"]["passed"], true);
    }

    #[test]
    fn experiment_replay_never_ignores_a_damaged_scientific_report_after_the_preview() {
        use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;
        use crate::research::science_reduction::reduce_scientific_receipts;
        let (protocol, _, good) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        for trailer in ["\n[exit code: 0]", ""] {
            let raw = json!({"toolName":"run_command","toolCallId":"other","status":"done",
                "toolContent":format!("$ trial\n{}\n{{\"scientific_observations\":NaN}}{trailer}", "x".repeat(4100))});
            let mut rows = build_tool_receipts(&[raw], 1, "run_command", None, None).unwrap();
            assert_eq!(rows[0]["observation_incomplete"], true);
            rows.push(good.clone());
            let review = reduce_scientific_receipts(
                &rows,
                "supported",
                protocol.clone(),
                vec!["art-pos".into()],
                None,
            );
            assert_eq!(review["outcome_consistent"], false);
        }
    }

    #[test]
    fn experiment_replay_rejects_conflicting_sources_and_collapses_identical_deliveries() {
        use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;
        let (protocol, _, measured) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        let workspace = json!({"protocol":protocol,"hypothesis":"Registered hypothesis"});
        let apply = |workspace: &Value, receipts: &[Value]| {
            apply_action_result_core(
                "experiment",
                workspace,
                &json!({"run":{"id":"trial","status":"passed"}}),
                receipts,
                "exp-task-1",
                &[],
                10,
                false,
                None,
                None,
                None,
                "run_command",
            )
        };
        let mut repeated = measured.clone();
        repeated["observed_at"] = json!(100);
        let result = apply(&workspace, &[measured.clone(), repeated.clone()]).unwrap();
        assert_eq!(
            result["runs"][0]["tool_receipts"].as_array().unwrap().len(),
            1
        );
        assert_eq!(result["runs"][0]["scientific_outcome"], "supported");
        let replay = apply(&result, std::slice::from_ref(&repeated)).unwrap();
        assert_eq!(result["runs"], replay["runs"]);
        repeated["result_digest"] = json!("c".repeat(64));
        assert!(apply(&workspace, &[measured.clone(), repeated.clone()]).is_err());
        assert!(apply(&result, &[repeated]).is_err());
        assert!(stamp_experiment_receipts(&[measured], "other-task", &[]).is_err());
    }

    #[test]
    fn experiment_replay_mixed_with_a_new_call_cannot_rebind_a_consumed_measurement() {
        use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;
        let (protocol, _, measured) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        let workspace = json!({"protocol":protocol, "hypothesis":"Registered hypothesis"});
        let apply = |workspace: &Value, run: &str, receipts: &[Value]| {
            apply_action_result_core(
                "experiment",
                workspace,
                &json!({"run":{"id":run,"status":"passed"}}),
                receipts,
                "exp-task-1",
                &[],
                10,
                false,
                None,
                None,
                None,
                "run_command",
            )
            .unwrap()
        };
        let mut saved = apply(&workspace, "trial-1", std::slice::from_ref(&measured));
        assert_eq!(saved["runs"][0]["scientific_outcome"], "supported");
        saved["hypothesis"] = json!("Different hypothesis");
        let fresh = json!({
            "tool":"run_command", "call_id":"setup", "artifact_ref":"art-setup",
            "status":"done","result_digest":"c".repeat(64), "result_excerpt":"ready"
        });
        for receipts in [[measured.clone(), fresh.clone()], [fresh, measured]] {
            let reapplied = apply(&saved, "trial-2", &receipts);
            let trial = &reapplied["runs"][1];
            assert_eq!(trial["scientific_outcome"], "inconclusive");
            assert_eq!(trial["artifact_refs"], json!(["art-setup"]));
            assert_eq!(trial["tool_receipts"].as_array().unwrap().len(), 1);
            assert_eq!(reapplied["decision"]["status"], "inconclusive");
        }
    }

    #[test]
    fn experiment_persists_only_recomputed_scientific_outcomes() {
        use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;
        let (protocol, obs, receipt) =
            sample_protocol_and_observation(&[0.7, 0.71, 0.69], &[0.85, 0.86, 0.84], "art-1");
        let workspace = json!({"protocol":protocol,"hypothesis":"Our approach improves accuracy."});
        let persist = |receipt: Value| {
            apply_action_result_core(
                "experiment",
                &workspace,
                &json!({"run":{"status":"passed","id":"run-1","label":"paired"}}),
                &[receipt],
                "exp-task-1",
                &[],
                10,
                false,
                None,
                None,
                None,
                "run_command",
            )
            .unwrap()
        };
        let negative = persist(receipt.clone());
        assert_eq!(
            negative["runs"][0]["scientific_outcome"], "refuted",
            "{negative}"
        );
        let mut forged = receipt;
        let mut swapped = obs;
        swapped["scientific_outcome"] = json!("supported");
        forged["result_excerpt"] = json!(swapped.to_string());
        let disputed = persist(forged);
        assert_eq!(disputed["runs"][0]["execution_status"], "completed");
        assert_eq!(disputed["runs"][0]["scientific_outcome"], "inconclusive");
    }

    #[test]
    fn direction_hash_is_deterministic_casefolded_and_collision_resistant() {
        let h1 = research_direction_hash(&json!("  KV   Cache   Compression "));
        let h2 = research_direction_hash(&json!("kv cache compression"));
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 32);
        assert!(h1.bytes().all(|b| b.is_ascii_hexdigit()));

        // German sharp-s casefolding matches "ss"
        assert_eq!(
            research_direction_hash(&json!("Straße")),
            research_direction_hash(&json!("STRASSE"))
        );

        // Distinct topics produce distinct hashes
        let h_other = research_direction_hash(&json!("kv cache quantization"));
        assert_ne!(h1, h_other);

        // Empty / non-string yields empty string
        assert_eq!(research_direction_hash(&json!("   ")), "");
        assert_eq!(research_direction_hash(&json!(null)), "");

        // Percent-encoded direction yields both raw and decoded lookup candidates
        let cands = direction_read_candidates("KV%20Cache");
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].1, "KV%20Cache");
        assert_eq!(cands[1].1, "KV Cache");
        assert_ne!(cands[0].0, cands[1].0);
        assert!(direction_read_candidates("   ").is_empty());
    }

    #[test]
    fn fold_research_artifacts_and_ideate_digest_project_stages_and_usage() {
        let empty = fold_research_artifacts("Topic A", "en", &[]);
        assert_eq!(empty["found"], false);
        assert_eq!(empty["survey_md"], "");
        assert_eq!(empty["accepted"], json!([]));

        let rows = vec![
            json!({
                "report": "# Survey Report\nKey gaps",
                "meta": {
                    "kind": "survey",
                    "open_gaps": {"gaps": [{"id": "g1", "statement": "Latency bound"}]},
                    "usage": {"total_tokens": 120, "calls": 2},
                    "harvest_usage": {"total_tokens": 80, "calls": 1}
                }
            }),
            json!({
                "meta": {
                    "kind": "ideate",
                    "accepted": [{"id": "i1", "title": "Spectral Routing", "core_mechanism": "MP threshold", "overall": 8.6}],
                    "rejected": [{"id": "i2", "title": "Naive Prune"}],
                    "threshold": 7.5,
                    "gate_reached": "novelty",
                    "degraded": 1,
                    "degraded_reason": "rate_limit",
                    "usage": {"total_tokens": 200, "calls": 3},
                    "evaluation": {"score": 0.9, "usage": {"total_tokens": 50, "calls": 1}}
                }
            }),
        ];
        let folded = fold_research_artifacts("Topic A", "en", &rows);
        assert_eq!(folded["found"], true);
        assert_eq!(folded["survey_md"], "# Survey Report\nKey gaps");
        assert_eq!(folded["accepted"].as_array().unwrap().len(), 1);
        assert_eq!(folded["rejected"].as_array().unwrap().len(), 1);
        assert_eq!(folded["threshold"], 7.5);
        assert_eq!(folded["gate_reached"], "novelty");
        assert_eq!(folded["degraded"], true);
        assert_eq!(folded["degraded_reason"], "rate_limit");
        assert_eq!(folded["evaluation"]["score"], 0.9);
        assert!(folded["usage"].as_object().is_some_and(|u| !u.is_empty()));

        let digest = ideate_digest(&folded);
        assert!(digest.contains("# Auto-research ideas (1 accepted / 1 rejected)"));
        assert!(digest.contains("## Spectral Routing"));
        assert!(digest.contains("**Mechanism:** MP threshold"));
        assert!(digest.contains("**Score:** 8.6"));

        let empty_digest = ideate_digest(&json!({"accepted": [], "rejected": [{"id": "r1"}]}));
        assert!(empty_digest.contains("_No idea cleared the gate._"));
    }

    #[test]
    fn paper_projection_merge_and_literature_projection_preserve_status_and_filter_edges() {
        let p = paper_projection(&json!({
            "arxiv_id": "2501.00001",
            "doi": "10.1000/abc",
            "citation_count": 42,
            "year": 2025,
            "metadata_source": "openalex"
        }));
        assert_eq!(p["arxivId"], "2501.00001");
        assert_eq!(p["paperId"], "doi:10.1000/abc");
        assert_eq!(p["citationCount"], 42);
        assert_eq!(p["year"], 2025);
        assert_eq!(p["metadataSource"], "openalex");

        let bad_year = paper_projection(&json!({"arxivId": "2501.00002", "year": 12000}));
        assert_eq!(bad_year["year"], Value::Null);

        let mut papers = Vec::new();
        merge_paper(
            &mut papers,
            &json!({"paperId": "doi:10.1/a", "arxivId": "2501.00001", "status": "parsed", "title": "Orig"}),
        )
        .unwrap();
        let merged = merge_paper(
            &mut papers,
            &json!({"arxivId": "2501.00001", "status": "discovered", "venue": "ICML"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(papers.len(), 1);
        assert_eq!(merged["paperId"], "doi:10.1/a");
        assert_eq!(merged["status"], "parsed");
        assert_eq!(merged["venue"], "ICML");

        assert_eq!(
            merge_paper(&mut papers, &json!({"title": "No ID"})).unwrap(),
            None
        );

        let mut full: Vec<Value> = (0..MAX_PAPERS)
            .map(|i| json!({"paperId": format!("arxiv:2501.{i:05}"), "arxivId": format!("2501.{i:05}")}))
            .collect();
        let ceil_err = merge_paper(&mut full, &json!({"arxivId": "2599.99999"})).unwrap_err();
        assert_eq!(ceil_err.message, "research paper record ceiling exceeded");

        let lit = literature_projection(&json!({
            "papers": [
                {"arxivId": "2501.00001", "title": "P1"},
                {"doi": "10.1/p2", "title": "P2"}
            ],
            "citation_edges": [
                {"from": "arxiv:2501.00001", "to": "doi:10.1/p2", "relation": "cites"},
                {"from": "arxiv:2501.00001", "to": "doi:10.1/p2", "relation": "cites"},
                {"from": "arxiv:2501.00001", "to": "arxiv:2501.00001", "relation": "cites"},
                {"from": "arxiv:2501.00001", "to": "missing", "relation": "cites"},
                {"from": "arxiv:2501.00001", "to": "doi:10.1/p2", "relation": "mentions"}
            ],
            "source_statuses": [{"source": "arxiv", "status": "ok", "retrieved": -5}]
        }))
        .unwrap();
        assert_eq!(lit["papers"][0]["status"], "discovered");
        assert_eq!(lit["papers"][1]["status"], "metadata_only");
        assert_eq!(lit["citation_edges"].as_array().unwrap().len(), 1);
        assert_eq!(lit["source_statuses"][0]["retrieved"], 0);
    }

    #[test]
    fn survey_failure_projection_error_text_and_recover_evidence_restore_state() {
        let projected = survey_failure_projection(&json!([
            {"batch": -1, "paper_ids": ["p1"], "error": "neg"},
            {"batch": 200, "paper_ids": ["p1"], "error": "oob"},
            {"batch": 3, "paper_ids": ["p1", 42, "p2"], "error": "timeout"},
            {"batch": 4, "error": "missing ids"}
        ]));
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0]["batch"], 3);
        assert_eq!(projected[0]["paper_ids"], json!(["p1", "p2"]));
        assert_eq!(projected[0]["error"], "timeout");

        assert_eq!(
            error_text(&json!({"message": "rate limited", "detail": "retry later"})),
            "rate limited: retry later"
        );
        assert_eq!(
            error_text(&json!({"message": "same", "detail": "same"})),
            "same"
        );
        assert_eq!(
            error_text(&json!({"kind": "network_error"})),
            "network_error"
        );
        assert_eq!(error_text(&json!(false)), "");

        let mut rec = json!({
            "status": "error",
            "papers": [{"arxivId": "2501.00001", "status": "parsed"}],
            "research_progress": {"activity": "stage_failed", "stage": "survey"},
            "checkpoint": {
                "stages": {
                    "harvest": {
                        "artifact": {
                            "discovery": {
                                "papers": [
                                    {"arxivId": "2501.00001", "title": "Paper One"},
                                    {"arxivId": "2501.00002", "title": "Paper Two"}
                                ],
                                "citation_edges": [
                                    {"from": "arxiv:2501.00001", "to": "arxiv:2501.00002", "relation": "cites"}
                                ]
                            }
                        }
                    },
                    "survey": {
                        "error": "upstream 503"
                    }
                }
            }
        });
        recover_evidence(&mut rec).unwrap();
        assert_eq!(rec["papers"].as_array().unwrap().len(), 2);
        assert_eq!(rec["papers"][0]["status"], "parsed");
        assert_eq!(rec["citation_edges"].as_array().unwrap().len(), 1);
        assert_eq!(rec["failed_stage"], "survey");
        assert_eq!(rec["error"], "upstream 503");
    }

    #[test]
    fn sanitize_claims_visuals_merge_and_retain_completed_run_protect_provenance() {
        let receipts = vec![json!({
            "status": "done",
            "artifact_ref": "art-from-receipt",
            "execution_observation": {"state": "completed", "job_id": "job-77"},
            "result_excerpt": "{\"nested\":[\"embedded-ref\"]}"
        })];
        let allowed: HashSet<String> = ["art-allowed".to_string()].into_iter().collect();

        let claims = sanitize_claims(
            &json!([
                {"id": "c1", "status": "supported", "evidence_refs": ["art-from-receipt", "forged-ref", "job-77", "embedded-ref"]},
                {"id": "c2", "status": "supported", "evidence_refs": ["forged-only"]}
            ]),
            &receipts,
            &allowed,
        );
        assert_eq!(claims[0]["status"], "supported");
        assert_eq!(
            claims[0]["evidence_refs"],
            json!(["art-from-receipt", "job-77", "embedded-ref"])
        );
        assert_eq!(claims[1]["status"], "draft");
        assert_eq!(claims[1]["evidence_refs"], json!([]));

        let visuals = sanitize_visuals(
            &json!([
                {"id": "v1", "status": "verified", "data_ref": "art-allowed", "script_ref": "forged", "output_ref": "art-from-receipt"},
                {"id": "v2", "status": "generated", "output_ref": "forged"}
            ]),
            &receipts,
            &allowed,
        );
        assert_eq!(visuals[0]["status"], "generated");
        assert_eq!(visuals[0]["script_ref"], "");
        assert_eq!(visuals[1]["status"], "planned");

        let run1 = json!({
            "id": "run-1",
            "execution_status": "completed",
            "scientific_outcome": "supported",
            "tool_receipts": [{"status": "done", "result_digest": "a".repeat(64)}]
        });
        let run2_same_id_diff_result = json!({
            "id": "run-1",
            "execution_status": "completed",
            "scientific_outcome": "refuted",
            "tool_receipts": [{"status": "done", "result_digest": "b".repeat(64)}]
        });
        let ws = json!({"runs": [run1.clone()]});
        let retained_same = retain_completed_run(&ws, &run1).unwrap();
        assert_eq!(retained_same["id"], "run-1");
        let retained_forked = retain_completed_run(&ws, &run2_same_id_diff_result).unwrap();
        let forked_id = retained_forked["id"].as_str().unwrap();
        assert!(forked_id.starts_with("run-"));
        assert_ne!(forked_id, "run-1");

        let merged = merge_by_id(
            &json!([{"id": "c1", "text": "old"}]),
            &json!([{"id": "c1", "text": "new"}, {"text": "unnamed"}]),
            "claim",
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["text"], "new");
        assert_eq!(merged[1]["id"], "claim-3");

        let bound_args = merge_bound_arguments(
            "run_exp",
            "run_exp",
            &json!({"epochs": 5}),
            &[json!({"tool": "run_exp", "argument_defaults": {"epochs": 1, "seed": 42}})],
        );
        assert_eq!(bound_args, json!({"epochs": 5, "seed": 42}));
    }
}
