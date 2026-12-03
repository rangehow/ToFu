//! JSONL RPC state and operation dispatcher for `tofu-research`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::error::{ResearchError, ResearchResult};
use crate::longform::{
    appendix, conformance, existing_draft, experiments, latex_scan, pipeline_recipe,
    pipeline_stages, provenance, review_render, types_rules, venue,
};
use crate::research::{
    contracts, decisions, discovery_lit, execution_observation, observation_audit, program,
    quality_eval, records_action, science_reduction, survey,
};

#[derive(Default)]
pub struct RpcState {
    next_handle: u64,
    execution_reducers: HashMap<u64, execution_observation::ExecutionStateReducer>,
    science_reducers: HashMap<u64, science_reduction::ScientificReceiptReducer>,
    discovery_states: HashMap<u64, discovery_lit::DiscoveryCorpusState>,
    source_pools: HashMap<u64, provenance::SourcePool>,
}

impl RpcState {
    pub fn new() -> Self {
        Self {
            next_handle: 1,
            execution_reducers: HashMap::new(),
            science_reducers: HashMap::new(),
            discovery_states: HashMap::new(),
            source_pools: HashMap::new(),
        }
    }

    pub fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.saturating_add(1);
        h
    }
}

fn val<'a>(p: &'a Value, key: &str) -> &'a Value {
    p.get(key).unwrap_or(&Value::Null)
}

fn opt_val<'a>(p: &'a Value, key: &str) -> Option<&'a Value> {
    p.get(key).filter(|v| !v.is_null())
}

fn str_or<'a>(p: &'a Value, key: &str, default: &'a str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn opt_str<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p.get(key).and_then(Value::as_str)
}

fn i64_or(p: &Value, key: &str, default: i64) -> i64 {
    p.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_i64(p: &Value, key: &str) -> Option<i64> {
    p.get(key).and_then(Value::as_i64)
}

fn opt_f64(p: &Value, key: &str) -> Option<f64> {
    p.get(key).and_then(Value::as_f64)
}

fn bool_or(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_usize(p: &Value, key: &str) -> Option<usize> {
    p.get(key)
        .and_then(Value::as_u64)
        .and_then(|u| usize::try_from(u).ok())
}

fn vec_val(p: &Value, key: &str) -> Vec<Value> {
    p.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn opt_vec_val(p: &Value, key: &str) -> Option<Vec<Value>> {
    p.get(key).and_then(Value::as_array).cloned()
}

fn vec_str(p: &Value, key: &str) -> Vec<String> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn set_str(p: &Value, key: &str) -> HashSet<String> {
    vec_str(p, key).into_iter().collect()
}

fn opt_set_str(p: &Value, key: &str) -> Option<HashSet<String>> {
    p.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    })
}

fn map_val(p: &Value, key: &str) -> Map<String, Value> {
    p.get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn req_handle(p: &Value, key: &str) -> ResearchResult<u64> {
    p.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| ResearchError::value_error(format!("missing or invalid handle '{key}'")))
}

fn req_b64_bytes(p: &Value, key: &str) -> ResearchResult<Vec<u8>> {
    let raw = str_or(p, key, "");
    base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|e| ResearchError::value_error(format!("invalid base64 for '{key}': {e}")))
}

fn vec_f64(p: &Value, key: &str) -> ResearchResult<Vec<f64>> {
    let arr = p
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| ResearchError::value_error(format!("expected list for '{key}'")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let f = item
            .as_f64()
            .ok_or_else(|| ResearchError::value_error(format!("non-numeric entry in '{key}'")))?;
        out.push(f);
    }
    Ok(out)
}

fn parse_receipt_state_pairs(p: &Value, key: &str) -> ResearchResult<Vec<(Value, String)>> {
    let arr = vec_val(p, key);
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let pair = item
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| ResearchError::value_error("expected [receipt, state] pair"))?;
        let state = pair[1]
            .as_str()
            .ok_or_else(|| ResearchError::value_error("state must be a string"))?
            .to_owned();
        out.push((pair[0].clone(), state));
    }
    Ok(out)
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> ResearchResult<Value> {
    match op {
        "version" | "ping" => Ok(json!({
            "crate": "tofu-research",
            "version": crate::VERSION,
            "protocol": 1,
        })),
        "ops" => Ok(json!(all_op_names())),
        _ if op.starts_with("research_") => dispatch_research_op(state, op, payload),
        _ if op.starts_with("longform_") => dispatch_longform_op(state, op, payload),
        _ => Err(ResearchError::value_error(format!("unknown rpc op: {op}"))),
    }
}

fn dispatch_research_op(state: &mut RpcState, op: &str, p: &Value) -> ResearchResult<Value> {
    match op {
        // ── contracts ──
        "research_extract_arxiv_id" => Ok(json!(contracts::extract_arxiv_id(str_or(
            p,
            "url_or_id",
            ""
        )))),
        "research_normalize_arxiv_id" => Ok(json!(contracts::normalize_arxiv_id(val(p, "value")))),
        "research_bounded_integer" => Ok(json!(contracts::bounded_integer(
            val(p, "value"),
            i64_or(p, "default", 0),
            i64_or(p, "minimum", 0),
            i64_or(p, "maximum", 0),
            str_or(p, "label", "value"),
        )?)),
        "research_normalize_idea_count" => Ok(json!(contracts::normalize_research_idea_count(
            val(p, "value")
        )?)),
        "research_normalize_harvest_count" => Ok(json!(
            contracts::normalize_research_harvest_count(val(p, "value"))?
        )),
        "research_normalize_seed_arxiv_ids" => Ok(json!(
            contracts::normalize_research_seed_arxiv_ids(val(p, "value"))?
        )),
        "research_normalize_discovered_arxiv_ids" => Ok(json!(
            contracts::normalize_discovered_arxiv_ids(val(p, "value"))
        )),
        "research_normalize_request" => contracts::normalize_research_request(
            val(p, "direction"),
            val(p, "lang"),
            val(p, "n_ideas"),
            val(p, "seed_arxiv_ids"),
            val(p, "model"),
        ),

        // ── observation_audit & measurements ──
        "research_normalize_observation_format" => Ok(json!(
            observation_audit::normalize_observation_format(val(p, "value"))?
        )),
        "research_normalize_decision_rule" => {
            observation_audit::normalize_decision_rule(val(p, "rule"))
        }
        "research_normalize_measurement_scope" => {
            observation_audit::normalize_measurement_scope(val(p, "scope"))
        }
        "research_measured_outcome" => {
            let Some(mean) = opt_f64(p, "mean") else {
                return Ok(json!("inconclusive"));
            };
            let Some(se) = opt_f64(p, "standard_error") else {
                return Ok(json!("inconclusive"));
            };
            Ok(json!(observation_audit::measured_outcome(
                mean,
                se,
                val(p, "rule")
            )))
        }
        "research_partition_digest" => Ok(json!(observation_audit::partition_digest(val(
            p,
            "partitions"
        )))),
        "research_partition_valid" => Ok(json!(observation_audit::partition_valid(val(
            p,
            "partitions"
        )))),
        "research_fsum" => {
            let vals = vec_f64(p, "values")?;
            Ok(json!(observation_audit::fsum(&vals)))
        }
        "research_hypot_slice" => {
            let vals = vec_f64(p, "values")?;
            Ok(json!(observation_audit::hypot_slice(&vals)))
        }
        "research_paired_statistics" => {
            let m = vec_val(p, "method_values");
            let b = vec_val(p, "baseline_values");
            let (mean, se) = observation_audit::paired_statistics(&m, &b)?;
            Ok(json!([mean, se]))
        }
        "research_verify_observations" => Ok(Value::Object(
            observation_audit::verify_observations(val(p, "payload"), val(p, "protocol")),
        )),
        "research_decode_observation_json" => {
            observation_audit::decode_observation_json(str_or(p, "text", ""))
        }
        "research_observation_contract" => {
            observation_audit::observation_contract(val(p, "base_schema"), opt_val(p, "protocol"))
        }
        "research_build_paired_observation" => observation_audit::build_paired_observation(
            val(p, "protocol"),
            val(p, "comparison"),
            val(p, "partitions"),
            val(p, "method_samples"),
            val(p, "baseline_samples"),
        ),

        // ── execution_observation ──
        "research_map_raw_state" => Ok(json!(execution_observation::map_raw_state(str_or(
            p, "raw", ""
        )))),
        "research_is_canonical_state" => Ok(json!(execution_observation::is_canonical_state(
            str_or(p, "state", "")
        ))),
        "research_normalize_execution_observation" => {
            execution_observation::normalize_execution_observation(val(p, "value"))
        }
        "research_extract_execution_observation" => Ok(json!(
            execution_observation::extract_execution_observation(val(p, "payload"))
        )),
        "research_provider_scope_for_tool" => {
            let bindings = vec_val(p, "bindings");
            Ok(json!(execution_observation::provider_scope_for_tool(
                str_or(p, "tool", ""),
                &bindings
            )))
        }
        "research_execution_reducer_create" => {
            let h = state.alloc_handle();
            state
                .execution_reducers
                .insert(h, execution_observation::ExecutionStateReducer::new());
            Ok(json!(h))
        }
        "research_execution_reducer_observe" => {
            let h = req_handle(p, "handle")?;
            let reducer = state
                .execution_reducers
                .get_mut(&h)
                .ok_or_else(|| ResearchError::key_error(format!("unknown reducer handle: {h}")))?;
            reducer.observe(val(p, "receipt"), str_or(p, "state", ""))?;
            Ok(json!({
                "status": reducer.status(),
                "retained_jobs": reducer.retained_jobs(),
            }))
        }
        "research_execution_reducer_status" => {
            let h = req_handle(p, "handle")?;
            let reducer = state
                .execution_reducers
                .get(&h)
                .ok_or_else(|| ResearchError::key_error(format!("unknown reducer handle: {h}")))?;
            Ok(json!({
                "status": reducer.status(),
                "retained_jobs": reducer.retained_jobs(),
            }))
        }
        "research_execution_reducer_drop" => {
            let h = req_handle(p, "handle")?;
            Ok(json!(state.execution_reducers.remove(&h).is_some()))
        }
        "research_reduce_execution_state" => {
            let pairs = parse_receipt_state_pairs(p, "receipt_states")?;
            Ok(json!(execution_observation::reduce_execution_state(
                &pairs
            )?))
        }
        "research_receipt_execution_status" => {
            Ok(json!(execution_observation::receipt_execution_status(
                val(p, "receipt"),
                bool_or(p, "remote", false)
            )?))
        }
        "research_parse_execution_state" => {
            let bindings = vec_val(p, "bindings");
            let parser = execution_observation::ExecutionStateParser::new(
                &bindings,
                str_or(p, "run_command_effective_name", "run_command"),
            );
            Ok(json!(parser.parse(val(p, "receipt"))?))
        }
        "research_iter_execution_states" => {
            let receipts = vec_val(p, "receipts");
            let bindings = vec_val(p, "bindings");
            let pairs = execution_observation::iter_execution_states(
                &receipts,
                &bindings,
                str_or(p, "run_command_effective_name", "run_command"),
            )?;
            Ok(execution_observation::execution_states_to_json(&pairs))
        }

        // ── science_reduction ──
        "research_science_reducer_create" => {
            let h = state.alloc_handle();
            let reducer = science_reduction::ScientificReceiptReducer::new(
                val(p, "protocol").clone(),
                vec_str(p, "evidence_refs"),
                bool_or(p, "receipt_refs", false),
            );
            state.science_reducers.insert(h, reducer);
            Ok(json!(h))
        }
        "research_science_reducer_observe" => {
            let h = req_handle(p, "handle")?;
            let reducer = state
                .science_reducers
                .get_mut(&h)
                .ok_or_else(|| ResearchError::key_error(format!("unknown science handle: {h}")))?;
            reducer.observe(val(p, "receipt"), opt_val(p, "loaded_original"));
            Ok(reducer.state_snapshot())
        }
        "research_science_reducer_state" => {
            let h = req_handle(p, "handle")?;
            let reducer = state
                .science_reducers
                .get(&h)
                .ok_or_else(|| ResearchError::key_error(format!("unknown science handle: {h}")))?;
            Ok(reducer.state_snapshot())
        }
        "research_science_reducer_consistent_with" => {
            let h = req_handle(p, "handle")?;
            let reducer = state
                .science_reducers
                .get(&h)
                .ok_or_else(|| ResearchError::key_error(format!("unknown science handle: {h}")))?;
            Ok(json!(reducer.consistent_with(str_or(p, "expected", ""))))
        }
        "research_science_reducer_summary" => {
            let h = req_handle(p, "handle")?;
            let reducer = state
                .science_reducers
                .get(&h)
                .ok_or_else(|| ResearchError::key_error(format!("unknown science handle: {h}")))?;
            Ok(reducer.summary(str_or(p, "expected", "")))
        }
        "research_science_reducer_drop" => {
            let h = req_handle(p, "handle")?;
            Ok(json!(state.science_reducers.remove(&h).is_some()))
        }
        "research_reduce_scientific_receipts" => {
            let receipts = vec_val(p, "receipts");
            let loaded = opt_vec_val(p, "loaded_originals");
            Ok(science_reduction::reduce_scientific_receipts(
                &receipts,
                str_or(p, "expected_outcome", ""),
                val(p, "protocol").clone(),
                vec_str(p, "evidence_refs"),
                loaded.as_deref(),
            ))
        }
        "research_normalize_receipt_evidence" => {
            science_reduction::normalize_receipt_evidence(val(p, "value"))
        }
        "research_receipt_evidence_digest" => Ok(json!(
            science_reduction::receipt_evidence_digest(val(p, "run"))?
        )),
        "research_bound_receipt_evidence" => Ok(json!(science_reduction::bound_receipt_evidence(
            val(p, "run"),
            opt_val(p, "protocol")
        ))),

        // ── decisions ──
        "research_normalize_portfolio" => Ok(Value::Object(decisions::normalize_portfolio(val(
            p, "value",
        )))),
        "research_authoritative" => Ok(json!(decisions::authoritative(val(p, "run")))),
        "research_receipt_outcome_consistent" => Ok(json!(decisions::receipt_outcome_consistent(
            val(p, "run"),
            opt_val(p, "protocol")
        ))),
        "research_effective_outcome" => Ok(json!(decisions::effective_outcome(
            val(p, "run"),
            opt_val(p, "protocol")
        ))),
        "research_has_conflicting_evidence" => {
            let runs = vec_val(p, "runs");
            Ok(json!(decisions::has_conflicting_evidence(
                &runs,
                opt_val(p, "history"),
                opt_val(p, "protocol")
            )))
        }
        "research_has_unresolved_evidence" => {
            let runs = vec_val(p, "runs");
            Ok(json!(decisions::has_unresolved_evidence(
                &runs,
                opt_val(p, "history"),
                opt_val(p, "protocol")
            )))
        }
        "research_decision" => {
            let runs = vec_val(p, "runs");
            Ok(decisions::research_decision(
                val(p, "protocol"),
                &runs,
                opt_val(p, "history"),
            ))
        }
        "research_manuscript_audit" => {
            let runs = vec_val(p, "runs");
            let claims = vec_val(p, "claims");
            Ok(decisions::manuscript_audit(
                &runs,
                &claims,
                opt_val(p, "history"),
                opt_val(p, "protocol"),
            ))
        }

        // ── program, history, source_index, receipt_pages ──
        "research_normalize_source_path" => {
            Ok(json!(program::normalize_source_path(val(p, "value"))))
        }
        "research_source_tree_digest" => {
            Ok(json!(program::source_tree_digest(val(p, "source_files"))))
        }
        "research_empty_source_index_reference" => Ok(program::empty_source_index_reference(
            i64_or(p, "version", 0),
        )),
        "research_normalize_source_index_reference" => {
            program::normalize_source_index_reference(val(p, "value"))
        }
        "research_receipt_source_key" => Ok(json!(program::receipt_source_key(val(p, "row")))),
        "research_receipt_source_digest" => {
            Ok(json!(program::receipt_source_digest(val(p, "row"))?))
        }
        "research_empty_receipt_page_reference" => Ok(program::empty_receipt_page_reference()),
        "research_normalize_receipt_page_reference" => {
            program::normalize_receipt_page_reference(val(p, "value"))
        }
        "research_normalize_protocol" => program::normalize_protocol(val(p, "value")),
        "research_normalize_bindings" => Ok(json!(program::normalize_bindings(val(p, "value")))),
        "research_normalize_tool_receipts" => {
            Ok(json!(program::normalize_tool_receipts(val(p, "value"))?))
        }
        "research_normalize_run_evidence" => {
            Ok(json!(program::normalize_run_evidence(val(p, "value"))?))
        }
        "research_run_result_identity" => Ok(json!(program::run_result_identity(val(p, "run"))?)),
        "research_normalize_claims" => Ok(json!(program::normalize_claims(val(p, "value")))),
        "research_normalize_manuscript" => Ok(program::normalize_manuscript(val(p, "value"))),
        "research_normalize_source_files" => {
            Ok(json!(program::normalize_source_files(val(p, "value"))))
        }
        "research_normalize_visuals" => Ok(json!(program::normalize_visuals(val(p, "value")))),
        "research_default_program_fields" => Ok(program::default_program_fields()),
        "research_hypothesis_identity_payload" => {
            Ok(program::hypothesis_identity_payload(val(p, "program")))
        }
        "research_dependency_digests" => {
            let d = program::dependency_digests(val(p, "program"))?;
            Ok(json!({
                "protocol_digest": d.protocol_digest,
                "hypothesis_digest": d.hypothesis_digest,
            }))
        }
        "research_claim_evidence_digest" => {
            let runs = vec_val(p, "runs");
            Ok(json!(program::claim_evidence_digest(
                val(p, "claim"),
                &runs
            )))
        }
        "research_scope_digest" => Ok(json!(program::scope_digest(val(p, "program"))?)),
        "research_empty_history" => program::empty_history(val(p, "program")),
        "research_normalize_history" => program::normalize_history(val(p, "value")),
        "research_summary_for_program" => program::summary_for_program(val(p, "program")),
        "research_observation_commitment_hex" => {
            Ok(json!(program::observation_commitment_hex(val(p, "run"))?))
        }
        "research_aggregate_observation" => {
            let mut history = val(p, "history").clone();
            program::aggregate_observation(&mut history, val(p, "run"), val(p, "program"))?;
            Ok(history)
        }
        "research_validated_evidence" => {
            let (valid, dropped) = program::validated_evidence(val(p, "raw"))?;
            Ok(json!([valid, dropped]))
        }
        "research_scientific_dependency_digest" => Ok(json!(
            program::scientific_dependency_digest(val(p, "program"))?
        )),
        "research_normalized_compiled_build" => {
            Ok(program::normalized_compiled_build(val(p, "value")))
        }
        "research_compilation_current" => Ok(json!(program::compilation_current(
            val(p, "compilation"),
            str_or(p, "source_digest", "")
        ))),
        "research_normalize_program_fields" => {
            if bool_or(p, "trace_verify_calls", false) {
                let (res, calls) = observation_audit::with_verify_call_trace(|| {
                    program::normalize_program_fields(val(p, "raw"))
                });
                let normalized = res?;
                let traced: Vec<Value> = calls
                    .into_iter()
                    .map(|(payload, protocol)| json!([payload, protocol]))
                    .collect();
                Ok(json!({
                    "result": normalized,
                    "verify_calls": traced,
                }))
            } else {
                program::normalize_program_fields(val(p, "raw"))
            }
        }
        "research_readiness" => program::readiness(val(p, "program")),
        "research_encoded_program_size" => {
            Ok(json!(program::encoded_program_size(val(p, "program"))))
        }
        "research_compact_observations" => {
            let (runs, archived) = program::compact_observations(val(p, "program"))?;
            Ok(json!([runs, archived]))
        }

        // ── discovery_lit, capabilities, manuscript ──
        "research_normalize_doi" => Ok(json!(discovery_lit::normalize_doi(val(p, "value")))),
        "research_nonnegative_integer" => {
            Ok(json!(discovery_lit::nonnegative_integer(val(p, "value"))))
        }
        "research_bibliometrics" => Ok(discovery_lit::bibliometrics(val(p, "item"))),
        "research_semantic_record" => Ok(discovery_lit::semantic_record(val(p, "item"))),
        "research_crossref_record" => Ok(discovery_lit::crossref_record(val(p, "item"))),
        "research_query_families" => Ok(json!(discovery_lit::query_families(str_or(
            p,
            "direction",
            ""
        )))),
        "research_max_citation_calls" => Ok(json!(discovery_lit::max_citation_calls(i64_or(
            p, "target", 0
        )))),
        "research_discovery_create" => {
            let h = state.alloc_handle();
            state.discovery_states.insert(
                h,
                discovery_lit::DiscoveryCorpusState::new(
                    str_or(p, "query", ""),
                    i64_or(p, "target", 0),
                ),
            );
            Ok(json!(h))
        }
        "research_discovery_count" => {
            let h = req_handle(p, "handle")?;
            let ds = state.discovery_states.get(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown discovery handle: {h}"))
            })?;
            Ok(json!(ds.count()))
        }
        "research_discovery_accept" => {
            let h = req_handle(p, "handle")?;
            let ds = state.discovery_states.get_mut(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown discovery handle: {h}"))
            })?;
            let (key, accepted) = ds.accept(val(p, "hit"), val(p, "provenance"));
            Ok(json!([key, accepted]))
        }
        "research_discovery_add_citation_edge" => {
            let h = req_handle(p, "handle")?;
            let ds = state.discovery_states.get_mut(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown discovery handle: {h}"))
            })?;
            ds.add_citation_edge(
                str_or(p, "parent_raw", ""),
                str_or(p, "key", ""),
                str_or(p, "direction", ""),
            );
            Ok(Value::Null)
        }
        "research_discovery_next_graph_core" => {
            let h = req_handle(p, "handle")?;
            let ds = state.discovery_states.get_mut(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown discovery handle: {h}"))
            })?;
            Ok(json!(ds.next_graph_core()))
        }
        "research_discovery_finalize" => {
            let h = req_handle(p, "handle")?;
            let ds = state.discovery_states.get(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown discovery handle: {h}"))
            })?;
            Ok(ds.finalize(
                vec_val(p, "rounds"),
                vec_val(p, "statuses"),
                i64_or(p, "graph_calls", 0),
                bool_or(p, "graph_enabled", false),
                str_or(p, "stop_reason", ""),
            ))
        }
        "research_discovery_drop" => {
            let h = req_handle(p, "handle")?;
            Ok(json!(state.discovery_states.remove(&h).is_some()))
        }
        // ── hierarchical survey planner (pure; dispatch/cache stay in Python) ──
        "research_survey_plan_batches" => Ok(json!(survey::plan_batches(&vec_val(
            p, "prepared"
        )))),
        "research_survey_map_summary" => {
            survey::map_summary(&vec_val(p, "papers"), val(p, "result"))
        }
        "research_survey_reduce_groups" => {
            Ok(survey::reduce_groups(&vec_val(p, "summaries")))
        }
        "research_survey_reduce_summary" => Ok(survey::reduce_summary(
            &vec_val(p, "group"),
            val(p, "result"),
        )),
        "research_survey_finalize" => {
            let (survey_md, gap_map) = survey::finalize(
                val(p, "final_result"),
                &vec_val(p, "matrix"),
                &vec_val(p, "summaries"),
            );
            Ok(json!([survey_md, gap_map]))
        }
        "research_survey_request" => survey::request(
            val(p, "identity"),
            str_or(p, "phase", ""),
            val(p, "payload"),
            opt_usize(p, "context_chars").unwrap_or(0),
        ),
        "research_survey_restore_usage" => survey::restore_usage(val(p, "saved")),
        "research_survey_ledger_identity_digest" => Ok(json!(
            survey::ledger_identity_digest(val(p, "identity"))
        )),
        "research_suggest_capabilities" => {
            Ok(json!(discovery_lit::suggest_capabilities(val(p, "row"))))
        }
        "research_build_capability_catalog" => {
            let rows = vec_val(p, "rows");
            Ok(discovery_lit::build_capability_catalog_from_rows(&rows))
        }
        "research_validate_bindings" => {
            let bindings = vec_val(p, "bindings");
            Ok(discovery_lit::validate_bindings(
                &bindings,
                val(p, "catalog"),
            ))
        }
        "research_latex_escape" => Ok(json!(discovery_lit::latex_escape(val(p, "value")))),
        "research_scaffold_source_files" => Ok(json!(discovery_lit::scaffold_source_files(
            val(p, "program"),
            i64_or(p, "now_ts", 0)
        )?)),
        "research_export_source_zip_b64" => Ok(json!(discovery_lit::export_source_zip_b64(val(
            p, "program"
        ))?)),

        // ── quality_eval, revision, telemetry, progress, entailment ──
        "research_compare_quality" => quality_eval::compare_quality(val(p, "pairs")),
        "research_eval_clip" => Ok(json!(quality_eval::eval_clip(
            val(p, "text"),
            opt_usize(p, "limit").unwrap_or(500),
        ))),
        "research_eval_idea_view" => Ok(json!(quality_eval::eval_idea_view(val(p, "items")))),
        "research_eval_judge_messages" => Ok(json!(quality_eval::eval_judge_messages(
            str_or(p, "direction", ""),
            val(p, "result")
        ))),
        "research_eval_clean_judgement" => Ok(quality_eval::eval_clean_judgement(
            val(p, "raw"),
            str_or(p, "model", ""),
        )),
        "research_eval_disagreement" => {
            let judges = vec_val(p, "judges");
            Ok(quality_eval::eval_disagreement(&judges))
        }
        "research_eval_aggregate" => {
            let judges = vec_val(p, "judges");
            let errors = vec_val(p, "errors");
            let rev_issues = opt_vec_val(p, "revision_issues");
            Ok(quality_eval::eval_aggregate(
                &judges,
                i64_or(p, "attempted", 0),
                errors,
                val(p, "usage").clone(),
                rev_issues.as_deref(),
            ))
        }
        "research_revision_identify" => Ok(quality_eval::revision_identify(val(p, "artifact"))),
        "research_revision_critique_issues" => Ok(json!(quality_eval::revision_critique_issues(
            val(p, "evaluation")
        )?)),
        "research_revision_actionable" => {
            Ok(json!(quality_eval::revision_actionable(val(p, "issue"))))
        }
        "research_revision_content" => Ok(quality_eval::revision_content(val(p, "artifact"))),
        "research_revision_context" => {
            let issues = vec_val(p, "issues");
            quality_eval::revision_context(val(p, "current"), &issues, i64_or(p, "index", 0))
        }
        "research_revision_retire_closed_gaps" => Ok(quality_eval::revision_retire_closed_gaps(
            val(p, "current"),
            val(p, "survey"),
        )),
        "research_revision_validate_candidate" => quality_eval::revision_validate_candidate(
            val(p, "current"),
            val(p, "candidate"),
            bool_or(p, "upstream", false),
        ),
        "research_revision_merge_review" => {
            let existing = vec_val(p, "existing_issues");
            Ok(json!(quality_eval::revision_merge_review(
                &existing,
                val(p, "result"),
                i64_or(p, "index", 0),
            )?))
        }
        "research_aggregate_usage" => Ok(quality_eval::aggregate_research_usage(
            val(p, "survey_usage"),
            val(p, "ideate_usage"),
            opt_val(p, "evaluate_usage"),
            opt_val(p, "harvest_usage"),
        )),
        "research_project_progress" => Ok(quality_eval::project_progress(
            val(p, "previous"),
            val(p, "event"),
            str_or(p, "run_id", ""),
            i64_or(p, "now_ms", 0),
        )),
        "research_verify_quote" => Ok(json!(quality_eval::verify_quote(
            val(p, "card"),
            val(p, "sources")
        ))),
        "research_entailment_reduce_gap" => {
            let assessments = vec_val(p, "assessments");
            Ok(quality_eval::entailment_reduce_gap(
                val(p, "gap"),
                &assessments,
                i64_or(p, "failed_batches", 0),
                bool_or(p, "dropped_invalid_cards", false),
            ))
        }

        // ── records_action (persistence, records, workspace, context, draft, action_budget, action) ──
        "research_direction_hash" => Ok(json!(records_action::research_direction_hash(val(
            p,
            "direction"
        )))),
        "research_direction_read_candidates" => Ok(json!(
            records_action::direction_read_candidates(str_or(p, "direction", ""))
        )),
        "research_ideate_digest" => Ok(json!(records_action::ideate_digest(val(p, "artifact")))),
        "research_fold_artifacts" => {
            let rows = vec_val(p, "rows");
            Ok(records_action::fold_research_artifacts(
                str_or(p, "direction", ""),
                str_or(p, "lang", "en"),
                &rows,
            ))
        }
        "research_paper_projection" => Ok(records_action::paper_projection(val(p, "raw"))),
        "research_merge_paper" => {
            let mut papers = vec_val(p, "papers");
            let entry = records_action::merge_paper(&mut papers, val(p, "raw"))?;
            Ok(json!({ "papers": papers, "entry": entry }))
        }
        "research_literature_projection" => {
            records_action::literature_projection(val(p, "discovery"))
        }
        "research_survey_failure_projection" => Ok(json!(
            records_action::survey_failure_projection(val(p, "rows"))
        )),
        "research_error_text" => Ok(json!(records_action::error_text(val(p, "error")))),
        "research_recover_evidence" => {
            let mut rec = val(p, "record").clone();
            records_action::recover_evidence(&mut rec)?;
            Ok(rec)
        }
        "research_empty_workspace" => Ok(records_action::empty_workspace(
            str_or(p, "direction", ""),
            str_or(p, "lang", "en"),
        )),
        "research_normalize_workspace" => records_action::normalize_workspace(
            str_or(p, "direction", ""),
            str_or(p, "lang", "en"),
            val(p, "raw"),
            i64_or(p, "revision", 0),
        ),
        "research_validate_workspace_save_runs" => {
            records_action::validate_workspace_save_runs(
                val(p, "candidate_runs"),
                val(p, "prior_runs"),
                opt_str(p, "settled_failure"),
                opt_str(p, "settled_success"),
                bool_or(p, "pre_settlement_only", false),
            )?;
            Ok(json!(true))
        }
        "research_output_budget_for_window" => Ok(json!(records_action::output_budget_for_window(
            i64_or(p, "window", 0)
        ))),
        "research_project_workspace" => Ok(records_action::project_workspace(
            val(p, "workspace"),
            str_or(p, "action", ""),
        )),
        "research_find_idea" => Ok(json!(records_action::find_idea(
            val(p, "accepted"),
            str_or(p, "idea_id", "")
        ))),
        "research_find_gap" => Ok(records_action::find_gap(
            val(p, "open_gaps"),
            str_or(p, "gap_id", ""),
        )),
        "research_idea_packet" => Ok(records_action::idea_packet(val(p, "idea"))),
        "research_draft_messages" => Ok(json!(records_action::draft_messages(
            str_or(p, "direction", ""),
            str_or(p, "lang", "en"),
            val(p, "idea"),
            val(p, "gap"),
            str_or(p, "survey_md", ""),
            val(p, "decision_rule_schema"),
        ))),
        "research_finalize_draft_protocol" => records_action::finalize_draft_protocol(
            val(p, "parsed"),
            val(p, "idea"),
            str_or(p, "clean_idea_id", ""),
            opt_str(p, "source_task_id"),
        ),
        "research_normalize_action_logical_budget" => {
            records_action::normalize_action_logical_budget(opt_val(p, "value"))
        }
        "research_binding_applies" => Ok(json!(records_action::binding_applies(
            str_or(p, "action", ""),
            str_or(p, "capability", "")
        ))),
        "research_action_instructions" => Ok(json!(records_action::action_instructions(str_or(
            p, "action", ""
        ))?)),
        "research_project_research_context" => Ok(records_action::project_research_context(
            val(p, "artifacts"),
            str_or(p, "source_task_id", ""),
            str_or(p, "idea_id", ""),
        )),
        "research_build_action_messages" => {
            let bindings = vec_val(p, "bindings");
            Ok(json!(records_action::build_action_messages(
                str_or(p, "action", ""),
                str_or(p, "direction", ""),
                str_or(p, "lang", "en"),
                val(p, "workspace"),
                val(p, "research_artifacts"),
                &bindings,
                opt_val(p, "observation_base_schema"),
            )?))
        }
        "research_observed_tool_payload" => {
            let (obs, digest) = records_action::observed_tool_payload(
                val(p, "row"),
                str_or(p, "content", ""),
                str_or(p, "effective_run_cmd", "run_command"),
                opt_val(p, "command_outcome"),
                opt_str(p, "display_command"),
            );
            Ok(json!([obs, digest]))
        }
        "research_build_tool_receipts" => {
            let rounds = vec_val(p, "rounds");
            let outcomes = opt_vec_val(p, "command_outcomes");
            let displays = opt_vec_val(p, "display_commands");
            Ok(json!(records_action::build_tool_receipts(
                &rounds,
                i64_or(p, "observed_at", 0),
                str_or(p, "effective_run_cmd", "run_command"),
                outcomes.as_deref(),
                displays.as_deref(),
            )?))
        }
        "research_merge_by_id" => Ok(json!(records_action::merge_by_id(
            val(p, "existing"),
            val(p, "proposed"),
            str_or(p, "prefix", "")
        ))),
        "research_merge_bound_arguments" => {
            let bindings = vec_val(p, "bindings");
            Ok(records_action::merge_bound_arguments(
                str_or(p, "name", ""),
                str_or(p, "effective_name", ""),
                val(p, "arguments"),
                &bindings,
            ))
        }
        "research_observed_reference" => {
            let receipts = vec_val(p, "receipts");
            let allowed = opt_set_str(p, "allowed_refs");
            Ok(json!(records_action::observed_reference(
                val(p, "value"),
                &receipts,
                allowed.as_ref(),
            )))
        }
        "research_sanitize_claims" => {
            let receipts = vec_val(p, "receipts");
            let allowed = set_str(p, "allowed_refs");
            Ok(json!(records_action::sanitize_claims(
                val(p, "proposed"),
                &receipts,
                &allowed
            )))
        }
        "research_sanitize_visuals" => {
            let receipts = vec_val(p, "receipts");
            let allowed = set_str(p, "allowed_refs");
            Ok(json!(records_action::sanitize_visuals(
                val(p, "proposed"),
                &receipts,
                &allowed
            )))
        }
        "research_retain_completed_run" => {
            records_action::retain_completed_run(val(p, "workspace"), val(p, "run"))
        }
        "research_completed_receipt_replay" => {
            let runs = vec_val(p, "runs");
            let receipts = vec_val(p, "receipts");
            Ok(json!(records_action::completed_receipt_replay(
                &runs, &receipts
            )?))
        }
        "research_continue_pending_receipts_inline" => {
            let receipts = vec_val(p, "receipts");
            Ok(json!(records_action::continue_pending_receipts_inline(
                opt_val(p, "prior"),
                &receipts,
                val(p, "workspace"),
            )?))
        }
        "research_merge_pending_receipt_rows" => {
            let receipts = vec_val(p, "receipts");
            Ok(json!(records_action::merge_pending_receipt_rows(
                val(p, "prior"),
                &receipts
            )?))
        }
        "research_frozen_basis_identity" => Ok(json!(records_action::frozen_basis_identity(
            val(p, "value"),
            str_or(p, "kind", "")
        )?)),
        "research_frozen_hypothesis_identity" => Ok(json!(
            records_action::frozen_hypothesis_identity(val(p, "workspace"))?
        )),
        "research_require_experiment_decision_rule" => {
            records_action::require_experiment_decision_rule(val(p, "workspace"))?;
            Ok(json!(true))
        }
        "research_stamp_experiment_receipts" => {
            let receipts = vec_val(p, "receipts");
            let bindings = vec_val(p, "bindings");
            Ok(json!(records_action::stamp_experiment_receipts(
                &receipts,
                str_or(p, "task_id", ""),
                &bindings
            )?))
        }
        "research_apply_action_result_core" => {
            let receipts = vec_val(p, "receipts");
            let bindings = vec_val(p, "bindings");
            let pre_continued = opt_vec_val(p, "pre_continued_receipts");
            records_action::apply_action_result_core(
                str_or(p, "action", ""),
                val(p, "workspace"),
                val(p, "payload"),
                &receipts,
                str_or(p, "task_id", ""),
                &bindings,
                i64_or(p, "now", 0),
                bool_or(p, "consumed_replay", false),
                pre_continued.as_deref(),
                opt_str(p, "pre_execution_status"),
                opt_str(p, "parsed_publish_provider"),
                str_or(p, "effective_run_cmd", "run_command"),
            )
        }
        "research_normalize_and_dedup_pending_receipts" => {
            let mut seen: HashSet<(String, String)> = HashSet::new();
            for item in vec_val(p, "seen_identities") {
                if let Some(arr) = item.as_array() {
                    if arr.len() == 2 {
                        if let (Some(a), Some(b)) = (arr[0].as_str(), arr[1].as_str()) {
                            seen.insert((a.to_owned(), b.to_owned()));
                        }
                    }
                }
            }
            let receipts = vec_val(p, "receipts");
            Ok(json!(records_action::normalize_and_dedup_pending_receipts(
                val(p, "prior"),
                &receipts,
                &seen
            )?))
        }

        _ => Err(ResearchError::value_error(format!(
            "unknown research rpc op: {op}"
        ))),
    }
}

fn dispatch_longform_op(state: &mut RpcState, op: &str, p: &Value) -> ResearchResult<Value> {
    match op {
        // ── latex_scan ──
        "longform_strip_latex_comments" => Ok(json!(latex_scan::strip_latex_comments(str_or(
            p, "text", ""
        )))),
        "longform_blank_latex_comments" => Ok(json!(latex_scan::blank_latex_comments(str_or(
            p, "text", ""
        )))),
        "longform_iter_section_headings" => Ok(json!(latex_scan::iter_section_headings(str_or(
            p, "text", ""
        )))),

        // ── types_rules (types, style_metrics, rules) ──
        "longform_document_types_all" => Ok(types_rules::document_types_all()),
        "longform_get_document_type" => types_rules::get_document_type(str_or(p, "name", "")),
        "longform_sentences" => Ok(json!(types_rules::sentences(str_or(p, "text", "")))),
        "longform_words" => Ok(json!(types_rules::words(str_or(p, "text", "")))),
        "longform_lexical" => Ok(types_rules::lexical_json(str_or(p, "text", ""))),
        "longform_contribution_list" => {
            Ok(json!(types_rules::contribution_list(str_or(p, "text", ""))))
        }
        "longform_finding_verbs_per_k" => Ok(json!(types_rules::finding_verbs_per_k(str_or(
            p, "text", ""
        )))),
        "longform_prose" => Ok(json!(types_rules::prose(str_or(p, "latex", "")))),
        "longform_evaluate_metric" => Ok(json!(types_rules::evaluate_metric(
            str_or(p, "name", ""),
            str_or(p, "text", "")
        ))),
        "longform_check_style_metric" => Ok(json!(types_rules::check_style_metric(
            val(p, "metric"),
            str_or(p, "section_text", ""),
            bool_or(p, "plain", false),
        )?)),
        "longform_builtin_rules" => Ok(json!(types_rules::builtin_rules())),
        "longform_parse_data_rules" => Ok(json!(types_rules::parse_data_rules(val(p, "data"))?)),
        "longform_outline_guidance_from_data" => Ok(json!(
            types_rules::outline_guidance_from_data(str_or(p, "doc_type", ""), opt_val(p, "data"))
        )),
        "longform_rules_for_type" => Ok(json!(types_rules::rules_for_type(
            str_or(p, "doc_type", ""),
            opt_val(p, "data")
        )?)),
        "longform_strip_latex_arguments" => Ok(json!(types_rules::strip_latex_arguments(str_or(
            p, "text", ""
        )))),
        "longform_latex_syntax_errors" => Ok(json!(types_rules::latex_syntax_errors(
            str_or(p, "section_id", ""),
            str_or(p, "text", ""),
            bool_or(p, "check_balance", true),
        ))),
        "longform_lint_text" => {
            let rules = vec_val(p, "rules");
            Ok(json!(types_rules::lint_text(
                &rules,
                str_or(p, "section_id", ""),
                str_or(p, "text", "")
            )?))
        }
        "longform_reported_numbers" => {
            Ok(json!(types_rules::reported_numbers(str_or(p, "text", ""))))
        }
        "longform_stated_numbers" => Ok(json!(types_rules::stated_numbers(str_or(p, "text", "")))),
        "longform_numbers_in" => Ok(json!(types_rules::numbers_in(str_or(p, "text", "")))),

        // ── provenance ──
        "longform_content_view" => Ok(json!(provenance::content_view(
            str_or(p, "text", ""),
            bool_or(p, "comments", true)
        ))),
        "longform_cite_keys" => Ok(json!(provenance::cite_keys(str_or(p, "text", "")))),
        "longform_source_pool_create" => {
            let sources = map_val(p, "sources");
            let bib_keys = vec_str(p, "bib_keys");
            let h = state.alloc_handle();
            state
                .source_pools
                .insert(h, provenance::SourcePool::new(&sources, &bib_keys));
            Ok(json!(h))
        }
        "longform_source_pool_trace" => {
            let h = req_handle(p, "handle")?;
            let pool = state.source_pools.get(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown source_pool handle: {h}"))
            })?;
            Ok(json!(pool.trace(
                str_or(p, "token", ""),
                bool_or(p, "percent", false)
            )))
        }
        "longform_source_pool_check" => {
            let h = req_handle(p, "handle")?;
            let pool = state.source_pools.get(&h).ok_or_else(|| {
                ResearchError::key_error(format!("unknown source_pool handle: {h}"))
            })?;
            let outputs = map_val(p, "outputs");
            Ok(provenance::check_with_pool(
                &outputs,
                pool,
                bool_or(p, "latex", true),
            ))
        }
        "longform_source_pool_drop" => {
            let h = req_handle(p, "handle")?;
            Ok(json!(state.source_pools.remove(&h).is_some()))
        }
        "longform_check_texts" => {
            let outputs = map_val(p, "outputs");
            let sources = map_val(p, "sources");
            let bib_keys = vec_str(p, "bib_keys");
            Ok(provenance::check_texts(
                &outputs,
                &sources,
                &bib_keys,
                bool_or(p, "latex", true),
            ))
        }
        "longform_provenance_describe" => Ok(json!(provenance::describe(val(p, "row")))),

        // ── existing_draft ──
        "longform_expand_tex" => Ok(json!(existing_draft::expand_tex(
            Path::new(str_or(p, "root", "")),
            str_or(p, "main", "main.tex"),
        )?)),
        "longform_reachable_tex" => Ok(json!(existing_draft::reachable_tex(
            Path::new(str_or(p, "root", "")),
            str_or(p, "main", "main.tex"),
        ))),
        "longform_macros" => Ok(existing_draft::macros(str_or(p, "text", ""))),
        "longform_expand_macros" => Ok(json!(existing_draft::expand_macros(
            str_or(p, "text", ""),
            val(p, "defined")
        ))),
        "longform_slug" => Ok(json!(existing_draft::slug(str_or(p, "title", "")))),
        "longform_sections" => Ok(json!(existing_draft::sections(str_or(p, "expanded", "")))),
        "longform_figures" => Ok(json!(existing_draft::figures(str_or(p, "expanded", "")))),
        "longform_apply_edits" => {
            let files = map_val(p, "files");
            let edits = vec_val(p, "edits");
            Ok(existing_draft::apply_edits(&files, &edits))
        }
        "longform_mark_body_end" => {
            let unlimited = vec_str(p, "unlimited_sections");
            Ok(json!(existing_draft::mark_body_end(
                str_or(p, "main_text", ""),
                str_or(p, "label", "tofu:bodyend"),
                &unlimited,
            )))
        }
        "longform_unified_diff_single" => Ok(json!(existing_draft::unified_diff_single(
            str_or(p, "before", ""),
            str_or(p, "after", ""),
            str_or(p, "fromfile", ""),
            str_or(p, "tofile", ""),
        ))),
        "longform_unified_patch" => {
            let orig = map_val(p, "original");
            let rev = map_val(p, "revised");
            Ok(json!(existing_draft::unified_patch(&orig, &rev)))
        }

        // ── venue, content_rules, portfolio_policy, references ──
        "longform_validate_catalogue" => Ok(json!(venue::validate_catalogue(val(p, "catalogue")))),
        "longform_editions" => Ok(json!(venue::editions(
            opt_str(p, "venue"),
            val(p, "catalogue")
        ))),
        "longform_edition" => venue::edition(str_or(p, "edition_id", ""), val(p, "catalogue")),
        "longform_known_style_hashes" => Ok(venue::known_style_hashes(val(p, "catalogue"))),
        "longform_resolve_edition" => venue::resolve_edition(
            str_or(p, "venue", ""),
            opt_val(p, "year"),
            opt_str(p, "track"),
            opt_str(p, "paper_type"),
            str_or(p, "stage", "submission"),
            opt_str(p, "draft_on"),
            val(p, "catalogue"),
        ),
        "longform_strip_root" => {
            let names = vec_str(p, "names");
            Ok(json!(venue::strip_root(&names)))
        }
        "longform_verify_destination" => {
            venue::verify_destination(
                val(p, "ed"),
                str_or(p, "requested", ""),
                str_or(p, "final_url", ""),
            )?;
            Ok(json!(true))
        }
        "longform_verify_pinned_archive" => {
            let data = req_b64_bytes(p, "data_b64")?;
            venue::verify_pinned_archive(val(p, "ed"), &data, str_or(p, "final_url", ""))
        }
        "longform_normalise_text" => Ok(json!(venue::normalise_text(str_or(p, "text", "")))),
        "longform_page_text" => {
            let raw = req_b64_bytes(p, "raw_b64")?;
            Ok(json!(venue::page_text(&raw)))
        }
        "longform_rule_quotes" => Ok(json!(venue::rule_quotes(val(p, "ed")))),
        "longform_venue_terms" => venue::venue_terms(
            str_or(p, "venue_name", ""),
            opt_val(p, "year"),
            opt_str(p, "paper_type"),
            opt_str(p, "track"),
            str_or(p, "stage", "submission"),
            opt_str(p, "draft_on"),
            val(p, "catalogue"),
        ),
        "longform_frame_main_tex" => Ok(json!(venue::frame_main_tex(
            str_or(p, "family", ""),
            val(p, "kit"),
            str_or(p, "title", ""),
            str_or(p, "authors", ""),
            str_or(p, "abstract", ""),
            str_or(p, "body", ""),
            str_or(p, "bibfile", "references"),
        )?)),
        "longform_content_rule_rows" => Ok(json!(venue::content_rule_rows(
            val(p, "ed"),
            str_or(p, "source", ""),
            str_or(p, "stage", "submission"),
            str_or(p, "track", ""),
            opt_i64(p, "pages"),
            opt_i64(p, "page_limit"),
            opt_i64(p, "nonreference_end_page"),
        ))),
        "longform_assess_portfolio" => Ok(venue::assess_portfolio(
            opt_str(p, "policy"),
            str_or(p, "venue", ""),
            opt_str(p, "commitment_venue"),
            opt_str(p, "paper_type"),
            val(p, "evidence"),
        )),
        "longform_reference_metadata" => Ok(venue::reference_metadata(opt_val(p, "entry"))),
        "longform_reference_status" => {
            let (status, detail) = venue::reference_status(val(p, "row"), val(p, "metadata"));
            Ok(json!([status, detail]))
        }
        "longform_reference_mismatch_detail" => {
            Ok(json!(venue::reference_mismatch_detail(val(p, "row"))))
        }
        "longform_reference_describe" => Ok(json!(venue::reference_describe(val(p, "row")))),
        "longform_collect_cited_keys" => {
            let texts = map_val(p, "texts");
            Ok(json!(venue::collect_cited_keys(&texts)))
        }
        "longform_reconcile_references" => {
            let cited = vec_str(p, "cited");
            let entries = map_val(p, "entries_by_key");
            let verified = map_val(p, "verified_by_key");
            Ok(venue::reconcile_references(&cited, &entries, &verified))
        }

        // ── conformance ──
        "longform_probe_pretex" => Ok(json!(conformance::probe_pretex())),
        "longform_mark_body_end_in_tree" => {
            let exempt = vec_str(p, "exempt");
            Ok(json!(conformance::mark_body_end_in_tree(
                Path::new(str_or(p, "root", "")),
                str_or(p, "main", "main.tex"),
                &exempt,
            )?))
        }
        "longform_layout_overrides" => {
            let allowed = vec_str(p, "allowed");
            Ok(json!(conformance::layout_overrides(
                str_or(p, "text", ""),
                &allowed,
                opt_usize(p, "body_end_char"),
            )))
        }
        "longform_headings" => Ok(json!(conformance::headings(str_or(p, "text", "")))),
        "longform_loaded_paths" => {
            let paths: Vec<String> = conformance::loaded_paths(Path::new(str_or(p, "fls", "")))
                .into_iter()
                .map(|pb| pb.to_string_lossy().into_owned())
                .collect();
            Ok(json!(paths))
        }
        "longform_loaded_files" => {
            let map: Map<String, Value> =
                conformance::loaded_files(Path::new(str_or(p, "fls", "")))
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v.to_string_lossy().into_owned())))
                    .collect();
            Ok(Value::Object(map))
        }
        "longform_parse_probe" => Ok(conformance::parse_probe(str_or(p, "text", ""))),
        "longform_anonymity_rows" => {
            let identities = vec_str(p, "identities");
            Ok(json!(conformance::anonymity_rows(
                val(p, "ed"),
                str_or(p, "pdf_text", ""),
                str_or(p, "pdf_author", ""),
                str_or(p, "source", ""),
                &identities,
            )))
        }
        "longform_required_rows" => Ok(json!(conformance::required_rows(
            val(p, "ed"),
            str_or(p, "source", ""),
            str_or(p, "stage", "submission"),
            str_or(p, "track", ""),
        ))),
        "longform_template_rows" => Ok(json!(conformance::template_rows(
            val(p, "ed"),
            Path::new(str_or(p, "fls", "")),
            Path::new(str_or(p, "build", "")),
            val(p, "catalogue"),
        ))),
        "longform_layout_row" => Ok(conformance::layout_row(val(p, "ed"), val(p, "probe"))),
        "longform_style_options" => {
            let opts: Vec<String> =
                conformance::style_options(val(p, "ed"), str_or(p, "source", ""))
                    .into_iter()
                    .collect();
            Ok(json!(opts))
        }
        "longform_track_row" => Ok(conformance::track_row(
            val(p, "ed"),
            str_or(p, "source", ""),
            str_or(p, "track", ""),
        )),
        "longform_compiled_track_row" => Ok(conformance::compiled_track_row(
            val(p, "probe"),
            str_or(p, "track", ""),
        )),
        "longform_mode_row" => Ok(conformance::mode_row(
            val(p, "ed"),
            str_or(p, "source", ""),
            str_or(p, "stage", "submission"),
        )),
        "longform_detect_engine" => Ok(json!(conformance::detect_engine(
            val(p, "ed"),
            str_or(p, "source", ""),
            opt_str(p, "explicit"),
        ))),
        "longform_forbidden_packages_row" => Ok(json!(conformance::forbidden_packages_row(
            val(p, "ed"),
            str_or(p, "source", ""),
        ))),
        "longform_body_end_char_in_source" => {
            let exempt = vec_str(p, "exempt");
            Ok(json!(conformance::body_end_char_in_source(
                str_or(p, "source", ""),
                &exempt
            )))
        }
        "longform_break_end" => Ok(json!(conformance::break_end_chars(
            str_or(p, "text", ""),
            i64_or(p, "start", 0).max(0) as usize,
            i64_or(p, "end", 0).max(0) as usize,
        ))),

        // ── appendix ──
        "longform_appendix_plan_paths" => Ok(json!(appendix::plan_paths(val(p, "plan")))),
        "longform_appendix_plan_errors" => Ok(json!(appendix::plan_errors(
            val(p, "plan"),
            Path::new(str_or(p, "paper_dir", "")),
        ))),
        "longform_appendix_sections" => {
            Ok(json!(appendix::appendix_sections(str_or(p, "source", ""))))
        }
        "longform_appendix_audit" => Ok(appendix::audit(
            str_or(p, "source", ""),
            opt_val(p, "plan"),
            Path::new(str_or(p, "paper_dir", "")),
        )),

        // ── review & render ──
        "longform_pc_reviewer_roles" => Ok(review_render::pc_reviewer_roles()),
        "longform_review_messages" => {
            let checklist = vec_val(p, "checklist");
            let section_ids = vec_str(p, "section_ids");
            Ok(json!(review_render::review_messages(
                val(p, "doc_type"),
                str_or(p, "venue", ""),
                str_or(p, "text", ""),
                &checklist,
                &section_ids,
            )))
        }
        "longform_prompt_digest" => {
            let checklist = vec_val(p, "checklist");
            Ok(json!(review_render::prompt_digest(
                val(p, "doc_type"),
                &checklist
            )))
        }
        "longform_parse_review" => {
            let checklist = vec_val(p, "checklist");
            let section_ids = vec_str(p, "section_ids");
            let (parsed, errs) = review_render::parse_review(
                str_or(p, "content", ""),
                val(p, "doc_type"),
                &checklist,
                &section_ids,
            )?;
            Ok(json!([parsed, errs]))
        }
        "longform_review_verdict" => Ok(review_render::review_verdict(
            i64_or(p, "overall", 0),
            str_or(p, "judge_model", ""),
            str_or(p, "digest", ""),
            opt_val(p, "calibration"),
        )),
        "longform_pc_reviewer_messages" => {
            let rubric = vec_val(p, "rubric");
            let images = vec_str(p, "page_image_b64s");
            Ok(json!(review_render::pc_reviewer_messages(
                val(p, "role"),
                str_or(p, "venue", ""),
                str_or(p, "text", ""),
                &rubric,
                &images,
            )))
        }
        "longform_parse_pc_review" => {
            let rubric = vec_val(p, "rubric");
            let (parsed, errs) = review_render::parse_pc_review(
                str_or(p, "content", ""),
                str_or(p, "role_id", ""),
                &rubric,
            );
            Ok(json!([parsed, errs]))
        }
        "longform_ac_meta_messages" => {
            let reviews = vec_val(p, "reviews");
            Ok(json!(review_render::ac_meta_messages(
                str_or(p, "venue", ""),
                str_or(p, "title", ""),
                &reviews,
            )))
        }
        "longform_parse_ac_meta" => {
            let (parsed, errs) = review_render::parse_ac_meta(str_or(p, "content", ""));
            Ok(json!([parsed, errs]))
        }
        "longform_format_committee_review_md" => Ok(json!(
            review_render::format_committee_review_md(val(p, "report"))
        )),
        "longform_body_end_location" => Ok(json!(review_render::body_end_location(str_or(
            p, "aux", ""
        )))),
        "longform_page_overrun_message" => {
            let exempt = vec_str(p, "exempt");
            Ok(json!(review_render::page_overrun_message(
                str_or(p, "aux", ""),
                i64_or(p, "page_limit", 0),
                &exempt,
            )?))
        }
        "longform_figure_block" => Ok(json!(review_render::figure_block(val(p, "figure")))),
        "longform_assemble_main_tex" => {
            let figures = vec_val(p, "figures");
            Ok(json!(review_render::assemble_main_tex(
                val(p, "doc_type"),
                val(p, "brief"),
                val(p, "kit"),
                val(p, "sections"),
                val(p, "outline"),
                &figures,
                opt_str(p, "main_template_text"),
            )?))
        }
        "longform_forbidden_package_uses" => {
            let forbidden = vec_str(p, "forbidden");
            Ok(json!(review_render::forbidden_package_uses_from_text(
                str_or(p, "expanded_text", ""),
                &forbidden,
            )))
        }
        "longform_extract_required_packages" => {
            let style_texts = vec_str(p, "style_texts");
            let shipped_stems = vec_str(p, "shipped_stems");
            Ok(json!(review_render::extract_required_packages(
                &style_texts,
                &shipped_stems,
            )))
        }
        "longform_parse_compile_logs" => {
            let exempt = vec_str(p, "exempt");
            Ok(review_render::parse_compile_logs(
                str_or(p, "log", ""),
                str_or(p, "blg", ""),
                str_or(p, "aux", ""),
                i64_or(p, "pages", 0),
                i64_or(p, "page_limit", 0),
                &exempt,
            ))
        }
        "longform_arm_bar_figure_tex" => {
            let (tex, cap) = review_render::arm_bar_figure_tex(val(p, "summary"));
            Ok(json!([tex, cap]))
        }
        "longform_csv_curve_figure_tex" => {
            let (tex, cap) = review_render::csv_curve_figure_tex(
                str_or(p, "csv_text", ""),
                str_or(p, "filename", ""),
            );
            Ok(json!([tex, cap]))
        }
        "longform_build_slide_material_md" => {
            let sec_map = map_val(p, "sec_map");
            Ok(json!(review_render::build_slide_material_md(
                str_or(p, "title", ""),
                str_or(p, "venue", ""),
                str_or(p, "goal", ""),
                &sec_map,
                str_or(p, "fallback_pdf_text", ""),
                val(p, "dossier"),
            )))
        }

        // ── experiments, experiment_source, compute_backends ──
        "longform_bundle_experiment_source" => {
            let code = req_b64_bytes(p, "code_b64")?;
            experiments::bundle_experiment_source(
                str_or(p, "actor_scope", ""),
                str_or(p, "project_root", ""),
                &code,
                str_or(p, "code_sha256", ""),
                val(p, "plan"),
                str_or(p, "provider", ""),
                str_or(p, "cell_name", ""),
                str_or(p, "arm", ""),
                val(p, "seed"),
                val(p, "attempt"),
            )
        }
        "longform_decode_result_json" => experiments::decode_result_json(str_or(p, "payload", "")),
        "longform_same_json_value" => Ok(json!(experiments::same_json_value(
            val(p, "left"),
            val(p, "right")
        ))),
        "longform_validate_observation" => {
            let metrics = vec_str(p, "metric_names");
            experiments::validate_observation(
                val(p, "data"),
                str_or(p, "arm", ""),
                i64_or(p, "seed", 0),
                &metrics,
            )?;
            Ok(json!(true))
        }
        "longform_validate_direction" => {
            experiments::validate_direction(val(p, "direction"), str_or(p, "path_display", ""))
        }
        "longform_build_direction_from_research" => experiments::build_direction_from_research(
            val(p, "research_payload"),
            str_or(p, "venue", ""),
            opt_i64(p, "resolved_year"),
            str_or(p, "paper_type", ""),
            i64_or(p, "idea_index", 0),
            str_or(p, "writer_model", ""),
            str_or(p, "judge_model", ""),
            str_or(p, "project_lead", ""),
        ),
        "longform_experiment_plan_errors" => Ok(json!(experiments::plan_errors(
            val(p, "plan"),
            opt_f64(p, "budget_seconds"),
        ))),
        "longform_python_block" => Ok(json!(experiments::python_block(str_or(p, "content", "")))),
        "longform_summarize_cells" => {
            let cells = map_val(p, "cells");
            experiments::summarize_cells(val(p, "plan"), &cells)
        }
        "longform_dossier_from_summary" => experiments::dossier_from_summary(
            val(p, "plan"),
            val(p, "summary"),
            str_or(p, "summary_path", ""),
            str_or(p, "figure", ""),
            str_or(p, "bib", ""),
            str_or(p, "plan_path", ""),
            str_or(p, "prereg_path", ""),
        ),
        "longform_gate_dossier_checks" => Ok(json!(experiments::gate_dossier_checks(
            Path::new(str_or(p, "run_dir", "")),
            val(p, "dossier"),
            bool_or(p, "brief_present", false),
        ))),

        // ── pipeline & recipe ──
        "longform_json_reply" => pipeline_recipe::json_reply(str_or(p, "content", "")),
        "longform_latex_blocks" => Ok(json!(pipeline_recipe::latex_blocks(str_or(
            p, "content", ""
        )))),
        "longform_strip_leading_section_heading" => Ok(json!(
            pipeline_recipe::strip_leading_section_heading(str_or(p, "text", ""))
        )),
        "longform_source_paths" => Ok(json!(pipeline_recipe::source_paths(val(p, "fact")))),
        "longform_cited_lines" => Ok(json!(pipeline_recipe::cited_lines(
            val(p, "fact"),
            str_or(p, "rel", "")
        ))),
        "longform_source_excerpt" => Ok(json!(pipeline_recipe::source_excerpt(
            Path::new(str_or(p, "paper_dir", "")),
            val(p, "fact"),
        ))),
        "longform_record_authors_list" => Ok(json!(pipeline_recipe::record_authors_list(val(
            p, "record"
        )))),
        "longform_canonical_bib_key" => {
            let mut used = set_str(p, "used");
            let key = pipeline_recipe::canonical_bib_key(
                opt_val(p, "record"),
                &mut used,
                str_or(p, "fallback_cid", ""),
            );
            Ok(json!(key))
        }
        "longform_bib_entry" => Ok(json!(pipeline_recipe::bib_entry(
            str_or(p, "key", ""),
            val(p, "record")
        ))),
        "longform_record_year" => Ok(json!(pipeline_recipe::record_year(val(p, "record")))),
        "longform_bib_keys_in_text" => Ok(json!(pipeline_recipe::bib_keys_in_text(str_or(
            p, "bib", ""
        )))),
        "longform_freshness_errors" => Ok(json!(pipeline_recipe::freshness_errors(val(p, "kit")))),
        "longform_brief_schema_errors" => Ok(json!(pipeline_recipe::brief_schema_errors(
            Path::new(str_or(p, "paper_dir", "")),
            val(p, "brief"),
            opt_val(p, "draft"),
        ))),
        "longform_gate_dossier_core" => Ok(json!(pipeline_recipe::gate_dossier_core(
            Path::new(str_or(p, "paper_dir", "")),
            str_or(p, "brief_type", ""),
            bool_or(p, "draft_mode", false),
            val(p, "art"),
        ))),
        "longform_gate_evidence_core" => {
            let usable = vec_str(p, "usable_claim_ids");
            let views = vec_str(p, "draft_views");
            Ok(json!(pipeline_recipe::gate_evidence_core(
                &usable,
                bool_or(p, "draft_mode", false),
                &views,
                val(p, "art"),
            )))
        }
        "longform_gate_novelty_core" => {
            let strengths = map_val(p, "strengths");
            Ok(json!(pipeline_recipe::gate_novelty_core(
                &strengths,
                val(p, "art")
            )))
        }
        "longform_gate_outline_core" => {
            let strengths = map_val(p, "strengths");
            Ok(json!(pipeline_recipe::gate_outline_core(
                str_or(p, "doc_type_name", ""),
                val(p, "dossier"),
                &strengths,
                val(p, "art"),
            )?))
        }
        "longform_without_bibliography" => Ok(json!(pipeline_recipe::without_bibliography(
            str_or(p, "text", "")
        ))),
        "longform_refs_in_text" => Ok(json!(pipeline_recipe::refs_in_text(str_or(p, "text", "")))),
        "longform_labels_in_text" => Ok(json!(pipeline_recipe::labels_in_text(str_or(
            p, "text", ""
        )))),
        "longform_section_check" => {
            let bib_keys = vec_str(p, "bib_keys");
            let fact_ids = vec_str(p, "dossier_fact_ids");
            if let Some(h) = p.get("pool_handle").and_then(Value::as_u64) {
                let pool = state.source_pools.get(&h).ok_or_else(|| {
                    ResearchError::key_error(format!("unknown source_pool handle: {h}"))
                })?;
                Ok(json!(pipeline_recipe::section_check(
                    str_or(p, "doc_type_name", ""),
                    opt_val(p, "data_rules"),
                    str_or(p, "section_id", ""),
                    str_or(p, "text", ""),
                    pool,
                    &bib_keys,
                    &fact_ids,
                    bool_or(p, "fragment", false),
                )?))
            } else {
                let sources = map_val(p, "sources");
                let pool = provenance::SourcePool::new(&sources, &bib_keys);
                Ok(json!(pipeline_recipe::section_check(
                    str_or(p, "doc_type_name", ""),
                    opt_val(p, "data_rules"),
                    str_or(p, "section_id", ""),
                    str_or(p, "text", ""),
                    &pool,
                    &bib_keys,
                    &fact_ids,
                    bool_or(p, "fragment", false),
                )?))
            }
        }
        "longform_prose_words" => Ok(json!(pipeline_recipe::prose_words(str_or(
            p,
            "expanded_text",
            ""
        )))),
        "longform_sentence_count" => Ok(json!(pipeline_recipe::sentence_count(str_or(
            p,
            "expanded_text",
            ""
        )))),
        "longform_anchors" => {
            let (cites, refs, nums) =
                pipeline_recipe::anchors(str_or(p, "raw_text", ""), str_or(p, "expanded_text", ""));
            Ok(json!([cites, refs, nums]))
        }
        "longform_review_badness" => {
            let t = pipeline_recipe::review_badness(val(p, "review"));
            Ok(json!([t.0, t.1, t.2, t.3]))
        }
        "longform_render_measure" => {
            let t = pipeline_recipe::render_measure(val(p, "report"));
            Ok(json!([t.0, t.1, t.2, t.3, t.4]))
        }
        "longform_located_failures" => Ok(json!(pipeline_recipe::located_failures(
            str_or(p, "main_tex", ""),
            val(p, "report"),
        ))),
        "longform_adoption_line" => Ok(json!(pipeline_recipe::adoption_line(
            opt_val(p, "comparison"),
            bool_or(p, "adopted", false),
            opt_val(p, "dropped"),
            opt_usize(p, "changes").unwrap_or(0),
        ))),
        "longform_body_text_before_references" => Ok(json!(
            pipeline_recipe::body_text_before_references(str_or(p, "text", ""))
        )),
        "longform_blind_explanation" => {
            Ok(json!(pipeline_recipe::blind_explanation(val(p, "result"))))
        }
        "longform_pipeline_slug" => {
            Ok(json!(pipeline_recipe::pipeline_slug(str_or(p, "text", ""))))
        }
        "longform_references_markdown" => Ok(json!(pipeline_recipe::references_markdown(val(
            p, "report"
        )))),
        "longform_provenance_markdown" => Ok(json!(pipeline_recipe::provenance_markdown(val(
            p, "report"
        )))),
        "longform_writer_context" => {
            let usable = vec_val(p, "usable_facts");
            let strengths = map_val(p, "strengths");
            let directives = vec_str(p, "directives");
            let figures = vec_val(p, "figures");
            let novelty = vec_val(p, "novelty_rows");
            let bib_keys = vec_str(p, "bib_keys");
            Ok(json!(pipeline_recipe::writer_context(
                str_or(p, "doc_type_name", ""),
                val(p, "brief"),
                i64_or(p, "page_limit", 0),
                bool_or(p, "draft_mode", false),
                &usable,
                &strengths,
                opt_val(p, "data_rules"),
                &directives,
                &figures,
                &novelty,
                &bib_keys,
            )?))
        }
        "longform_recipe_depth" => {
            let (s, w) = pipeline_recipe::recipe_depth(str_or(p, "depth", ""));
            Ok(json!([s, w]))
        }
        "longform_recipe_checkpoint_version" => {
            Ok(json!(pipeline_recipe::recipe_checkpoint_version(
                str_or(p, "revision", ""),
                val(p, "payload")
            )))
        }
        "longform_recipe_parse_json" => {
            pipeline_recipe::recipe_parse_json(str_or(p, "content", ""))
        }
        "longform_recipe_outline_prompt" => {
            let cards = vec_val(p, "cards");
            Ok(json!(pipeline_recipe::recipe_outline_prompt(
                str_or(p, "topic", ""),
                str_or(p, "lang", "en"),
                str_or(p, "depth", ""),
                &cards,
            )))
        }
        "longform_recipe_parse_outline" => pipeline_recipe::recipe_parse_outline(
            str_or(p, "content", ""),
            str_or(p, "topic", ""),
            str_or(p, "depth", ""),
        ),
        "longform_recipe_gate_outline" => Ok(json!(pipeline_recipe::recipe_gate_outline(
            str_or(p, "depth", ""),
            val(p, "art"),
        ))),
        "longform_recipe_section_prompt_prefix" => {
            let cards = vec_val(p, "cards");
            Ok(json!(pipeline_recipe::recipe_section_prompt_prefix(
                str_or(p, "lang", "en"),
                str_or(p, "depth", ""),
                str_or(p, "title", ""),
                &cards,
            )))
        }
        "longform_recipe_section_prompt" => Ok(json!(pipeline_recipe::recipe_section_prompt(
            str_or(p, "lang", "en"),
            str_or(p, "prefix", ""),
            str_or(p, "heading", ""),
        ))),
        "longform_recipe_assemble_markdown" => {
            let cards = vec_val(p, "cards");
            let sec_arts = map_val(p, "section_artifacts");
            Ok(pipeline_recipe::recipe_assemble_markdown(
                str_or(p, "lang", "en"),
                str_or(p, "depth", ""),
                val(p, "outline"),
                &cards,
                &sec_arts,
            ))
        }
        "longform_digest_canonical" => {
            Ok(json!(pipeline_recipe::digest_canonical(val(p, "value"))))
        }
        "longform_json_compact" => Ok(json!(pipeline_recipe::json_compact(val(p, "value")))),
        // Deep pipeline stage ops
        "longform_pipeline_copy_non_venue_kit" => pipeline_stages::copy_non_venue_kit(
            Path::new(str_or(p, "paper_dir", "")),
            Path::new(str_or(p, "kit_dir", "")),
            val(p, "brief"),
            opt_f64(p, "fetched_at").unwrap_or(0.0),
        ),
        "longform_pipeline_intake_finalize" => pipeline_stages::intake_finalize(
            val(p, "brief"),
            val(p, "kit"),
            val(p, "owner_directives"),
            val(p, "portfolio"),
            opt_f64(p, "run_started").unwrap_or(0.0),
            opt_val(p, "draft"),
            str_or(p, "doc_type_name", ""),
            opt_val(p, "data_rules"),
        ),
        "longform_pipeline_gate_intake" => Ok(json!(pipeline_stages::gate_intake(
            Path::new(str_or(p, "paper_dir", "")),
            Path::new(str_or(p, "workdir", "")),
            val(p, "art"),
            val(p, "catalogue"),
        ))),
        "longform_pipeline_run_dossier" => pipeline_stages::run_dossier(
            Path::new(str_or(p, "paper_dir", "")),
            Path::new(str_or(p, "workdir", "")),
            opt_val(p, "draft"),
            bool_or(p, "draft_mode", false),
        ),
        "longform_pipeline_evidence_material" => {
            let refs = vec_val(p, "refs");
            Ok(json!(pipeline_stages::evidence_material(
                Path::new(str_or(p, "paper_dir", "")),
                val(p, "dossier"),
                &refs,
            )))
        }
        "longform_pipeline_prepare_evidence" => {
            let fb = vec_str(p, "feedback");
            Ok(pipeline_stages::prepare_evidence(
                Path::new(str_or(p, "paper_dir", "")),
                val(p, "dossier"),
                &fb,
                bool_or(p, "draft_mode", false),
                str_or(p, "draft_reading", ""),
            ))
        }
        "longform_pipeline_finalize_evidence" => {
            let to_judge = vec_val(p, "to_judge");
            Ok(pipeline_stages::finalize_evidence(
                &to_judge,
                opt_val(p, "judged_reply"),
                opt_val(p, "draft_reply"),
                str_or(p, "lead", ""),
            ))
        }
        "longform_pipeline_prepare_novelty" => {
            let sr = vec_val(p, "search_results");
            let uf = vec_val(p, "usable_facts");
            let er = vec_val(p, "evidence_rows");
            let st = map_val(p, "strengths");
            let fb = vec_str(p, "feedback");
            Ok(pipeline_stages::prepare_novelty(
                val(p, "brief"),
                &sr,
                &uf,
                &er,
                &st,
                &fb,
            ))
        }
        "longform_pipeline_finalize_novelty" => {
            let statuses = vec_val(p, "statuses");
            let candidates = vec_val(p, "candidates");
            let digest = vec_val(p, "digest");
            let used = vec_str(p, "used_bib_keys");
            Ok(pipeline_stages::finalize_novelty(
                &statuses,
                &candidates,
                &digest,
                opt_val(p, "reply"),
                &used,
            ))
        }
        "longform_pipeline_outline_prompt" => {
            let fb = vec_str(p, "feedback");
            pipeline_stages::outline_prompt(
                bool_or(p, "draft_mode", false),
                str_or(p, "doc_type_name", ""),
                str_or(p, "writer_context", ""),
                str_or(p, "draft_text", ""),
                str_or(p, "draft_reading", ""),
                &fb,
            )
        }
        "longform_pipeline_finalize_outline" => {
            let existing_rows = vec_val(p, "existing_rows");
            Ok(pipeline_stages::finalize_outline(
                bool_or(p, "draft_mode", false),
                &existing_rows,
                val(p, "reply"),
            ))
        }
        "longform_pipeline_provenance_sources" => {
            let df = p.get("draft_files").and_then(Value::as_object);
            Ok(Value::Object(pipeline_stages::provenance_sources(
                Path::new(str_or(p, "paper_dir", "")),
                bool_or(p, "draft_mode", false),
                df,
                str_or(p, "draft_text", ""),
                val(p, "dossier"),
            )))
        }
        "longform_pipeline_reference_check" => {
            let secs = map_val(p, "sections");
            let figs = vec_val(p, "figures");
            Ok(json!(pipeline_stages::reference_check(
                &secs,
                &figs,
                bool_or(p, "draft_mode", false),
                str_or(p, "draft_text", ""),
            )))
        }
        "longform_pipeline_packages" => Ok(json!(pipeline_stages::packages_summary(
            bool_or(p, "draft_mode", false),
            str_or(p, "draft_text", ""),
            bool_or(p, "needs_venue", false),
            str_or(p, "venue_name", ""),
            val(p, "kit"),
        )?)),
        "longform_pipeline_draft_prompt" => {
            let fb = vec_str(p, "own_feedback");
            Ok(json!(pipeline_stages::draft_prompt(
                str_or(p, "doc_type_name", ""),
                str_or(p, "prefix", ""),
                val(p, "outline"),
                val(p, "row"),
                str_or(p, "packages", ""),
                i64_or(p, "page_limit", 0),
                &fb,
            )))
        }
        "longform_pipeline_draft_fix_prompt" => {
            let probs = vec_str(p, "problems");
            Ok(json!(pipeline_stages::draft_fix_prompt(
                str_or(p, "prefix", ""),
                str_or(p, "sid", ""),
                str_or(p, "title", ""),
                str_or(p, "body", ""),
                &probs,
            )))
        }
        "longform_pipeline_run_draft_existing" => pipeline_stages::run_draft_existing(
            Path::new(str_or(p, "workdir", "")),
            str_or(p, "doc_type_name", ""),
            opt_val(p, "data_rules"),
            str_or(p, "draft_text", ""),
        ),
        "longform_pipeline_sections_errors" => {
            let h = req_handle(p, "pool_handle")?;
            let pool = state
                .source_pools
                .get(&h)
                .ok_or_else(|| ResearchError::value_error("unknown source pool handle"))?;
            let secs = map_val(p, "sections");
            let bib_keys = vec_str(p, "bib_keys");
            let fids = vec_str(p, "dossier_fact_ids");
            let figs = vec_val(p, "figures");
            Ok(json!(pipeline_stages::sections_errors(
                pool,
                str_or(p, "doc_type_name", ""),
                opt_val(p, "data_rules"),
                &secs,
                &bib_keys,
                &fids,
                &figs,
                bool_or(p, "draft_mode", false),
                str_or(p, "draft_text", ""),
            )?))
        }
        "longform_pipeline_submission_text" => {
            let osecs = vec_val(p, "outline_sections");
            let figs = vec_val(p, "figures");
            let secs = map_val(p, "sections");
            let bib_entries = vec_val(p, "bib_entries");
            Ok(json!(pipeline_stages::submission_text(
                str_or(p, "title", ""),
                &osecs,
                &figs,
                &secs,
                bool_or(p, "draft_mode", false),
                opt_val(p, "draft_macros"),
                &bib_entries,
            )))
        }
        "longform_pipeline_critique_markdown" => Ok(json!(pipeline_stages::critique_markdown(
            str_or(p, "judge_model", ""),
            val(p, "review"),
            val(p, "verdict"),
        ))),
        "longform_pipeline_judge_instruction" => pipeline_stages::judge_instruction(
            str_or(p, "doc_type_name", ""),
            val(p, "brief"),
            i64_or(p, "page_limit", 0),
        ),
        "longform_pipeline_edit_prompt" => {
            let probs = vec_str(p, "problems");
            Ok(json!(pipeline_stages::edit_prompt(
                str_or(p, "writer_context", ""),
                str_or(p, "sid", ""),
                str_or(p, "text", ""),
                &probs,
                bool_or(p, "is_final", false),
            )))
        }
        "longform_pipeline_apply_checked_edits" => {
            let h = req_handle(p, "pool_handle")?;
            let pool = state
                .source_pools
                .get(&h)
                .ok_or_else(|| ResearchError::value_error("unknown source pool handle"))?;
            let bib_keys = vec_str(p, "bib_keys");
            let fids = vec_str(p, "dossier_fact_ids");
            let figs = vec_val(p, "figures");
            let ev_rows = vec_val(p, "evidence_rows");
            let files = map_val(p, "files");
            let proposals = vec_val(p, "proposals");
            pipeline_stages::apply_checked_edits(
                pool,
                str_or(p, "doc_type_name", ""),
                opt_val(p, "data_rules"),
                &bib_keys,
                &fids,
                &figs,
                &ev_rows,
                bool_or(p, "draft_mode", false),
                str_or(p, "draft_text", ""),
                opt_val(p, "draft_macros"),
                &files,
                &proposals,
                bool_or(p, "copy_edit", false),
            )
        }
        "longform_pipeline_revise_existing_problems" => Ok(
            pipeline_stages::revise_existing_problems(
                val(p, "review"),
                val(p, "draft"),
                bool_or(p, "is_final", false),
            ),
        ),
        "longform_pipeline_finalize_revise_existing" => {
            let df = map_val(p, "draft_files");
            let ff = map_val(p, "final_files");
            let fs_map = map_val(p, "final_sections");
            let applied = vec_val(p, "applied");
            let rejected = vec_val(p, "rejected");
            let deferred = vec_val(p, "deferred");
            pipeline_stages::finalize_revise_existing(
                str_or(p, "doc_type_name", ""),
                opt_val(p, "data_rules"),
                &df,
                &ff,
                &fs_map,
                &applied,
                &rejected,
                opt_val(p, "comparison"),
                bool_or(p, "adopted", false),
                opt_val(p, "dropped"),
                &deferred,
                bool_or(p, "is_final", false),
            )
        }
        "longform_pipeline_revise_section_prompt" => {
            let rows = vec_val(p, "rows");
            let failed = vec_val(p, "failed_items");
            Ok(json!(pipeline_stages::revise_section_prompt(
                str_or(p, "prefix", ""),
                str_or(p, "sid", ""),
                str_or(p, "current_text", ""),
                &rows,
                &failed,
            )))
        }
        "longform_pipeline_revise_fix_prompt" => {
            let probs = vec_str(p, "problems");
            Ok(json!(pipeline_stages::revise_fix_prompt(
                str_or(p, "prefix", ""),
                str_or(p, "sid", ""),
                str_or(p, "candidate", ""),
                &probs,
            )))
        }
        "longform_pipeline_revise_targets" => {
            let cur = map_val(p, "current");
            Ok(pipeline_stages::revise_targets(&cur, val(p, "review")))
        }
        "longform_pipeline_finalize_revise" => {
            let draft = map_val(p, "draft");
            let current = map_val(p, "current");
            let all_rej = map_val(p, "all_rejected");
            let rounds = vec_val(p, "rounds");
            Ok(pipeline_stages::finalize_revise(
                &draft,
                &current,
                &all_rej,
                opt_val(p, "final_comparison"),
                bool_or(p, "any_adopted", false),
                opt_val(p, "last_dropped"),
                &rounds,
                val(p, "current_review"),
                val(p, "current_verdict"),
            ))
        }
        "longform_pipeline_repair_sections_prompt" => {
            let secs = map_val(p, "sections");
            let fails = vec_str(p, "failures");
            Ok(json!(pipeline_stages::repair_sections_prompt(
                str_or(p, "writer_context", ""),
                &secs,
                &fails,
                str_or(p, "packages", ""),
                i64_or(p, "page_limit", 0),
            )))
        }
        "longform_pipeline_repair_edits_prompt" => {
            let secs = map_val(p, "sections");
            let fails = vec_str(p, "failures");
            Ok(json!(pipeline_stages::repair_edits_prompt(
                str_or(p, "writer_context", ""),
                &secs,
                &fails,
                str_or(p, "packages", ""),
                i64_or(p, "page_limit", 0),
                bool_or(p, "is_final", false),
            )))
        }
        "longform_pipeline_filter_final_repair_edits" => {
            let props = vec_val(p, "proposals");
            Ok(pipeline_stages::filter_final_repair_edits(
                &props,
                bool_or(p, "draft_mode", false),
                opt_val(p, "draft_macros"),
            ))
        }
        "longform_pipeline_finalize_render" => {
            let rep = map_val(p, "report");
            let repaired = vec_str(p, "repaired");
            let doc = map_val(p, "doc");
            let original = map_val(p, "original");
            let repair_log = vec_val(p, "repair_log");
            let stale = vec_str(p, "stale_template_files");
            Ok(pipeline_stages::finalize_render(
                &rep,
                &repaired,
                str_or(p, "build", ""),
                str_or(p, "main_name", "main.tex"),
                str_or(p, "baseline_pdf", ""),
                opt_val(p, "conformance"),
                opt_val(p, "appendix_report"),
                bool_or(p, "existing", false),
                &doc,
                &original,
                &repair_log,
                &stale,
                i64_or(p, "page_limit", 0),
            ))
        }
        "longform_pipeline_blind_markdown" => Ok(json!(pipeline_stages::blind_markdown(
            str_or(p, "judge_model", ""),
            val(p, "result"),
        ))),
        "longform_pipeline_gate_blind" => Ok(json!(pipeline_stages::gate_blind(val(p, "art")))),
        "longform_pipeline_audit_provenance" => pipeline_stages::audit_provenance(
            Path::new(str_or(p, "workdir", "")),
            Path::new(str_or(p, "paper_dir", "")),
        ),
        "longform_pipeline_delivery_pdf_errors" => Ok(json!(pipeline_stages::delivery_pdf_errors(
            Path::new(str_or(p, "pdf_path", "")),
            opt_str(p, "pdf_sha256_override"),
            val(p, "render"),
            bool_or(p, "needs_venue", false),
        ))),
        "longform_pipeline_build_manifest" => Ok(pipeline_stages::build_delivery_manifest(
            val(p, "brief"),
            str_or(p, "pdf_name", ""),
            str_or(p, "pdf_sha256", ""),
            val(p, "intake"),
            val(p, "dossier"),
            opt_val(p, "evidence"),
            val(p, "critique"),
            val(p, "revise"),
            val(p, "render"),
            val(p, "blind"),
            val(p, "provenance"),
            val(p, "references"),
            val(p, "models_by_call"),
            opt_f64(p, "delivered_at").unwrap_or(0.0),
        )),
        "longform_pipeline_gate_deliver" => Ok(json!(pipeline_stages::gate_deliver(
            val(p, "art"),
            val(p, "render"),
            bool_or(p, "needs_venue", false),
        ))),
        "longform_pipeline_input_version" => {
            let rules = vec_val(p, "rules");
            Ok(json!(pipeline_stages::input_version(
                Path::new(str_or(p, "package_dir", "")),
                Path::new(str_or(p, "paper_dir", "")),
                val(p, "intake"),
                opt_val(p, "portfolio_policy"),
                &rules,
            )?))
        }

        _ => Err(ResearchError::value_error(format!(
            "unknown longform rpc op: {op}"
        ))),
    }
}

pub fn all_op_names() -> Vec<&'static str> {
    vec![
        "version",
        "ping",
        "ops",
        // research
        "research_extract_arxiv_id",
        "research_normalize_arxiv_id",
        "research_bounded_integer",
        "research_normalize_idea_count",
        "research_normalize_harvest_count",
        "research_normalize_seed_arxiv_ids",
        "research_normalize_discovered_arxiv_ids",
        "research_normalize_request",
        "research_normalize_observation_format",
        "research_normalize_decision_rule",
        "research_normalize_measurement_scope",
        "research_measured_outcome",
        "research_partition_digest",
        "research_partition_valid",
        "research_fsum",
        "research_hypot_slice",
        "research_paired_statistics",
        "research_verify_observations",
        "research_decode_observation_json",
        "research_observation_contract",
        "research_build_paired_observation",
        "research_map_raw_state",
        "research_is_canonical_state",
        "research_normalize_execution_observation",
        "research_extract_execution_observation",
        "research_provider_scope_for_tool",
        "research_execution_reducer_create",
        "research_execution_reducer_observe",
        "research_execution_reducer_status",
        "research_execution_reducer_drop",
        "research_reduce_execution_state",
        "research_receipt_execution_status",
        "research_parse_execution_state",
        "research_iter_execution_states",
        "research_science_reducer_create",
        "research_science_reducer_observe",
        "research_science_reducer_state",
        "research_science_reducer_consistent_with",
        "research_science_reducer_summary",
        "research_science_reducer_drop",
        "research_reduce_scientific_receipts",
        "research_normalize_receipt_evidence",
        "research_receipt_evidence_digest",
        "research_bound_receipt_evidence",
        "research_normalize_portfolio",
        "research_authoritative",
        "research_receipt_outcome_consistent",
        "research_effective_outcome",
        "research_has_conflicting_evidence",
        "research_has_unresolved_evidence",
        "research_decision",
        "research_manuscript_audit",
        "research_normalize_source_path",
        "research_source_tree_digest",
        "research_empty_source_index_reference",
        "research_normalize_source_index_reference",
        "research_receipt_source_key",
        "research_receipt_source_digest",
        "research_empty_receipt_page_reference",
        "research_normalize_receipt_page_reference",
        "research_normalize_protocol",
        "research_normalize_bindings",
        "research_normalize_tool_receipts",
        "research_normalize_run_evidence",
        "research_run_result_identity",
        "research_normalize_claims",
        "research_normalize_manuscript",
        "research_normalize_source_files",
        "research_normalize_visuals",
        "research_default_program_fields",
        "research_hypothesis_identity_payload",
        "research_dependency_digests",
        "research_claim_evidence_digest",
        "research_scope_digest",
        "research_empty_history",
        "research_normalize_history",
        "research_summary_for_program",
        "research_observation_commitment_hex",
        "research_aggregate_observation",
        "research_validated_evidence",
        "research_scientific_dependency_digest",
        "research_normalized_compiled_build",
        "research_compilation_current",
        "research_normalize_program_fields",
        "research_readiness",
        "research_encoded_program_size",
        "research_compact_observations",
        "research_normalize_doi",
        "research_nonnegative_integer",
        "research_bibliometrics",
        "research_semantic_record",
        "research_crossref_record",
        "research_query_families",
        "research_max_citation_calls",
        "research_discovery_create",
        "research_discovery_count",
        "research_discovery_accept",
        "research_discovery_add_citation_edge",
        "research_discovery_next_graph_core",
        "research_discovery_finalize",
        "research_discovery_drop",
        "research_suggest_capabilities",
        "research_build_capability_catalog",
        "research_validate_bindings",
        "research_latex_escape",
        "research_scaffold_source_files",
        "research_export_source_zip_b64",
        "research_compare_quality",
        "research_eval_clip",
        "research_eval_idea_view",
        "research_eval_judge_messages",
        "research_eval_clean_judgement",
        "research_eval_disagreement",
        "research_eval_aggregate",
        "research_revision_identify",
        "research_revision_critique_issues",
        "research_revision_actionable",
        "research_revision_content",
        "research_revision_context",
        "research_revision_retire_closed_gaps",
        "research_revision_validate_candidate",
        "research_revision_merge_review",
        "research_aggregate_usage",
        "research_project_progress",
        "research_verify_quote",
        "research_entailment_reduce_gap",
        "research_direction_hash",
        "research_direction_read_candidates",
        "research_ideate_digest",
        "research_fold_artifacts",
        "research_paper_projection",
        "research_merge_paper",
        "research_literature_projection",
        "research_survey_failure_projection",
        "research_error_text",
        "research_recover_evidence",
        "research_empty_workspace",
        "research_normalize_workspace",
        "research_validate_workspace_save_runs",
        "research_output_budget_for_window",
        "research_project_workspace",
        "research_find_idea",
        "research_find_gap",
        "research_idea_packet",
        "research_draft_messages",
        "research_finalize_draft_protocol",
        "research_normalize_action_logical_budget",
        "research_binding_applies",
        "research_action_instructions",
        "research_project_research_context",
        "research_build_action_messages",
        "research_observed_tool_payload",
        "research_build_tool_receipts",
        "research_merge_by_id",
        "research_merge_bound_arguments",
        "research_observed_reference",
        "research_sanitize_claims",
        "research_sanitize_visuals",
        "research_retain_completed_run",
        "research_completed_receipt_replay",
        "research_continue_pending_receipts_inline",
        "research_merge_pending_receipt_rows",
        "research_frozen_basis_identity",
        "research_frozen_hypothesis_identity",
        "research_require_experiment_decision_rule",
        "research_stamp_experiment_receipts",
        "research_apply_action_result_core",
        "research_normalize_and_dedup_pending_receipts",
        // longform
        "longform_strip_latex_comments",
        "longform_blank_latex_comments",
        "longform_iter_section_headings",
        "longform_document_types_all",
        "longform_get_document_type",
        "longform_sentences",
        "longform_words",
        "longform_lexical",
        "longform_contribution_list",
        "longform_finding_verbs_per_k",
        "longform_prose",
        "longform_evaluate_metric",
        "longform_check_style_metric",
        "longform_builtin_rules",
        "longform_parse_data_rules",
        "longform_outline_guidance_from_data",
        "longform_rules_for_type",
        "longform_strip_latex_arguments",
        "longform_latex_syntax_errors",
        "longform_lint_text",
        "longform_reported_numbers",
        "longform_stated_numbers",
        "longform_numbers_in",
        "longform_content_view",
        "longform_cite_keys",
        "longform_source_pool_create",
        "longform_source_pool_trace",
        "longform_source_pool_check",
        "longform_source_pool_drop",
        "longform_check_texts",
        "longform_provenance_describe",
        "longform_expand_tex",
        "longform_reachable_tex",
        "longform_macros",
        "longform_expand_macros",
        "longform_slug",
        "longform_sections",
        "longform_figures",
        "longform_apply_edits",
        "longform_mark_body_end",
        "longform_unified_diff_single",
        "longform_unified_patch",
        "longform_validate_catalogue",
        "longform_editions",
        "longform_edition",
        "longform_known_style_hashes",
        "longform_resolve_edition",
        "longform_strip_root",
        "longform_verify_destination",
        "longform_verify_pinned_archive",
        "longform_normalise_text",
        "longform_page_text",
        "longform_rule_quotes",
        "longform_venue_terms",
        "longform_frame_main_tex",
        "longform_content_rule_rows",
        "longform_assess_portfolio",
        "longform_reference_metadata",
        "longform_reference_status",
        "longform_reference_mismatch_detail",
        "longform_reference_describe",
        "longform_collect_cited_keys",
        "longform_reconcile_references",
        "longform_probe_pretex",
        "longform_mark_body_end_in_tree",
        "longform_layout_overrides",
        "longform_headings",
        "longform_loaded_paths",
        "longform_loaded_files",
        "longform_parse_probe",
        "longform_anonymity_rows",
        "longform_required_rows",
        "longform_template_rows",
        "longform_layout_row",
        "longform_style_options",
        "longform_track_row",
        "longform_compiled_track_row",
        "longform_mode_row",
        "longform_detect_engine",
        "longform_forbidden_packages_row",
        "longform_body_end_char_in_source",
        "longform_break_end",
        "longform_appendix_plan_paths",
        "longform_appendix_plan_errors",
        "longform_appendix_sections",
        "longform_appendix_audit",
        "longform_pc_reviewer_roles",
        "longform_review_messages",
        "longform_prompt_digest",
        "longform_parse_review",
        "longform_review_verdict",
        "longform_pc_reviewer_messages",
        "longform_parse_pc_review",
        "longform_ac_meta_messages",
        "longform_parse_ac_meta",
        "longform_format_committee_review_md",
        "longform_body_end_location",
        "longform_page_overrun_message",
        "longform_figure_block",
        "longform_assemble_main_tex",
        "longform_forbidden_package_uses",
        "longform_extract_required_packages",
        "longform_parse_compile_logs",
        "longform_arm_bar_figure_tex",
        "longform_csv_curve_figure_tex",
        "longform_build_slide_material_md",
        "longform_bundle_experiment_source",
        "longform_decode_result_json",
        "longform_same_json_value",
        "longform_validate_observation",
        "longform_validate_direction",
        "longform_build_direction_from_research",
        "longform_experiment_plan_errors",
        "longform_python_block",
        "longform_summarize_cells",
        "longform_dossier_from_summary",
        "longform_gate_dossier_checks",
        "longform_json_reply",
        "longform_latex_blocks",
        "longform_strip_leading_section_heading",
        "longform_source_paths",
        "longform_cited_lines",
        "longform_source_excerpt",
        "longform_record_authors_list",
        "longform_canonical_bib_key",
        "longform_bib_entry",
        "longform_record_year",
        "longform_bib_keys_in_text",
        "longform_freshness_errors",
        "longform_brief_schema_errors",
        "longform_gate_dossier_core",
        "longform_gate_evidence_core",
        "longform_gate_novelty_core",
        "longform_gate_outline_core",
        "longform_without_bibliography",
        "longform_refs_in_text",
        "longform_labels_in_text",
        "longform_section_check",
        "longform_prose_words",
        "longform_sentence_count",
        "longform_anchors",
        "longform_review_badness",
        "longform_render_measure",
        "longform_located_failures",
        "longform_adoption_line",
        "longform_body_text_before_references",
        "longform_blind_explanation",
        "longform_pipeline_slug",
        "longform_references_markdown",
        "longform_provenance_markdown",
        "longform_writer_context",
        "longform_recipe_depth",
        "longform_recipe_checkpoint_version",
        "longform_recipe_parse_json",
        "longform_recipe_outline_prompt",
        "longform_recipe_parse_outline",
        "longform_recipe_gate_outline",
        "longform_recipe_section_prompt_prefix",
        "longform_recipe_section_prompt",
        "longform_recipe_assemble_markdown",
        "longform_digest_canonical",
        "longform_json_compact",
        "longform_pipeline_copy_non_venue_kit",
        "longform_pipeline_intake_finalize",
        "longform_pipeline_gate_intake",
        "longform_pipeline_run_dossier",
        "longform_pipeline_evidence_material",
        "longform_pipeline_prepare_evidence",
        "longform_pipeline_finalize_evidence",
        "longform_pipeline_prepare_novelty",
        "longform_pipeline_finalize_novelty",
        "longform_pipeline_outline_prompt",
        "longform_pipeline_finalize_outline",
        "longform_pipeline_provenance_sources",
        "longform_pipeline_reference_check",
        "longform_pipeline_packages",
        "longform_pipeline_draft_prompt",
        "longform_pipeline_draft_fix_prompt",
        "longform_pipeline_run_draft_existing",
        "longform_pipeline_sections_errors",
        "longform_pipeline_submission_text",
        "longform_pipeline_critique_markdown",
        "longform_pipeline_judge_instruction",
        "longform_pipeline_edit_prompt",
        "longform_pipeline_apply_checked_edits",
        "longform_pipeline_revise_existing_problems",
        "longform_pipeline_finalize_revise_existing",
        "longform_pipeline_revise_section_prompt",
        "longform_pipeline_revise_fix_prompt",
        "longform_pipeline_revise_targets",
        "longform_pipeline_finalize_revise",
        "longform_pipeline_repair_sections_prompt",
        "longform_pipeline_repair_edits_prompt",
        "longform_pipeline_filter_final_repair_edits",
        "longform_pipeline_finalize_render",
        "longform_pipeline_blind_markdown",
        "longform_pipeline_gate_blind",
        "longform_pipeline_audit_provenance",
        "longform_pipeline_delivery_pdf_errors",
        "longform_pipeline_build_manifest",
        "longform_pipeline_gate_deliver",
        "longform_pipeline_input_version",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rpc_version_and_ops() {
        let mut st = RpcState::new();
        let v = dispatch_op(&mut st, "version", &json!({})).unwrap();
        assert_eq!(v["crate"], "tofu-research");
        let ops = dispatch_op(&mut st, "ops", &json!({})).unwrap();
        assert!(ops.as_array().unwrap().len() > 200);
    }

    #[test]
    fn test_rpc_stateful_handles() {
        let mut st = RpcState::new();
        let h = dispatch_op(&mut st, "research_execution_reducer_create", &json!({}))
            .unwrap()
            .as_u64()
            .unwrap();
        let s = dispatch_op(
            &mut st,
            "research_execution_reducer_status",
            &json!({"handle": h}),
        )
        .unwrap();
        assert_eq!(s["status"], "planned");
        let dropped = dispatch_op(
            &mut st,
            "research_execution_reducer_drop",
            &json!({"handle": h}),
        )
        .unwrap();
        assert_eq!(dropped, true);

        let ph = dispatch_op(
            &mut st,
            "longform_source_pool_create",
            &json!({"sources": {"s": "accuracy 92.5%"}, "bib_keys": ["k1"]}),
        )
        .unwrap()
        .as_u64()
        .unwrap();
        let chk = dispatch_op(
            &mut st,
            "longform_source_pool_check",
            &json!({"handle": ph, "outputs": {"intro": "We reach 92.5% \\cite{k1}."}, "latex": true}),
        )
        .unwrap();
        assert_eq!(chk["unsourced"], json!([]));
        let dropped =
            dispatch_op(&mut st, "longform_source_pool_drop", &json!({"handle": ph})).unwrap();
        assert_eq!(dropped, true);
    }
}
