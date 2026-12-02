//! Pure-Rust `model_catalog` domain module (`mc_*` JSONL RPC operations).

mod aa;
mod auto_update;
mod creator_families;
mod creator_identity;
mod openrouter;
mod registration_research;
mod release_watch;
mod score_matching;

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "mc_creator_families",
    "mc_strip_region_display_tag",
    "mc_strip_creator_namespace",
    "mc_strip_provider_resource_prefix",
    "mc_strip_routing_decoration",
    "mc_has_regional_prefix",
    "mc_canonical_key",
    "mc_merge_keys",
    "mc_creator_family",
    "mc_brand_family",
    "mc_is_creator_row",
    "mc_normalize_name",
    "mc_match_model_index",
    "mc_aa_parse_dataset",
    "mc_aa_parse_page",
    "mc_aa_read_disk_cache",
    "mc_aa_write_disk_cache",
    "mc_aa_plan_dataset",
    "mc_aa_build_block",
    "mc_aa_cached_routing_scores",
    "mc_aa_build_routing_index",
    "mc_or_parse_dataset",
    "mc_or_read_disk_cache",
    "mc_or_write_disk_cache",
    "mc_or_plan_dataset",
    "mc_or_build_block",
    "mc_or_fill_document_list_pricing",
    "mc_rr_official_domains",
    "mc_rr_pending_supply_models",
    "mc_rr_classify_legacy_models",
    "mc_rr_select_candidates",
    "mc_rr_build_query",
    "mc_rr_filter_evidence",
    "mc_rr_extract_messages",
    "mc_rr_validate_candidate",
    "mc_rr_prepare_enriched_document",
    "mc_rw_release_candidates",
    "mc_rw_settle_state",
    "mc_rw_prepare_review",
    "mc_rw_apply_review",
    "mc_rw_baseline_identities",
    "mc_au_compute_budget",
    "mc_au_format_pricing_report",
    "mc_au_format_scores_report",
    "mc_au_format_catalog_report",
    "mc_au_format_phase_error",
    "mc_au_audit_fields",
];

fn array_field<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn string_vec_field(payload: &Value, key: &str) -> Vec<String> {
    array_field(payload, key)
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn str_field<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "mc_creator_families" => Ok(creator_families::tables_json()),

        "mc_strip_region_display_tag" => Ok(Value::String(
            payload
                .get("name")
                .and_then(Value::as_str)
                .map_or_else(String::new, creator_identity::strip_region_display_tag),
        )),
        "mc_strip_creator_namespace" => Ok(Value::String(
            payload
                .get("model_id")
                .and_then(Value::as_str)
                .map_or_else(String::new, creator_identity::strip_creator_namespace),
        )),
        "mc_strip_provider_resource_prefix" => Ok(Value::String(
            payload.get("model_id").and_then(Value::as_str).map_or_else(
                String::new,
                creator_identity::strip_provider_resource_prefix,
            ),
        )),
        "mc_strip_routing_decoration" => Ok(Value::String(
            payload
                .get("model_id")
                .and_then(Value::as_str)
                .map_or_else(String::new, creator_identity::strip_routing_decoration),
        )),
        "mc_has_regional_prefix" => Ok(Value::Bool(
            payload
                .get("model_id")
                .and_then(Value::as_str)
                .is_some_and(creator_identity::has_regional_prefix),
        )),
        "mc_canonical_key" => Ok(Value::String(
            payload
                .get("model_id")
                .and_then(Value::as_str)
                .map_or_else(String::new, creator_identity::canonical_key),
        )),
        "mc_merge_keys" => {
            let model_id = payload.get("model_id").and_then(Value::as_str);
            let display_name = payload.get("display_name").and_then(Value::as_str);
            Ok(json!(creator_identity::merge_keys(model_id, display_name)))
        }
        "mc_creator_family" => Ok(payload
            .get("model_id")
            .and_then(Value::as_str)
            .and_then(creator_identity::creator_family)
            .map_or(Value::Null, |f| Value::String(f.to_owned()))),
        "mc_brand_family" => Ok(payload
            .get("brand")
            .and_then(Value::as_str)
            .and_then(creator_identity::brand_family)
            .map_or(Value::Null, |f| Value::String(f.to_owned()))),
        "mc_is_creator_row" => {
            let provider_id = str_field(payload, "provider_id");
            let family = payload.get("family").and_then(Value::as_str);
            Ok(Value::Bool(creator_identity::is_creator_row(
                provider_id,
                family,
            )))
        }

        "mc_normalize_name" => Ok(Value::String(score_matching::normalize_name(
            payload.get("value"),
        ))),
        "mc_match_model_index" => {
            let model = payload.get("model").unwrap_or(&Value::Null);
            let rows = array_field(payload, "rows");
            Ok(
                score_matching::match_model_index(model, rows)
                    .map_or(Value::Null, |idx| json!(idx)),
            )
        }

        "mc_aa_parse_dataset" => {
            let raw = payload.get("payload").unwrap_or(&Value::Null);
            Ok(Value::Array(aa::parse_dataset(raw)?))
        }
        "mc_aa_parse_page" => {
            let raw = payload.get("payload").unwrap_or(&Value::Null);
            let page = payload.get("page").and_then(Value::as_i64).unwrap_or(1);
            aa::parse_page(raw, page)
        }
        "mc_aa_read_disk_cache" => Ok(aa::read_disk_cache(str_field(payload, "path"))),
        "mc_aa_write_disk_cache" => {
            let path = str_field(payload, "path");
            let dataset = payload.get("dataset").unwrap_or(&Value::Null);
            aa::write_disk_cache(path, dataset)
        }
        "mc_aa_plan_dataset" => {
            let memo = payload.get("memo").unwrap_or(&Value::Null);
            let disk = payload.get("disk").unwrap_or(&Value::Null);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ttl = payload
                .get("ttl_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(86400.0);
            let force = payload
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let allow_fetch = payload
                .get("allow_fetch")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(aa::plan_dataset(memo, disk, now, ttl, force, allow_fetch))
        }
        "mc_aa_build_block" => {
            let models = array_field(payload, "models");
            let dataset = payload.get("dataset").unwrap_or(&Value::Null);
            let key_source = payload.get("key_source").unwrap_or(&Value::Null);
            let key_hint = str_field(payload, "key_hint");
            Ok(aa::build_block(models, dataset, key_source, key_hint))
        }
        "mc_aa_cached_routing_scores" => {
            let models = array_field(payload, "models");
            let dataset = payload.get("dataset").unwrap_or(&Value::Null);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ttl = payload
                .get("ttl_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(86400.0);
            Ok(aa::cached_routing_scores(models, dataset, now, ttl))
        }
        "mc_aa_build_routing_index" => {
            let rows = array_field(payload, "rows");
            Ok(aa::build_routing_index(rows))
        }

        "mc_or_parse_dataset" => {
            let raw = payload.get("payload").unwrap_or(&Value::Null);
            Ok(Value::Array(openrouter::parse_dataset(raw)?))
        }
        "mc_or_read_disk_cache" => Ok(openrouter::read_disk_cache(str_field(payload, "path"))),
        "mc_or_write_disk_cache" => {
            let path = str_field(payload, "path");
            let models = array_field(payload, "models");
            let fetched_at = payload.get("fetched_at").unwrap_or(&Value::Null);
            openrouter::write_disk_cache(path, models, fetched_at)
        }
        "mc_or_plan_dataset" => {
            let memo = payload.get("memo").unwrap_or(&Value::Null);
            let disk = payload.get("disk").unwrap_or(&Value::Null);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ttl = payload
                .get("ttl_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(86400.0);
            let force = payload
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let allow_fetch = payload
                .get("allow_fetch")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(openrouter::plan_dataset(
                memo,
                disk,
                now,
                ttl,
                force,
                allow_fetch,
            ))
        }
        "mc_or_build_block" => {
            let models = array_field(payload, "models");
            let dataset = payload.get("dataset").unwrap_or(&Value::Null);
            let covered = string_vec_field(payload, "covered_creators");
            Ok(openrouter::build_block(models, dataset, &covered))
        }
        "mc_or_fill_document_list_pricing" => {
            let models = array_field(payload, "models");
            let fillable = payload.get("fillable").unwrap_or(&Value::Null);
            openrouter::fill_document_list_pricing(models, fillable)
        }

        "mc_rr_official_domains" => {
            let creators = array_field(payload, "creators");
            let templates = array_field(payload, "templates");
            let creator_id = str_field(payload, "creator_id");
            Ok(json!(registration_research::official_domains(
                creators, templates, creator_id
            )))
        }
        "mc_rr_pending_supply_models" => {
            let document = payload.get("document").unwrap_or(&Value::Null);
            let templates = array_field(payload, "templates");
            let provider_id = payload.get("provider_id").and_then(Value::as_str);
            Ok(Value::Array(registration_research::pending_supply_models(
                document,
                templates,
                provider_id,
            )))
        }
        "mc_rr_classify_legacy_models" => {
            let models = array_field(payload, "models");
            let offerings = array_field(payload, "offerings");
            let provider_id = payload.get("provider_id").and_then(Value::as_str);
            Ok(json!(registration_research::classify_legacy_models(
                models,
                offerings,
                provider_id
            )))
        }
        "mc_rr_select_candidates" => {
            let drafts = array_field(payload, "drafts");
            let pending = array_field(payload, "pending");
            let offerings = array_field(payload, "offerings");
            let provider_accesses = array_field(payload, "provider_accesses");
            let unresolved_ids = string_vec_field(payload, "unresolved_ids");
            let provider_id = payload.get("provider_id").and_then(Value::as_str);
            let tick = payload.get("tick").and_then(Value::as_i64).unwrap_or(0);
            Ok(Value::Array(registration_research::select_candidates(
                drafts,
                pending,
                offerings,
                provider_accesses,
                &unresolved_ids,
                provider_id,
                tick,
            )))
        }
        "mc_rr_build_query" => {
            let model_id = str_field(payload, "model_id");
            let domains = string_vec_field(payload, "domains");
            Ok(Value::String(registration_research::build_query(
                model_id, &domains,
            )))
        }
        "mc_rr_filter_evidence" => {
            let rows = payload.get("rows").unwrap_or(&Value::Null);
            let domains = string_vec_field(payload, "domains");
            Ok(Value::Array(registration_research::filter_evidence(
                rows, &domains,
            )))
        }
        "mc_rr_extract_messages" => {
            let model = payload.get("model").unwrap_or(&Value::Null);
            let evidence = payload.get("evidence").unwrap_or(&Value::Null);
            let taxonomy = payload.get("capability_taxonomy").unwrap_or(&Value::Null);
            registration_research::extract_messages(model, evidence, taxonomy)
        }
        "mc_rr_validate_candidate" => {
            let model = payload.get("model").unwrap_or(&Value::Null);
            let proposal = payload.get("proposal").unwrap_or(&Value::Null);
            let evidence = array_field(payload, "evidence");
            let missing_fields = string_vec_field(payload, "missing_fields");
            let today = str_field(payload, "today");
            let known_capabilities = string_vec_field(payload, "known_capabilities");
            let chat_faces = string_vec_field(payload, "chat_faces");
            registration_research::validate_candidate(
                model,
                proposal,
                evidence,
                &missing_fields,
                today,
                &known_capabilities,
                &chat_faces,
            )
        }
        "mc_rr_prepare_enriched_document" => {
            let authority_doc = payload.get("authority_doc").unwrap_or(&Value::Null);
            let current_doc = payload.get("current_doc").unwrap_or(&Value::Null);
            let model = payload.get("model").unwrap_or(&Value::Null);
            let enriched = payload.get("enriched").unwrap_or(&Value::Null);
            let pending_row = payload.get("pending_row").unwrap_or(&Value::Null);
            let first_domain = str_field(payload, "first_domain");
            Ok(registration_research::prepare_enriched_document(
                authority_doc,
                current_doc,
                model,
                enriched,
                pending_row,
                first_domain,
            ))
        }

        "mc_rw_release_candidates" => {
            let templates = array_field(payload, "templates");
            let withheld = array_field(payload, "withheld");
            Ok(release_watch::release_candidates(templates, withheld))
        }
        "mc_rw_settle_state" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            let feeds = payload.get("feeds").unwrap_or(&Value::Null);
            let candidates = array_field(payload, "candidates");
            let stamp = str_field(payload, "stamp");
            release_watch::settle_state(state, feeds, candidates, stamp)
        }
        "mc_rw_prepare_review" => {
            let identity = str_field(payload, "identity");
            let decision = str_field(payload, "decision");
            let reason = str_field(payload, "reason");
            let source_urls = array_field(payload, "source_urls");
            let candidates = array_field(payload, "candidates");
            let today = str_field(payload, "today");
            release_watch::prepare_review(
                identity,
                decision,
                reason,
                source_urls,
                candidates,
                today,
            )
        }
        "mc_rw_apply_review" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            let identity = str_field(payload, "identity");
            let review = payload.get("review").unwrap_or(&Value::Null);
            release_watch::apply_review(state, identity, review)
        }
        "mc_rw_baseline_identities" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            Ok(json!(release_watch::baseline_identities(state)?))
        }

        "mc_au_compute_budget" => {
            let max_runtime = payload
                .get("max_runtime")
                .and_then(Value::as_f64)
                .unwrap_or(auto_update::MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME as f64);
            let now_monotonic = payload
                .get("now_monotonic")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(auto_update::compute_budget(max_runtime, now_monotonic))
        }
        "mc_au_format_pricing_report" => {
            let block = payload.get("block").unwrap_or(&Value::Null);
            let applied = array_field(payload, "applied");
            Ok(auto_update::format_pricing_report(block, applied))
        }
        "mc_au_format_scores_report" => {
            let block = payload.get("block").unwrap_or(&Value::Null);
            let key_source = payload.get("key_source").unwrap_or(&Value::Null);
            Ok(auto_update::format_scores_report(block, key_source))
        }
        "mc_au_format_catalog_report" => {
            let catalog = payload.get("catalog").unwrap_or(&Value::Null);
            Ok(auto_update::format_catalog_report(catalog))
        }
        "mc_au_format_phase_error" => {
            Ok(auto_update::format_phase_error(str_field(payload, "error")))
        }
        "mc_au_audit_fields" => {
            let summary = payload.get("summary").unwrap_or(&Value::Null);
            Ok(auto_update::audit_fields(summary))
        }

        _ => Err(CoreUtilsError::value_error(format!(
            "unknown model_catalog op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn all_op_names_have_mc_prefix_and_dispatch() {
        let mut state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("mc_"), "op missing mc_ prefix: {op}");
        }
        let families = dispatch(&mut state, "mc_creator_families", &json!({})).expect("families");
        assert!(families["creator_providers"]["openai"].is_array());

        let fam = dispatch(
            &mut state,
            "mc_creator_family",
            &json!({"model_id": "global.anthropic.claude-opus-5"}),
        )
        .expect("creator_family");
        assert_eq!(fam, json!("anthropic"));

        let err = dispatch(&mut state, "mc_nonexistent", &json!({})).expect_err("unknown op");
        assert_eq!(err.error_type, "ValueError");
    }
}
