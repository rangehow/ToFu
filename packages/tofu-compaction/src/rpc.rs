//! Pure-Rust RPC dispatcher for `tofu-compaction-cli`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::{
    anchor, budget, budget_v2, builtin_steps, cache_economics, cache_evidence, common, continuity,
    evidence, handoff, history, layer2_helpers, manual, methods, orchestration_helpers, persist,
    pipeline_resume, prompt, reactive, receipt, routing_policy, skills, summary_cost,
    summary_evidence, summary_failure, summary_policy, tokens, wave2_admission_resume,
    wave2_budget, wave2_compact, wave2_steps_misc, wave2_summary_routing, VERSION,
};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub error_type: &'static str,
    pub message: String,
}

impl RpcError {
    pub fn value(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError",
            message: msg.into(),
        }
    }

    pub fn type_err(msg: impl Into<String>) -> Self {
        Self {
            error_type: "TypeError",
            message: msg.into(),
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert(
            "error_type".into(),
            Value::String(self.error_type.to_owned()),
        );
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

#[derive(Default)]
pub struct RpcState {
    pub usage_store: layer2_helpers::CompactionUsageStore,
    pub audio_cache: tokens::AudioTokenCache,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

fn as_slice<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn as_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn as_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn as_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn as_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn as_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn as_usize_vec(payload: &Value, key: &str) -> Vec<usize> {
    as_slice(payload, key)
        .iter()
        .filter_map(|v| v.as_u64().map(|n| n as usize))
        .collect()
}

fn as_string_set(payload: &Value, key: &str) -> HashSet<String> {
    as_slice(payload, key)
        .iter()
        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
        .collect()
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "version" | "health" => Ok(json!({
            "crate": "tofu-compaction",
            "version": VERSION,
            "pure_rust": true,
            "ok": true,
        })),

        // ── Cache evidence ──────────────────────────────────────────────
        "cache_evidence_current_read" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(Value::from(cache_evidence::current_cache_read(task)))
        }
        "cache_evidence_route_cold" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(Value::Bool(cache_evidence::current_route_cache_cold(task)))
        }
        "cache_evidence_warm_prefix" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(Value::from(cache_evidence::current_warm_prefix_tokens(
                task,
            )))
        }
        "cache_evidence_next_observation" => Ok(cache_evidence::next_cache_observation(
            payload.get("previous"),
            payload.get("task_id").unwrap_or(&Value::Null),
            payload.get("model").unwrap_or(&Value::Null),
            payload.get("provider_id").unwrap_or(&Value::Null),
            payload.get("cache_read"),
            payload.get("cache_write"),
        )),

        // ── Cache economics ─────────────────────────────────────────────
        "cache_econ_main_route" => {
            let (m, p) = cache_economics::main_route(payload.get("task").unwrap_or(&Value::Null));
            Ok(json!({"model": m, "provider_id": p}))
        }
        "cache_econ_sent_step" => Ok(cache_economics::sent_step_rewrite_economics(
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "tokens_after", 0),
            payload.get("rates"),
        )),
        "cache_econ_proactive" => Ok(cache_economics::proactive_cache_economics_full(
            payload.get("task").unwrap_or(&Value::Null),
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "candidate_tokens", 0),
            as_i64(payload, "rewrite_from_tokens", 0),
            payload.get("actual_summary_cost"),
            payload.get("summary_usage_tokens").and_then(Value::as_i64),
            payload.get("before_pricing"),
            payload.get("before_rates"),
            payload.get("after_pricing"),
            payload.get("after_rates"),
            payload.get("cache_read").and_then(Value::as_i64),
            payload.get("warm_prefix").and_then(Value::as_i64),
            payload.get("route_cold").and_then(Value::as_bool),
        )),
        "cache_econ_payback_policy" => {
            let (h, name) = cache_economics::proactive_payback_policy(
                as_f64(payload, "min_payback_rounds", 1.0),
                as_f64(payload, "horizon", 1.0),
            );
            Ok(json!({"horizon": h, "policy": name}))
        }

        // ── Skills ──────────────────────────────────────────────────────
        "skills_active_indices" => Ok(json!(skills::active_skill_message_indices(
            as_slice(payload, "messages"),
            payload.get("task"),
        ))),

        // ── Summary failure ─────────────────────────────────────────────
        "summary_failure_validate" => Ok(summary_failure::validate_summary_failure(
            payload.get("value").unwrap_or(&Value::Null),
        )
        .unwrap_or(Value::Null)),
        "summary_attempts_validate" => {
            Ok(Value::Array(summary_failure::validate_summary_attempts(
                payload.get("value").unwrap_or(&Value::Null),
            )))
        }
        "summary_failure_matches_attempts" => {
            Ok(Value::Bool(summary_failure::failure_matches_attempts(
                payload.get("failure").unwrap_or(&Value::Null),
                as_slice(payload, "attempts"),
            )))
        }
        "summary_failure_classify" => Ok(summary_failure::classify_summary_failure_facts(
            as_str(payload, "kind"),
            as_bool(payload, "provider_completed", false),
            payload.get("routing_kind").and_then(Value::as_str),
            payload.get("status_code").and_then(Value::as_i64),
            as_bool(payload, "is_gateway", false),
            as_bool(payload, "is_quota", false),
            as_bool(payload, "is_rate_limit_budget_exceeded", false),
            payload.get("attempts").and_then(Value::as_i64),
            payload.get("limit").and_then(Value::as_i64),
        )),

        // ── Receipt ─────────────────────────────────────────────────────
        "receipt_build" => Ok(receipt::build_compaction_receipt(payload)),
        "receipt_economics" => Ok(receipt::economics_details(
            payload.get("economics"),
            as_i64(payload, "normalized_cache_read", 0),
        )),
        "receipt_selection_details" => Ok(receipt::summary_selection_details(payload.get("value"))),
        "receipt_recent_files" => Ok(json!(receipt::recent_files(payload.get("values")))),

        // ── Summary evidence ────────────────────────────────────────────
        "summary_evidence_head_tail" => Ok(Value::String(summary_evidence::evidence_head_tail(
            as_str(payload, "text"),
            as_usize(payload, "limit", 1600),
        ))),
        "summary_evidence_preview" => Ok(Value::String(summary_evidence::preview_guarded(
            payload.get("value").unwrap_or(&Value::Null),
            as_usize(payload, "limit", 1600),
            as_usize(payload, "depth", 0),
        ))),
        "summary_evidence_parts" => {
            let parts = summary_evidence::summary_evidence_parts(as_slice(payload, "messages"));
            let mut map = Map::new();
            for (k, v) in parts {
                map.insert(k.to_string(), json!(v));
            }
            Ok(Value::Object(map))
        }

        // ── Evidence ledger ─────────────────────────────────────────────
        "evidence_projection_digest" => Ok(Value::String(evidence::projection_digest(
            payload.get("call").unwrap_or(&Value::Null),
            payload.get("message").unwrap_or(&Value::Null),
            payload.get("packet").unwrap_or(&Value::Null),
        ))),
        "evidence_retain_observation" => {
            let res = evidence::retain_compacted_observation(
                payload.get("message").unwrap_or(&Value::Null),
                payload.get("call").unwrap_or(&Value::Null),
                payload.get("original_content").unwrap_or(&Value::Null),
                payload.get("task"),
                as_str(payload, "owner_key"),
            );
            match res {
                Some((content, packet)) => Ok(json!({
                    "retained": true,
                    "content": content,
                    "packet": packet,
                })),
                None => Ok(json!({"retained": false})),
            }
        }
        "evidence_read_observation" => {
            let res = evidence::read_compacted_observation(
                payload.get("message").unwrap_or(&Value::Null),
                payload.get("call").unwrap_or(&Value::Null),
                as_str(payload, "owner_key"),
            )
            .map_err(RpcError::value)?;
            Ok(res.unwrap_or(Value::Null))
        }
        "evidence_build_ledger" => evidence::build_evidence_ledger(
            as_slice(payload, "messages"),
            payload.get("task"),
            as_str(payload, "owner_key"),
        )
        .map_err(RpcError::value),
        "evidence_format_ledger" => Ok(Value::String(evidence::format_evidence_ledger(
            payload.get("ledger").unwrap_or(&Value::Null),
        ))),
        "evidence_bound_ledger" => Ok(evidence::bound_evidence_ledger(
            payload.get("ledger").unwrap_or(&Value::Null),
            as_i64(payload, "max_chars", 1000),
        )),
        "evidence_retention" => {
            let (ret, lost) = evidence::evidence_retention(
                as_str(payload, "summary"),
                payload.get("ledger").unwrap_or(&Value::Null),
            );
            Ok(json!({"retained": ret, "lost": lost}))
        }

        // ── Handoff ─────────────────────────────────────────────────────
        "handoff_is_handoff" => Ok(Value::Bool(handoff::is_compaction_handoff(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "handoff_make" => handoff::make_compaction_handoff(
            as_str(payload, "summary"),
            as_str(payload, "phase"),
            payload.get("coverage").and_then(Value::as_object),
            as_str(payload, "scheduled_request_id"),
            as_str(payload, "continuity_digest"),
        )
        .map_err(RpcError::value),
        "handoff_scheduled_request_ids" => Ok(json!(handoff::handoff_scheduled_request_ids(
            as_slice(payload, "messages"),
        ))),
        "handoff_legacy_positions" => {
            let mut pos: Vec<usize> =
                handoff::legacy_compaction_message_positions(as_slice(payload, "messages"))
                    .into_iter()
                    .collect();
            pos.sort_unstable();
            Ok(json!(pos))
        }
        "handoff_latest_continuation_indices" => Ok(json!(
            handoff::latest_continuation_message_indices(as_slice(payload, "messages"))
        )),
        "handoff_phase" => Ok(Value::String(
            handoff::compaction_phase(as_slice(payload, "messages")).to_owned(),
        )),
        "handoff_has_open_tool_batch" => Ok(Value::Bool(handoff::has_open_tool_batch(as_slice(
            payload, "messages",
        )))),
        "handoff_insert_index" => Ok(Value::from(handoff::insert_compaction_handoff_index(
            as_slice(payload, "messages"),
            payload.get("handoff").unwrap_or(&Value::Null),
        ))),
        "handoff_finalize_order_index" => Ok(handoff::finalize_handoff_order_move_index(as_slice(
            payload, "messages",
        ))
        .map(Value::from)
        .unwrap_or(Value::Null)),

        // ── History ─────────────────────────────────────────────────────
        "history_user_text" => Ok(Value::String(common::user_text(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "history_entries" => Ok(Value::Array(history::history_entries(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "history_make_carrier" => Ok(history::make_history_carrier(
            as_slice(payload, "entries"),
            as_bool(payload, "include_guidance", true),
        )
        .unwrap_or(Value::Null)),
        "history_replace_blocks" => {
            let mut repls: HashMap<usize, Value> = HashMap::new();
            if let Some(obj) = payload.get("replacements").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Ok(idx) = k.parse::<usize>() {
                        repls.insert(idx, v.clone());
                    }
                }
            }
            Ok(history::replace_history_blocks(
                payload.get("message").unwrap_or(&Value::Null),
                &repls,
            )
            .map(Value::Array)
            .unwrap_or(Value::Null))
        }
        "history_coalesce" => Ok(Value::Array(history::coalesce_history_carriers(as_slice(
            payload, "messages",
        )))),
        "history_coalesce_plan" => Ok(Value::Array(history::coalesce_history_plan(as_slice(
            payload, "messages",
        )))),
        "history_collect" => Ok(Value::Array(history::collect_history_entries(
            as_slice(payload, "messages"),
            payload
                .get("opening_index")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            as_i64(payload, "budget_tokens", 4096),
            as_i64(payload, "max_messages", 8),
        ))),

        // ── Continuity ──────────────────────────────────────────────────
        "continuity_encode" => Ok(Value::String(continuity::encode_state(
            payload.get("state").unwrap_or(&Value::Null),
        ))),
        "continuity_digest" => Ok(Value::String(continuity::state_digest(
            payload.get("state").unwrap_or(&Value::Null),
        ))),
        "continuity_read" => {
            let res = continuity::read_continuity(
                as_slice(payload, "messages"),
                as_str(payload, "owner_key"),
            )
            .map_err(RpcError::value)?;
            Ok(res.unwrap_or(Value::Null))
        }
        "continuity_narrative_without" => continuity::narrative_without_continuity(
            payload.get("message").unwrap_or(&Value::Null),
            as_str(payload, "content"),
        )
        .map(Value::String)
        .map_err(RpcError::value),
        "continuity_build" => continuity::build_continuity(
            as_slice(payload, "messages"),
            payload
                .get("reconstructed_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            payload.get("task"),
            as_str(payload, "owner_key"),
        )
        .map_err(RpcError::value),
        "continuity_fold" => Ok(continuity::fold_continuity(
            payload.get("state").unwrap_or(&Value::Null),
            &as_string_set(payload, "folded"),
        )),
        "continuity_digest_from_text" => {
            continuity::continuity_digest_from_text(as_str(payload, "content"))
                .map(Value::String)
                .map_err(RpcError::value)
        }
        "continuity_render" => Ok(Value::String(continuity::render_continuity(
            payload.get("state").unwrap_or(&Value::Null),
        ))),
        "continuity_render_folded" => Ok(Value::String(continuity::render_folded_observations(
            as_slice(payload, "rows"),
        ))),
        "continuity_attach" => {
            let (text, digest) = continuity::attach_continuity(
                as_str(payload, "narrative"),
                as_slice(payload, "messages"),
                payload
                    .get("reconstructed_rounds")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
                payload.get("task"),
                as_str(payload, "owner_key"),
                &as_string_set(payload, "folded"),
            )
            .map_err(RpcError::value)?;
            Ok(json!({"text": text, "digest": digest}))
        }
        "continuity_observations_to_fold_by_tokens" => {
            Ok(json!(continuity::observations_to_fold_by_tokens(
                payload.get("state").unwrap_or(&Value::Null),
                as_usize(payload, "allowance", 0),
            )))
        }

        // ── Tokens ──────────────────────────────────────────────────────
        "tokens_cheap_estimate_text" => Ok(Value::from(common::cheap_estimate_text(as_str(
            payload, "text",
        )))),
        "tokens_estimate_msg" => Ok(Value::from(common::estimate_msg_tokens(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "tokens_estimate_total" => Ok(Value::from(common::estimate_total_tokens(as_slice(
            payload, "messages",
        )))),
        "tokens_estimate_msg_for_model" => Ok(Value::from(tokens::estimate_msg_tokens_for_model(
            payload.get("message").unwrap_or(&Value::Null),
            as_bool(payload, "is_claude", false),
        ))),
        "tokens_image_block" => Ok(Value::from(common::image_block_tokens(
            payload.get("block").unwrap_or(&Value::Null),
        ))),
        "tokens_data_url_image_size" => match tokens::data_url_image_size(as_str(payload, "url")) {
            Some((w, h)) => Ok(json!([w, h])),
            None => Ok(Value::Null),
        },
        "tokens_claude_image" => {
            match tokens::claude_image_tokens(
                payload.get("block").unwrap_or(&Value::Null),
                as_bool(payload, "is_claude", false),
            ) {
                Some(n) => Ok(Value::from(n)),
                None => Ok(Value::Null),
            }
        }
        "tokens_parse_overflow" => {
            let (req, smax) = tokens::parse_context_overflow(as_str(payload, "error_text"));
            Ok(json!({"requested": req, "statedMax": smax}))
        }
        "tokens_human_size" => Ok(Value::String(common::human_size(as_i64(
            payload,
            "byte_count",
            0,
        )))),
        "tokens_usable_context" => Ok(Value::from(tokens::usable_context(
            as_i64(payload, "context_limit", tokens::DEFAULT_CONTEXT_LIMIT),
            as_i64(payload, "output_reserve", tokens::OUTPUT_RESERVE),
            as_i64(payload, "compaction_reserve", tokens::COMPACTION_RESERVE),
        ))),
        "tokens_build_policy" => Ok(tokens::build_context_policy(
            as_i64(payload, "default_limit", tokens::DEFAULT_CONTEXT_LIMIT),
            as_i64(payload, "output_reserve", tokens::OUTPUT_RESERVE),
            as_i64(payload, "compaction_reserve", tokens::COMPACTION_RESERVE),
            as_f64(
                payload,
                "summary_trigger_ratio",
                tokens::SUMMARY_TRIGGER_RATIO,
            ),
        )),
        "tokens_cadence_update" => {
            match tokens::compute_compaction_cadence_update(
                payload.get("previous_last_round"),
                payload.get("existing_gaps"),
                payload.get("current_round"),
            ) {
                Some((gap, new_last, new_gaps)) => Ok(json!({
                    "valid": true,
                    "gap": gap,
                    "newLastRound": new_last,
                    "newGaps": new_gaps,
                })),
                None => Ok(json!({"valid": false})),
            }
        }
        "tokens_cadence_horizon" => Ok(json!(tokens::observed_compaction_cadence_payback_horizon(
            payload.get("raw_gaps"),
            payload.get("previous_last_round"),
            payload.get("current_round"),
            payload.get("remaining_api_rounds"),
            as_f64(
                payload,
                "min_payback_rounds",
                tokens::AUTO_COMPACT_MIN_PAYBACK_ROUNDS
            ),
        ))),
        "tokens_trigger_threshold" => {
            let (eff, win, ws) = tokens::compaction_trigger_threshold(
                as_i64(payload, "context_limit", tokens::DEFAULT_CONTEXT_LIMIT),
                as_i64(payload, "output_reserve", tokens::OUTPUT_RESERVE),
                as_i64(payload, "compaction_reserve", tokens::COMPACTION_RESERVE),
                as_f64(
                    payload,
                    "summary_trigger_ratio",
                    tokens::SUMMARY_TRIGGER_RATIO,
                ),
                as_i64(payload, "coordinator_working_set", 0),
                as_i64(payload, "pricing_tier_ceiling", 0),
            );
            Ok(json!({"effective": eff, "windowSafety": win, "workingSet": ws}))
        }

        // ── Summary cost ────────────────────────────────────────────────
        "summary_cost_verified_rates" => summary_cost::verified_rates(
            payload.get("pricing").unwrap_or(&Value::Null),
            payload.get("usd_to_cny"),
        )
        .map_err(RpcError::value),
        "summary_cost_validate_raw_pricing" => {
            summary_cost::validate_raw_pricing(
                payload.get("raw").unwrap_or(&Value::Null),
                as_i64(payload, "prompt_tokens", 0),
            )
            .map_err(RpcError::value)?;
            Ok(Value::Bool(true))
        }
        "summary_cost_validate_recorded" => Ok(summary_cost::validate_recorded_cost(
            payload.get("cost").unwrap_or(&Value::Null),
            as_str(payload, "model"),
            as_str(payload, "provider"),
            as_i64(payload, "expected_prompt_tokens", 0),
            as_i64(payload, "expected_1h_tokens", 0),
        )),
        "summary_cost_aggregate" => Ok(summary_cost::aggregate_summary_cost_calls(as_slice(
            payload, "calls",
        ))),

        // ── Layer 2 prompt ──────────────────────────────────────────────
        "prompt_system_prompt" => Ok(Value::String(prompt::summary_system_prompt(as_bool(
            payload,
            "is_coordinator",
            false,
        )))),
        "prompt_receipt_body" => Ok(Value::String(prompt::receipt_body_from_text(as_str(
            payload, "content",
        )))),
        "prompt_extract_prior_receipt" => {
            prompt::extract_prior_receipt(as_slice(payload, "messages"))
                .map(Value::String)
                .map_err(RpcError::value)
        }
        "prompt_extract_latest_assistant" => Ok(Value::String(
            prompt::extract_latest_assistant_conclusions(as_slice(payload, "messages")),
        )),
        "prompt_build_user_content" => Ok(Value::String(prompt::build_summary_user_content(
            as_str(payload, "anchor_text"),
            as_str(payload, "latest_user_message"),
            as_str(payload, "formatted_history"),
            as_str(payload, "formatted_ledger"),
            as_str(payload, "prior_receipt"),
            as_str(payload, "latest_assistant_conclusions"),
        ))),
        "prompt_extract_objective" => Ok(Value::String(prompt::extract_summary_objective(as_str(
            payload,
            "summary_text",
        )))),
        "prompt_ensure_objective" => Ok(Value::String(prompt::ensure_summary_objective(as_str(
            payload,
            "summary_text",
        )))),
        "prompt_format_messages" => {
            let budget = payload
                .get("char_budget")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let (formatted, full_chars, rendered_chars) =
                prompt::format_messages_for_summary(as_slice(payload, "messages"), budget);
            Ok(json!({
                "formatted": formatted,
                "fullChars": full_chars,
                "renderedChars": rendered_chars,
            }))
        }
        "prompt_elide_to_budget" => {
            let parts: Vec<(String, String)> = as_slice(payload, "parts")
                .iter()
                .filter_map(|item| {
                    let arr = item.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect();
            Ok(Value::String(prompt::elide_to_budget(
                &parts,
                as_usize(payload, "char_budget", 0),
            )))
        }
        "prompt_input_token_capacity" => Ok(Value::from(prompt::summary_input_token_capacity(
            as_i64(payload, "usable", 96_000),
        ))),
        "prompt_input_char_budget" => Ok(Value::from(prompt::summary_input_char_budget(
            as_i64(payload, "cap", 64_000),
            as_i64(payload, "input_token_budget", 64_000),
        ))),

        // ── Layer 2 anchor ──────────────────────────────────────────────
        "anchor_objective_index" => Ok(anchor::objective_anchor_index(as_slice(
            payload, "messages",
        ))
        .map(Value::from)
        .unwrap_or(Value::Null)),
        "anchor_current_query" => Ok(Value::String(anchor::extract_current_query(as_slice(
            payload, "messages",
        )))),
        "anchor_objective_text" => Ok(Value::String(anchor::extract_objective_anchor_text(
            as_slice(payload, "messages"),
        ))),
        "anchor_collect_user_verbatim" => Ok(json!(anchor::collect_user_verbatim(
            as_slice(payload, "old_messages"),
            as_i64(payload, "budget_tokens", 4096),
            as_i64(payload, "max_messages", 8),
        ))),
        "anchor_find_turn_boundary" => {
            let budget = payload.get("budget_tokens").and_then(Value::as_f64);
            Ok(Value::from(anchor::find_turn_boundary(
                as_slice(payload, "messages"),
                budget,
                as_usize(payload, "max_turns", anchor::MAX_PRESERVE_TURNS),
            )))
        }
        "anchor_split_cold_counts" => {
            let budget = payload.get("hot_budget_tokens").and_then(Value::as_i64);
            let costs_vec: Option<Vec<i64>> = payload
                .get("round_costs")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_i64().unwrap_or(0)).collect());
            let (cold, hot) = anchor::split_cold_rounds_counts(
                as_usize(payload, "round_count", 0),
                as_usize(payload, "hot_rounds", anchor::INTRA_TURN_HOT_ROUNDS),
                budget,
                as_i64(payload, "base_tokens", 0),
                costs_vec.as_deref(),
            );
            Ok(json!({"coldCount": cold, "hotCount": hot}))
        }
        "anchor_apiform_tool_rounds" => {
            let spans: Vec<Value> = handoff::apiform_tool_rounds(as_slice(payload, "messages"))
                .into_iter()
                .map(|(s, e)| json!([s, e]))
                .collect();
            Ok(Value::Array(spans))
        }
        "anchor_fold_recent_intra_turn" => {
            let (kept, cold) = anchor::fold_recent_intra_turn_indices(
                as_slice(payload, "recent_messages"),
                as_usize(payload, "hot_rounds", anchor::INTRA_TURN_HOT_ROUNDS),
                payload.get("hot_budget_tokens").and_then(Value::as_i64),
            );
            Ok(json!({"keptIndices": kept, "coldIndices": cold}))
        }
        "anchor_plan_cross_turn_tail" => {
            let (boundary, recent, cold) = anchor::plan_cross_turn_tail_indices(
                as_slice(payload, "messages"),
                as_i64(payload, "budget_tokens", 1),
                as_usize(payload, "max_turns", anchor::MAX_PRESERVE_TURNS),
            );
            Ok(json!({
                "boundary": boundary,
                "recentIndices": recent,
                "coldIndices": cold,
            }))
        }
        "anchor_coerce_spec_list" => Ok(Value::Array(anchor::coerce_spec_list(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "anchor_normalise_recent_path" => Ok(Value::String(anchor::normalise_recent_file_path(
            payload.get("value").unwrap_or(&Value::Null),
            as_str(payload, "persist_dir_base"),
        ))),
        "anchor_successful_file_calls" => {
            let mut pos: Vec<Value> =
                anchor::successful_file_tool_call_positions(as_slice(payload, "messages"))
                    .into_iter()
                    .map(|(a, c)| json!([a, c]))
                    .collect();
            pos.sort_by_key(|a| a.to_string());
            Ok(Value::Array(pos))
        }
        "anchor_extract_recent_files" => Ok(json!(anchor::extract_recently_accessed_files(
            as_slice(payload, "messages"),
            as_i64(payload, "max_files", 8),
            as_str(payload, "persist_dir_base"),
        ))),

        // ── Builtin L1 steps ────────────────────────────────────────────
        "step_canonical_recovery_note" => Ok(builtin_steps::canonical_recovery_note(
            payload.get("task"),
            payload.get("message").unwrap_or(&Value::Null),
            as_bool(payload, "artifact_reader_callable", false),
        )
        .map(Value::String)
        .unwrap_or(Value::Null)),
        "step_image_recovery_note" => Ok(Value::String(builtin_steps::image_recovery_note(
            payload.get("message").unwrap_or(&Value::Null),
            as_usize(payload, "limit", 4),
        ))),
        "step_plan_strip_thinking" => Ok(builtin_steps::plan_strip_thinking_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "thinking_hot_tail", 20),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
            as_bool(payload, "dry_run", false),
        )),
        "step_find_paired_assistant" => Ok(builtin_steps::find_paired_assistant(
            as_slice(payload, "messages"),
            as_usize(payload, "tool_idx", 0),
        )
        .map(Value::from)
        .unwrap_or(Value::Null)),
        "step_newest_tool_batch" => {
            let mut out: Vec<usize> = builtin_steps::newest_tool_batch_indices(
                as_slice(payload, "messages"),
                &as_usize_vec(payload, "tool_indices"),
            )
            .into_iter()
            .collect();
            out.sort_unstable();
            Ok(json!(out))
        }
        "step_is_compacted_tool_content" => {
            Ok(Value::Bool(builtin_steps::is_compacted_tool_content(
                payload.get("content").unwrap_or(&Value::Null),
            )))
        }
        "step_call_identities" => {
            let map = builtin_steps::call_identities(as_slice(payload, "messages"));
            let mut out = Map::new();
            for (k, (name, args)) in map {
                out.insert(k, json!([name, args]));
            }
            Ok(Value::Object(out))
        }
        "step_refetched_tool_results" => {
            let mut out: Vec<usize> = builtin_steps::refetched_tool_result_indices(
                as_slice(payload, "messages"),
                &as_usize_vec(payload, "tool_indices"),
            )
            .into_iter()
            .collect();
            out.sort_unstable();
            Ok(json!(out))
        }
        "step_hot_tool_results" => {
            let mut out: Vec<usize> = builtin_steps::hot_tool_result_indices(
                as_slice(payload, "messages"),
                &as_usize_vec(payload, "tool_indices"),
                as_usize(payload, "count_limit", 40),
                as_usize(payload, "token_limit", 48_000),
                as_bool(payload, "keep_refetched_results", false),
            )
            .into_iter()
            .collect();
            out.sort_unstable();
            Ok(json!(out))
        }
        "step_plan_compact_tool_results" => Ok(builtin_steps::plan_compact_tool_results_with_log(
            as_slice(payload, "messages"),
            payload.get("task"),
            as_str(payload, "owner_key"),
            as_usize(payload, "micro_hot_tail", 40),
            as_usize(payload, "micro_hot_tail_tokens", 48_000),
            as_usize(payload, "micro_compact_threshold", 2000),
            as_usize(payload, "image_tokens_default", 800),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_bool(payload, "keep_refetched_results", false),
            as_bool(payload, "artifact_reader_callable", false),
            as_bool(payload, "evidence_ledger_enabled", false),
            as_bool(payload, "dry_run", false),
            as_str(payload, "conv_id"),
        )),
        "step_plan_strip_cold_images" => Ok(builtin_steps::plan_strip_cold_images_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "image_tokens_default", 800),
            as_bool(payload, "is_claude_model", false),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
            as_bool(payload, "dry_run", false),
        )),
        "step_plan_compact_cold_assistant" => {
            Ok(builtin_steps::plan_compact_cold_assistant_with_log(
                as_slice(payload, "messages"),
                as_str(payload, "conv_id"),
                as_bool(payload, "dry_run", false),
            ))
        }
        "step_plan_fold_paired_interstitial" => {
            Ok(builtin_steps::plan_fold_paired_interstitial_with_log(
                as_slice(payload, "messages"),
                &as_usize_vec(payload, "paired_indices"),
                as_str(payload, "conv_id"),
                as_bool(payload, "dry_run", false),
            ))
        }

        // ── Methods, Faithful Methods & MessageEditor ───────────────────
        "methods_estimate_msg_chars" => Ok(Value::from(methods::estimate_msg_chars(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "methods_compute_turns" => {
            let turns: Vec<Value> = methods::compute_turns(as_slice(payload, "messages"))
                .into_iter()
                .map(|(s, e)| json!([s, e]))
                .collect();
            Ok(Value::Array(turns))
        }
        "methods_evictable_turns" => {
            let turns: Vec<Value> = methods::compute_evictable_turns(
                as_slice(payload, "messages"),
                as_usize(payload, "cache_prefix_count", 0),
                as_bool(payload, "ignore_cache_prefix", false),
            )
            .into_iter()
            .map(|(s, e)| json!([s, e]))
            .collect();
            Ok(Value::Array(turns))
        }
        "methods_plan_drop_turns" => {
            let req: Vec<(usize, usize)> = as_slice(payload, "turns")
                .iter()
                .filter_map(|t| {
                    let a = t.as_array()?;
                    Some((a.first()?.as_u64()? as usize, a.get(1)?.as_u64()? as usize))
                })
                .collect();
            Ok(methods::plan_drop_turns_with_log(
                as_slice(payload, "messages"),
                &req,
                as_usize(payload, "cache_prefix_count", 0),
                as_bool(payload, "ignore_cache_prefix", false),
                as_str(payload, "conv_id"),
            ))
        }
        "methods_content_str" => Ok(methods::content_str(
            payload.get("message").unwrap_or(&Value::Null),
        )
        .map(Value::String)
        .unwrap_or(Value::Null)),
        "methods_already_compacted" => Ok(Value::Bool(methods::already_compacted(as_str(
            payload, "text",
        )))),
        "methods_plan_prune_hysteresis" => Ok(methods::plan_prune_with_hysteresis_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "protect_tokens", 12_000),
            as_usize(payload, "minimum_tokens", 4_000),
            as_usize(payload, "micro_compact_threshold", 2000),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
        )),
        "methods_paths_in_read_result" => Ok(json!(methods::paths_in_read_result(as_str(
            payload, "text",
        )))),
        "methods_plan_latest_state_dedup" => Ok(methods::plan_latest_state_dedup_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "micro_hot_tail", 40),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
        )),
        "methods_fold_fact" => Ok(methods::fold_fact(
            as_str(payload, "tool_name"),
            as_str(payload, "text"),
        )
        .map(Value::String)
        .unwrap_or(Value::Null)),
        "methods_plan_fold_observations" => Ok(methods::plan_fold_observations_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "micro_hot_tail", 40),
            as_usize(payload, "micro_compact_threshold", 2000),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
        )),
        "methods_plan_adaptive_hot_tail" => Ok(methods::plan_adaptive_hot_tail_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "budget", 24_000),
            as_usize(payload, "micro_compact_threshold", 2000),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
        )),
        "methods_select_superseded_turns" => {
            let out: Vec<Value> = methods::select_superseded_turns(
                as_slice(payload, "messages"),
                as_usize(payload, "cache_prefix_count", 0),
                as_bool(payload, "ignore_cache_prefix", false),
            )
            .into_iter()
            .map(|(s, e)| json!([s, e]))
            .collect();
            Ok(Value::Array(out))
        }
        "methods_select_middle_turns" => Ok(methods::select_middle_turns(
            as_slice(payload, "messages"),
            as_usize(payload, "keep_recent_tokens", 0),
            as_usize(payload, "protect_first_n", 1),
            as_usize(payload, "protect_last_n", 0),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
        )),
        "methods_hermes_tool_stub" => Ok(Value::String(methods::hermes_tool_stub(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "methods_plan_prune_hermes" => Ok(methods::plan_prune_hermes_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "protect_tokens", 20_000),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
        )),
        "methods_plan_prune_opencode" => Ok(methods::plan_prune_opencode_with_log(
            as_slice(payload, "messages"),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
            as_str(payload, "conv_id"),
        )),

        // ── Reactive helpers ────────────────────────────────────────────
        "reactive_estimate_wire_bytes" => Ok(Value::from(reactive::estimate_wire_bytes(as_slice(
            payload, "messages",
        )))),
        "reactive_plan_strip_images" => Ok(reactive::plan_strip_images_aggressive(
            as_slice(payload, "messages"),
            as_usize(payload, "keep_tail", 2),
        )),
        "reactive_plan_truncate_largest" => Ok(reactive::plan_truncate_largest_message(
            as_slice(payload, "messages"),
            as_usize(payload, "ceiling_chars", 0),
        )),
        "reactive_round_block_end" => Ok(Value::from(reactive::round_block_end(
            as_slice(payload, "messages"),
            as_usize(payload, "start", 0),
        ))),
        "reactive_strip_leading_orphans" => {
            let (kept, removed) = reactive::strip_leading_orphan_tools_indices(
                as_slice(payload, "messages"),
                as_usize(payload, "system_end", 0),
            );
            Ok(json!({"keptIndices": kept, "removed": removed}))
        }
        "reactive_plan_head_truncate" => {
            let req_ids = payload
                .get("required_block_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect::<HashSet<String>>()
                });
            Ok(reactive::plan_head_truncate_once_full(
                as_slice(payload, "messages"),
                &as_usize_vec(payload, "required_composer_indices"),
                req_ids.as_ref(),
                payload.get("byte_target").and_then(Value::as_i64),
                payload.get("reported_token_count").and_then(Value::as_i64),
                payload.get("token_target").and_then(Value::as_i64),
                as_i64(payload, "context_limit", tokens::DEFAULT_CONTEXT_LIMIT),
                as_str(payload, "conv_id"),
            ))
        }

        // ── Persist helpers & splitters ─────────────────────────────────
        "persist_short_id" => Ok(Value::String(persist::short_id(as_str(
            payload,
            "tool_use_id",
        )))),
        "persist_first_meaningful_line" => Ok(Value::String(persist::first_meaningful_line(
            as_str(payload, "content"),
        ))),
        "persist_sanitize_filename" => Ok(Value::String(persist::sanitize_filename(
            as_str(payload, "s"),
            as_usize(payload, "max_len", 60),
        ))),
        "persist_truncate_head_tail" => Ok(Value::String(persist::truncate_head_tail(
            as_str(payload, "content"),
            as_usize(payload, "max_chars", 60_000),
        ))),
        "persist_plan_web_search" => Ok(persist::plan_web_search_split(
            as_str(payload, "content"),
            as_str(payload, "persist_dir"),
            as_str(payload, "safe_id"),
            as_bool(payload, "relocate_vert", true),
        )
        .unwrap_or(Value::Null)),
        "persist_plan_search_files" => Ok(persist::plan_search_files_split(
            as_str(payload, "content"),
            as_str(payload, "persist_dir"),
            as_str(payload, "safe_id"),
        )
        .unwrap_or(Value::Null)),
        "persist_plan_find_files" => Ok(persist::plan_find_files_split(
            as_str(payload, "content"),
            as_str(payload, "persist_dir"),
            as_str(payload, "safe_id"),
        )
        .unwrap_or(Value::Null)),
        "persist_plan_fetch_url" => Ok(persist::plan_fetch_url_split(
            as_str(payload, "content"),
            as_str(payload, "persist_dir"),
            as_str(payload, "safe_id"),
        )
        .unwrap_or(Value::Null)),
        "persist_web_search_preview" => Ok(Value::String(persist::generate_web_search_preview(
            as_str(payload, "content"),
            as_usize(payload, "preview_chars", persist::PERSIST_PREVIEW_CHARS),
        ))),
        "persist_format_single" => Ok(Value::String(persist::format_single_persist_result(
            as_str(payload, "content"),
            as_str(payload, "filepath"),
            as_usize(payload, "preview_chars", persist::PERSIST_PREVIEW_CHARS),
        ))),

        // ── Budget ──────────────────────────────────────────────────────
        "budget_looks_opaque" => Ok(Value::Bool(budget::looks_like_opaque_blob(as_str(
            payload, "content",
        )))),
        "budget_clamp_text" => Ok(budget::clamp_tool_result_text(
            as_str(payload, "tool_name"),
            as_str(payload, "content"),
            as_usize(payload, "ceiling", 800_000),
        )),
        "budget_candidate_items" => Ok(budget::candidate_items(as_str(payload, "content"))),
        "budget_normalized_policy" => Ok(Value::String(
            budget::normalized_recovery_policy(payload.get("value")).to_owned(),
        )),
        "budget_policy_token_limit" => {
            let policy = as_str(payload, "recovery_policy");
            let limit = if policy == "source" {
                payload
                    .get("source_limit")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| budget::result_policy_token_limit(policy))
            } else {
                payload
                    .get("tool_limit")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| budget::result_policy_token_limit(policy))
            };
            Ok(Value::from(limit))
        }
        "budget_bounded_source_args" => Ok(budget::bounded_source_arguments(
            as_str(payload, "tool_name"),
            payload.get("tool_arguments"),
        )),
        "budget_allocate_round" => {
            let mut demands = HashMap::new();
            let mut minimums = HashMap::new();
            if let Some(dobj) = payload.get("demands").and_then(Value::as_object) {
                for (k, v) in dobj {
                    demands.insert(k.clone(), v.as_i64().unwrap_or(0));
                }
            }
            if let Some(mobj) = payload.get("minimums").and_then(Value::as_object) {
                for (k, v) in mobj {
                    minimums.insert(k.clone(), v.as_i64().unwrap_or(0));
                }
            }
            let alloc = budget::allocate_round_allowances(
                &demands,
                &minimums,
                as_i64(payload, "limit", budget::ROUND_TOOL_RESULT_V2_MAX_TOKENS),
            );
            Ok(json!(alloc))
        }
        "budget_replay_ref_note" => Ok(Value::String(budget::replay_ref_note(
            payload.get("sources"),
            as_usize(payload, "limit", 4),
        ))),
        "budget_mark_empty" => Ok(Value::String(budget::mark_empty_result(
            as_str(payload, "tool_name"),
            as_str(payload, "content"),
        ))),
        "budget_file_read_items" => Ok(Value::Array(budget::build_file_read_visible_items(
            as_slice(payload, "source_items"),
            as_usize(payload, "preview_cap", 0),
            as_usize(payload, "path_limit", 384),
            as_bool(payload, "include_details", true),
        ))),
        "budget_file_read_summary" => Ok(Value::String(budget::build_file_read_summary(
            as_usize(payload, "count", 0),
            as_bool(payload, "failed_execution", false),
            as_str(payload, "recovery_policy"),
            as_bool(payload, "artifact_reader", true),
            as_bool(payload, "unavailable", false),
        ))),
        "budget_strip_recovery_marker" => Ok(Value::String(budget::strip_recovery_marker(as_str(
            payload, "summary",
        )))),
        "budget_canonical_view_facts" => Ok(budget::canonical_view_facts(
            payload.get("value").unwrap_or(&Value::Null),
            as_str(payload, "result_id"),
            as_str(payload, "execution_status"),
            as_str(payload, "source_coverage"),
            as_str(payload, "canonical_retention_coverage"),
        )),

        // ── Manual compaction ───────────────────────────────────────────
        "manual_system_end" => Ok(Value::from(manual::system_end(as_slice(
            payload,
            "raw_messages",
        )))),
        "manual_complete_raw_round" => Ok(Value::Bool(manual::complete_raw_round(
            payload.get("round_value").unwrap_or(&Value::Null),
        ))),
        "manual_turn_boundary_from_costs" => {
            let costs: Vec<i64> = as_slice(payload, "turn_costs")
                .iter()
                .map(|v| v.as_i64().unwrap_or(0))
                .collect();
            Ok(Value::from(manual::raw_turn_boundary_from_costs(
                &as_usize_vec(payload, "user_indices"),
                &costs,
                as_usize(payload, "total_len", 0),
                as_i64(payload, "budget_tokens", 1),
                as_usize(payload, "max_turns", anchor::MAX_PRESERVE_TURNS),
            )))
        }
        "manual_prepare_global_hot_rounds" => Ok(manual::prepare_global_hot_rounds(as_slice(
            payload,
            "raw_messages",
        ))),
        "manual_collect_reserve_folds" => {
            let selected: HashSet<(usize, usize)> = as_slice(payload, "selected_hot")
                .iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    Some((a.first()?.as_u64()? as usize, a.get(1)?.as_u64()? as usize))
                })
                .collect();
            Ok(Value::Array(manual::collect_reserve_folds(
                as_slice(payload, "reserve_raw"),
                &selected,
                as_usize(payload, "raw_offset", 0),
            )))
        }
        "manual_assemble_plan" => {
            let selected: HashSet<(usize, usize)> = as_slice(payload, "selected_hot")
                .iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    Some((a.first()?.as_u64()? as usize, a.get(1)?.as_u64()? as usize))
                })
                .collect();
            Ok(manual::assemble_manual_plan_indices(
                as_slice(payload, "raw_messages"),
                as_usize(payload, "boundary", 0),
                &selected,
            ))
        }
        "manual_build_summary_message" => Ok(manual::build_summary_message(
            as_str(payload, "summary_text"),
            as_str(payload, "summary_header"),
            payload.get("archive_id"),
            as_i64(payload, "tokens_after", 0),
            as_i64(payload, "ts_sec", 0),
            as_i64(payload, "ts_ms", 0),
        )),
        "manual_msgs_fingerprint" => Ok(Value::String(manual::msgs_fingerprint(as_slice(
            payload, "msgs",
        )))),
        "manual_fold_watermark" => Ok(Value::from(manual::fold_watermark(
            as_usize(payload, "boundary", 0),
            as_slice(payload, "intra_folds"),
        ))),

        // ── Layer 2 / Archive / Resume / Admission / Usage / Routing ────
        "l2_bounded_task_state_text" => Ok(Value::String(layer2_helpers::bounded_task_state_text(
            payload.get("raw").unwrap_or(&Value::Null),
            as_i64(payload, "max_chars", 8000),
        ))),
        "l2_summary_covers_state_value" => {
            Ok(Value::Bool(layer2_helpers::summary_covers_state_value(
                as_str(payload, "summary"),
                as_str(payload, "value"),
            )))
        }
        "l2_proactive_retry_growth" => {
            Ok(Value::from(layer2_helpers::proactive_retry_growth_tokens(
                as_i64(payload, "tokens_before", 0),
                as_str(payload, "reason"),
                payload.get("economics"),
                as_f64(payload, "min_reduction_ratio", 0.05),
                as_f64(payload, "min_payback_rounds", 1.0),
            )))
        }
        "l2_strip_analysis" => Ok(Value::String(layer2_helpers::strip_analysis(as_str(
            payload, "content",
        )))),
        "l2_summary_cache_affinity" => {
            Ok(Value::String(layer2_helpers::summary_cache_affinity_id(
                as_str(payload, "owner_scope"),
                as_str(payload, "effective_conv_id"),
            )))
        }
        "l2_summary_route_matches_quote" => {
            Ok(Value::Bool(layer2_helpers::summary_route_matches_quote(
                payload.get("summary_route").unwrap_or(&Value::Null),
                payload.get("expected_route").unwrap_or(&Value::Null),
            )))
        }
        "l2_summary_request_key" => Ok(Value::String(
            layer2_helpers::summary_request_key_from_identity(
                payload.get("identity").unwrap_or(&Value::Null),
            ),
        )),
        "l2_accept_summary_decorate" => Ok(layer2_helpers::decorate_accepted_summary(
            as_str(payload, "summary_text"),
            as_bool(payload, "fallback", false),
            as_str(payload, "recent_files_block"),
            as_str(payload, "turn_diff_block"),
            as_bool(payload, "turn_diff_included", false),
            as_usize(payload, "recovery_max_chars", 24_000),
        )),
        "archive_dispatch_calls" => Ok(Value::Array(layer2_helpers::summary_dispatch_calls(
            payload.get("usage"),
        ))),
        "archive_boundary_notice" => Ok(layer2_helpers::archive_boundary_notice(
            as_usize(payload, "total", 0),
            as_usize(payload, "omitted", 0),
            as_usize(payload, "kept", 0),
            as_usize(payload, "omitted_bytes", 0),
            as_usize(payload, "snapshot_bytes", 0),
            as_usize(payload, "budget", 0),
        )),
        "archive_bounded_plan" => Ok(layer2_helpers::bounded_archive_plan(
            &as_usize_vec(payload, "sizes"),
            as_usize(payload, "budget", 0),
        )),
        "resume_canonical_digest" => Ok(Value::String(layer2_helpers::canonical_digest(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "resume_history_digest" => Ok(layer2_helpers::history_digest(
            payload.get("config").unwrap_or(&Value::Null),
        )
        .map(Value::String)
        .unwrap_or(Value::Null)),
        "resume_witness_mismatch" => Ok(layer2_helpers::witness_mismatch(
            payload.get("witness").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
            as_str(payload, "policy_digest"),
            as_str(payload, "history_digest"),
            as_str(payload, "expected_bg_digest"),
            payload.get("expected_exec_digest"),
            as_usize(payload, "rounds_len", 0),
            payload
                .get("actual_tool_prefix_digest")
                .and_then(Value::as_str),
        )
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null)),
        "resume_validate_post_messages" => Ok(Value::Bool(
            layer2_helpers::validated_archive_post_messages_check(
                payload.get("item").unwrap_or(&Value::Null),
                payload.get("expected_receipt").unwrap_or(&Value::Null),
                as_usize(payload, "max_messages", 4096),
                as_usize(payload, "max_entry_bytes", 67_108_864),
            ),
        )),
        "resume_detached_records" => Ok(layer2_helpers::detached_archive_records_check(
            payload.get("items").unwrap_or(&Value::Null),
            as_str(payload, "conversation_id"),
            as_usize(payload, "max_candidates", 8),
            as_usize(payload, "max_entry_bytes", 67_108_864),
        )
        .map(Value::Object)
        .unwrap_or(Value::Null)),
        "admission_ceiling" => Ok(Value::from(
            layer2_helpers::admission_ceiling_for_resolved_output(
                as_i64(payload, "window", 0),
                as_i64(payload, "window_safety", 0),
                as_i64(payload, "output", 0),
            ),
        )),
        "admission_plan_dispatch_limit" => Ok(Value::String(
            layer2_helpers::plan_dispatch_prompt_limit(
                payload.get("total_tokens"),
                payload.get("context_window_tokens"),
                payload.get("resolved_output_tokens"),
                as_i64(payload, "output_reserve", tokens::OUTPUT_RESERVE),
                as_i64(payload, "compaction_reserve", tokens::COMPACTION_RESERVE),
                as_f64(
                    payload,
                    "summary_trigger_ratio",
                    tokens::SUMMARY_TRIGGER_RATIO,
                ),
            )
            .to_owned(),
        )),
        "admission_sent_prompt" => Ok(layer2_helpers::sent_prompt_admission(
            payload.get("admission").unwrap_or(&Value::Null),
            payload.get("admitted_local_schema"),
            as_i64(payload, "sent_local_schema", 0),
        )),
        "idle_activity_timestamp_ms" => Ok(Value::from(layer2_helpers::activity_timestamp_ms(
            payload.get("value"),
        ))),
        "coverage_compute_base" => Ok(layer2_helpers::compute_summary_coverage_base(
            as_slice(payload, "messages"),
            &as_usize_vec(payload, "folded_indices"),
            as_str(payload, "conv_id"),
        )
        .unwrap_or(Value::Null)),
        "routing_bucket_aa" => {
            Ok(layer2_helpers::bucket_aa(as_slice(payload, "profiles")).unwrap_or(Value::Null))
        }
        "routing_project_cost" => {
            if let Some(rates) = payload.get("rates").filter(|v| !v.is_null()) {
                Ok(layer2_helpers::project_cost_from_verified_rates(
                    as_str(payload, "provider_id"),
                    rates,
                    payload.get("pricing_tier_id"),
                    as_i64(payload, "input_tokens", 0),
                    as_i64(payload, "output_tokens", 0),
                    payload.get("usd_to_cny"),
                    payload.get("exchange_rate_source").and_then(Value::as_str),
                )
                .unwrap_or(Value::Null))
            } else {
                Ok(layer2_helpers::project_cost_compute(
                    as_str(payload, "provider_id"),
                    payload.get("raw").unwrap_or(&Value::Null),
                    as_f64(payload, "resolved_input", 0.0),
                    as_f64(payload, "resolved_output", 0.0),
                    as_str(payload, "resolved_currency"),
                    payload.get("selected_tier_id"),
                    as_i64(payload, "input_tokens", 0),
                    as_i64(payload, "output_tokens", 0),
                    payload.get("usd_to_cny"),
                    payload.get("exchange_rate_source").and_then(Value::as_str),
                )
                .unwrap_or(Value::Null))
            }
        }

        // ── Stateful per-conversation compaction usage ──────────────────
        "usage_record" => {
            state.usage_store.record(
                as_str(payload, "conv_id"),
                payload.get("usage").unwrap_or(&Value::Null),
                payload.get("merged_totals").unwrap_or(&Value::Null),
                as_str(payload, "kind"),
            );
            Ok(Value::Bool(true))
        }
        "usage_get" => Ok(state.usage_store.get(as_str(payload, "conv_id"))),
        "usage_pop" => Ok(state.usage_store.pop(as_str(payload, "conv_id"))),
        "usage_reset" => {
            state.usage_store.reset(as_str(payload, "conv_id"));
            Ok(Value::Bool(true))
        }
        "usage_len" => Ok(Value::from(state.usage_store.len())),
        "usage_keys" => Ok(json!(state.usage_store.keys())),

        // ── Budget v2 ───────────────────────────────────────────────────
        "budget_select_recovery_marker" => Ok(Value::String(
            budget_v2::select_recovery_marker(
                as_bool(payload, "has_artifact_ref", false),
                as_bool(payload, "artifact_reader", true),
                as_bool(payload, "prefix_resumable", false),
                as_bool(payload, "source_retry", false),
            )
            .to_owned(),
        )),
        "budget_resume_cursor" => Ok(Value::String(budget_v2::resume_cursor(
            as_str(payload, "artifact_ref"),
            as_str(payload, "candidate_summary"),
            as_str(payload, "recovery_marker"),
            as_str(payload, "artifact_content"),
        ))),
        "budget_evidence_id" => Ok(Value::String(budget_v2::evidence_id_for_text(as_str(
            payload, "content",
        )))),
        "budget_reconcile_decision" => Ok(budget_v2::reconcile_decision(
            payload.get("old").unwrap_or(&Value::Null),
            as_str(payload, "canonical_exec_status"),
            as_str(payload, "canonical_result_id"),
            as_str(payload, "canonical_source_coverage"),
            as_str(payload, "canonical_retention_coverage"),
            as_bool(payload, "canonical_requires_reference", false),
            as_bool(payload, "canonical_changed", false),
        )),
        "budget_reconcile_apply_ref" => Ok(budget_v2::reconcile_apply_ref(
            payload.get("value").unwrap_or(&Value::Null),
            as_str(payload, "reference"),
            as_str(payload, "canonical_retention_coverage"),
        )),
        "budget_finalize_existing_v2" => Ok(budget_v2::finalize_existing_v2_view(
            payload.get("value").unwrap_or(&Value::Null),
            payload.get("old").unwrap_or(&Value::Null),
            as_bool(payload, "failed_execution", false),
            as_str(payload, "retention"),
            as_str(payload, "artifact_ref"),
            as_str(payload, "canonical_exec_status"),
            as_str(payload, "canonical_result_id"),
            as_str(payload, "canonical_source_coverage"),
            as_str(payload, "canonical_retention_coverage"),
        )),
        "budget_finalize_fresh_v2" => Ok(budget_v2::finalize_fresh_v2_view(
            payload.get("value").unwrap_or(&Value::Null),
            as_bool(payload, "retention_attempted", false),
            as_str(payload, "retained_ref"),
            as_bool(payload, "hidden_source", false),
            as_bool(payload, "artifact_reader", true),
            as_bool(payload, "failed_execution", false),
            payload.get("program_input"),
            as_str(payload, "canonical_exec_status"),
            as_str(payload, "canonical_result_id"),
            as_str(payload, "canonical_source_coverage"),
            as_str(payload, "canonical_retention_coverage"),
        )),
        "budget_plan_round_aggregate" => Ok(budget_v2::plan_round_aggregate(
            as_slice(payload, "entries"),
            as_usize(payload, "max_round_chars", 200_000),
            &as_string_set(payload, "exempt_tools"),
            as_usize(payload, "exempt_limit_chars", 192_000),
        )),
        "budget_is_compact_error_item" => Ok(Value::Bool(budget_v2::is_compact_error_item(
            as_slice(payload, "items"),
        ))),
        "budget_classify_view_v2" => Ok(budget_v2::classify_view_v2_recovery(
            payload.get("producer_metadata"),
            as_bool(payload, "exceeds_inline_budget", false),
            as_bool(payload, "structurally_truncated", false),
            as_str(payload, "recovery_policy"),
            as_bool(payload, "artifact_reader", true),
            as_bool(payload, "source_retry_safe", false),
            as_bool(payload, "failed_execution", false),
            as_bool(payload, "retention_attempted", false),
            as_str(payload, "retained_ref"),
            as_bool(payload, "preserve_file_identities", false),
            as_usize(payload, "items_count", 0),
            as_str(payload, "summary"),
        )),
        "budget_prepare_round_fit" => Ok(budget_v2::prepare_round_fit_plan(
            payload.get("value").unwrap_or(&Value::Null),
            as_usize(payload, "content_utf8_len", 0),
            as_str(payload, "content_evidence_id"),
            as_str(payload, "content_str"),
            payload.get("declared").unwrap_or(&Value::Null),
            payload.get("canonical_exec_status").and_then(Value::as_str),
            as_bool(payload, "trusted_envelope", false),
            as_i64(payload, "observed_at_ms", 0),
        )),
        "budget_round_fit_reduced_summary" => {
            Ok(Value::String(budget_v2::round_fit_reduced_summary(
                as_str(payload, "base_summary"),
                as_bool(payload, "has_artifact_ref", false),
                as_bool(payload, "has_recovery", false),
                as_bool(payload, "failed_execution", false),
                as_str(payload, "recovery_policy"),
            )))
        }
        "budget_finalize_round_fit_view" => {
            let canonical = payload
                .get("canonical")
                .and_then(Value::as_object)
                .map(|c| {
                    (
                        c.get("resultId").and_then(Value::as_str).unwrap_or(""),
                        c.get("executionStatus")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        c.get("sourceCoverage")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        c.get("retentionCoverage")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
                });
            Ok(budget_v2::finalize_round_fit_view(
                payload.get("reduced_value").unwrap_or(&Value::Null),
                payload.get("source_value").unwrap_or(&Value::Null),
                payload.get("program_input"),
                as_bool(payload, "has_artifact_ref", false),
                as_bool(payload, "failed_execution", false),
                canonical,
            ))
        }
        "budget_reclaim_order" => {
            let keys: Vec<String> = as_slice(payload, "prepared_keys")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            let mut selected_costs = HashMap::new();
            let mut minimums = HashMap::new();
            if let Some(m) = payload.get("selected_costs").and_then(Value::as_object) {
                for (k, v) in m {
                    selected_costs.insert(k.clone(), v.as_i64().unwrap_or(0));
                }
            }
            if let Some(m) = payload.get("minimums").and_then(Value::as_object) {
                for (k, v) in m {
                    minimums.insert(k.clone(), v.as_i64().unwrap_or(0));
                }
            }
            Ok(json!(budget_v2::reclaim_order(
                &keys,
                &selected_costs,
                &minimums,
            )))
        }
        "budget_screenshot_fallback" => {
            let empty = Map::new();
            let obj = payload
                .get("content")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::String(budget_v2::make_screenshot_fallback(obj)))
        }

        // ── Summary policy & L2 decisions ───────────────────────────────
        "policy_proactive_attempt" => Ok(Value::Bool(summary_policy::proactive_economic_attempt(
            as_bool(payload, "proactive_flag", false),
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "usable", 0),
        ))),
        "policy_evaluate_preflight" => Ok(summary_policy::evaluate_preflight_full(
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "foldable_tokens", 0),
            payload.get("best_econ").unwrap_or(&Value::Null),
            as_f64(payload, "payback_limit", 1.0),
            payload.get("payback_policy").unwrap_or(&Value::Null),
            as_i64(payload, "restored_reserve", 0),
            as_i64(payload, "projected_summary_cost", 0),
            payload.get("projected_route").unwrap_or(&Value::Null),
            as_bool(payload, "unverified_pricing_deferral", false),
            as_f64(payload, "min_reduction_ratio", 0.05),
            as_str(payload, "log_prefix"),
            payload.get("has_foldable").and_then(Value::as_bool),
            as_str(payload, "compaction_trigger"),
            as_bool(payload, "allow_head_truncate_fallback", false),
            as_bool(payload, "is_bounded_task", false),
        )),
        "policy_evaluate_candidate" => Ok(summary_policy::evaluate_candidate_with_log(
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "candidate_tokens", 0),
            as_i64(payload, "restored_reserve", 0),
            payload.get("accounting_econ").unwrap_or(&Value::Null),
            payload.get("adoption_econ").unwrap_or(&Value::Null),
            as_f64(payload, "payback_limit", 1.0),
            payload.get("payback_policy").unwrap_or(&Value::Null),
            as_i64(payload, "summary_cost_tokens", 0),
            as_f64(payload, "min_reduction_ratio", 0.05),
            as_str(payload, "log_prefix"),
        )),
        "summary_input_history_budget" => {
            Ok(Value::from(summary_policy::summary_input_history_budget(
                as_i64(payload, "char_budget", 0),
                as_i64(payload, "formatted_ledger_len", 0),
                as_i64(payload, "current_query_len", 0),
                as_i64(payload, "anchor_len", 0),
                as_i64(payload, "prior_receipt_len", 0),
                as_i64(payload, "latest_assistant_len", 0),
            )))
        }
        "summary_input_build_ledger" => Ok(summary_policy::summary_input_build_ledger(as_slice(
            payload,
            "observations",
        ))),
        "summary_input_pullback_boundary" => {
            let roles: Vec<String> = as_slice(payload, "roles")
                .iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect();
            Ok(Value::from(
                summary_policy::summary_input_pullback_boundary(
                    &roles,
                    as_usize(payload, "low", 0),
                ),
            ))
        }
        "summary_input_split_user_cut" => Ok(summary_policy::summary_input_split_user_cut(
            as_str(payload, "content"),
            as_usize(payload, "low", 0),
        )
        .map(|(h, t)| json!({"head": h, "tail": t}))
        .unwrap_or(Value::Null)),
        "projection_retained_plan" => {
            let old_roles: Vec<String> = as_slice(payload, "old_roles")
                .iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect();
            let recent_is_request: Vec<bool> = as_slice(payload, "recent_is_request")
                .iter()
                .map(|v| v.as_bool().unwrap_or(false))
                .collect();
            let recent_is_anchor: Vec<bool> = as_slice(payload, "recent_is_anchor")
                .iter()
                .map(|v| v.as_bool().unwrap_or(false))
                .collect();
            Ok(Value::Array(summary_policy::projection_retained_plan(
                &old_roles,
                &recent_is_request,
                &recent_is_anchor,
                as_slice(payload, "recent_contents"),
                as_slice(payload, "retained_entries"),
            )))
        }
        "projection_convergence_ceiling" => Ok(summary_policy::projection_convergence_ceiling(
            as_i64(payload, "usable", 0),
            as_f64(
                payload,
                "summary_trigger_ratio",
                tokens::SUMMARY_TRIGGER_RATIO,
            ),
            as_i64(payload, "effective_trigger", 0),
            as_bool(payload, "proactive", false),
            payload.get("admission_target").and_then(Value::as_i64),
        )),
        "compact_deterministic_recovery" => Ok(Value::String(
            summary_policy::deterministic_recovery_assemble(
                payload.get("snapshot_text").and_then(Value::as_str),
                payload.get("evidence_text").and_then(Value::as_str),
                as_usize(payload, "max_chars", 22_000),
            ),
        )),
        "compact_defer_retry_plan" => Ok(summary_policy::defer_retry_plan(
            as_i64(payload, "previous_floor", 0),
            as_i64(payload, "tokens_before", 0),
            as_str(payload, "reason"),
            payload.get("economics"),
            as_f64(payload, "min_reduction_ratio", 0.05),
            as_f64(payload, "min_payback_rounds", 1.0),
        )),
        "compact_force_trigger_plan" => Ok(summary_policy::force_trigger_plan(
            payload.get("explicit_trigger").and_then(Value::as_str),
            payload.get("explicit_reason").and_then(Value::as_str),
            as_bool(payload, "force", false),
            as_i64(payload, "effective", 0),
            as_i64(payload, "window_threshold", 0),
            as_i64(payload, "working_set", 0),
            as_i64(payload, "gate_tokens", 0),
            payload
                .get("preserve_budget_tokens")
                .and_then(Value::as_i64),
            as_f64(payload, "preserve_budget_ratio", 0.30),
        )),
        "compact_unadopted_settlement" => Ok(summary_policy::unadopted_settlement_plan(
            as_str(payload, "decline_reason"),
            as_bool(payload, "summary_announced", false),
            as_str(payload, "trigger"),
            as_str(payload, "summary_failure_reason"),
            as_str(payload, "summary_rejection_reason"),
        )),
        "compact_head_truncate_reason" => Ok(Value::String(
            summary_policy::head_truncate_outcome_reason(as_str(payload, "meta_reason")).to_owned(),
        )),
        "compact_mode" => Ok(Value::String(
            summary_policy::compaction_mode(
                as_bool(payload, "has_cold_rounds", false),
                as_bool(payload, "old_has_non_system", false),
            )
            .to_owned(),
        )),
        "summary_authority_evidence" => Ok(Value::String(
            summary_policy::summary_authority_evidence_json(
                payload.get("view").unwrap_or(&Value::Null),
                payload.get("config").unwrap_or(&Value::Null),
                payload.get("native_evidence").unwrap_or(&Value::Null),
            ),
        )),
        "summary_requalify_check" => Ok(Value::Bool(summary_policy::summary_requalify_check(
            payload.get("initial").unwrap_or(&Value::Null),
            payload.get("plan").unwrap_or(&Value::Null),
        ))),
        "summary_main_fallback_route" => {
            let slots: Vec<String> = as_slice(payload, "main_slots_oauth")
                .iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect();
            let excl: Vec<String> = as_slice(payload, "excluded_resolvers")
                .iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect();
            Ok(summary_policy::summary_main_fallback_route(
                as_str(payload, "model"),
                as_str(payload, "pin"),
                as_str(payload, "policy"),
                &slots,
                &excl,
            )
            .unwrap_or(Value::Null))
        }
        "summary_dispatch_output_budget" => summary_policy::summary_dispatch_output_budget(
            payload.get("output_budget_tokens"),
            as_i64(payload, "default_max", 4096),
        )
        .map(Value::from)
        .map_err(RpcError::value),
        "summary_budget_settle" => Ok(summary_policy::summary_budget_settle(
            payload.get("failure_reason"),
            as_bool(payload, "cancelled", false),
            as_bool(payload, "success", false),
            payload.get("prior_budget_failure").and_then(Value::as_str),
            payload.get("prior_failure"),
            as_slice(payload, "prior_attempts"),
            payload.get("failure_evidence"),
            as_bool(payload, "has_failure_evidence", false),
            payload.get("attempts"),
            as_bool(payload, "has_attempts", false),
            as_bool(payload, "is_keyed", false),
        )),

        // ── Routing & auxiliary policy ──────────────────────────────────
        "routing_init_route" => Ok(routing_policy::init_summary_route(
            payload.get("task").unwrap_or(&Value::Null),
            payload.get("config").unwrap_or(&Value::Null),
            payload.get("input_tokens"),
            payload.get("output_tokens"),
            payload.get("capacity_output_tokens"),
            payload.get("pinned_provider").and_then(Value::as_str),
        )),
        "routing_rank_legacy" => Ok(routing_policy::rank_legacy_candidates(
            as_slice(payload, "candidates"),
            as_f64(payload, "main_cost", f64::INFINITY),
        )
        .unwrap_or(Value::Null)),
        "routing_aux_cred_excluded" => Ok(Value::Bool(routing_policy::credential_excluded(
            payload.get("owner").unwrap_or(&Value::Null),
            as_str(payload, "tenant"),
            as_str(payload, "cred_id"),
            as_str(payload, "secret_ref"),
            as_slice(payload, "exclusions"),
        ))),
        "routing_aux_group_excluded" => Ok(Value::Bool(routing_policy::group_credential_excluded(
            payload.get("owner").unwrap_or(&Value::Null),
            as_str(payload, "tenant"),
            as_str(payload, "primary_oauth"),
            as_slice(payload, "exclusions"),
        ))),
        "routing_aux_filter_profiles" => Ok(json!(routing_policy::filter_auxiliary_profiles(
            as_slice(payload, "profiles"),
            payload.get("owner").unwrap_or(&Value::Null),
            as_str(payload, "tenant"),
            payload.get("authority_revision").unwrap_or(&Value::Null),
            &as_string_set(payload, "parent_offering_ids"),
        ))),
        "routing_aux_score_candidate" => Ok(routing_policy::score_auxiliary_candidate(
            payload.get("profile").unwrap_or(&Value::Null),
            payload.get("aa").and_then(Value::as_f64),
            as_bool(payload, "resource", false),
            payload.get("proxy_cost").and_then(Value::as_f64),
            payload.get("paid_cost").and_then(Value::as_f64),
            payload.get("paid_basis"),
            payload.get("maximum_cost").and_then(Value::as_f64),
            as_bool(payload, "subscription_main", true),
            as_bool(payload, "main_serves_summary", false),
            payload.get("main_cost").and_then(Value::as_f64),
        )
        .unwrap_or(Value::Null)),
        "routing_aux_pick_best" => Ok(routing_policy::pick_best_auxiliary_index(as_slice(
            payload, "rows",
        ))
        .map(Value::from)
        .unwrap_or(Value::Null)),
        "summary_cost_extract_calls" => {
            Ok(Value::Array(routing_policy::summary_cost_extract_calls(
                payload.get("usage").unwrap_or(&Value::Null),
                as_str(payload, "fallback_model"),
                payload.get("fallback_provider"),
            )))
        }
        "summary_cost_declared_cache_muls" => {
            routing_policy::summary_cost_resolve_declared_cache_muls(
                payload.get("declared_pricing").unwrap_or(&Value::Null),
                as_f64(payload, "resolved_input", 0.0),
                as_i64(payload, "prompt_tokens", 0),
            )
            .map_err(RpcError::value)
        }

        // ── Pipeline, Resume, Admission, Pressure, Manual, Reactive, L1 ─
        "resume_closed_view_plan" => {
            let round_cids: Vec<Option<String>> = as_slice(payload, "round_call_ids")
                .iter()
                .map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            let prefix_cids: Vec<Option<String>> = as_slice(payload, "prefix_call_ids")
                .iter()
                .map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            let prefix_delegated: Vec<bool> = as_slice(payload, "prefix_delegated")
                .iter()
                .map(|v| v.as_bool().unwrap_or(false))
                .collect();
            let blocked_pos = payload
                .get("blocked_pos")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            Ok(pipeline_resume::resume_closed_view_plan(
                as_slice(payload, "messages"),
                &round_cids,
                blocked_pos,
                &as_usize_vec(payload, "prefix_positions"),
                &prefix_cids,
                &prefix_delegated,
                as_bool(payload, "compacted", false),
            ))
        }
        "resume_without_repeatable_cut" => {
            let batch_ids: Vec<String> = as_slice(payload, "batch_call_ids")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            Ok(pipeline_resume::resume_without_repeatable_cut_check(
                as_slice(payload, "messages"),
                &batch_ids,
            )
            .map(Value::from)
            .unwrap_or(Value::Null))
        }
        "resume_is_pure_text_post" => Ok(Value::Bool(pipeline_resume::resume_is_pure_text_post(
            as_slice(payload, "post"),
        ))),
        "admission_decompose" => Ok(pipeline_resume::admission_decompose_measurement(
            as_i64(payload, "prompt_tokens", 0),
            as_i64(payload, "local_total", 0),
            as_i64(payload, "schema_local", 0),
            as_str(payload, "method"),
            as_usize(payload, "message_count", 0),
            as_str(payload, "version"),
        )),
        "admission_build_evidence" => Ok(pipeline_resume::admission_build_evidence(
            payload.get("budget_decision"),
            as_i64(payload, "round_num", 0),
            as_str(payload, "stage"),
            as_str(payload, "action"),
            as_i64(payload, "hard_ceiling", 0),
            as_i64(payload, "target", 0),
            payload.get("measurement").unwrap_or(&Value::Null),
            payload.get("extra"),
        )),
        "admission_post_summary_decision" => Ok(pipeline_resume::admission_post_summary_decision(
            as_bool(payload, "compacted", false),
            as_str(payload, "local_failure"),
            as_bool(payload, "has_credential_cause", false),
            as_i64(payload, "total_tokens", 0),
            as_i64(payload, "message_tokens", 0),
            as_i64(payload, "schema_tokens", 0),
            as_i64(payload, "hard_ceiling", 0),
            payload.get("decision"),
        )),
        "admission_format_reason" => Ok(Value::String(pipeline_resume::admission_format_reason(
            as_str(payload, "kind"),
            as_i64(payload, "total_tokens", 0),
            as_i64(payload, "message_tokens", 0),
            as_i64(payload, "schema_tokens", 0),
            as_i64(payload, "target", 0),
            payload.get("window").and_then(Value::as_i64),
        ))),
        "pressure_first_change" => {
            if as_bool(payload, "include_prefix", false) {
                Ok(pipeline_resume::pressure_first_change_with_prefix(
                    as_slice(payload, "before"),
                    as_slice(payload, "after"),
                ))
            } else {
                Ok(Value::from(pipeline_resume::pressure_first_change_index(
                    as_slice(payload, "before"),
                    as_slice(payload, "after"),
                )))
            }
        }
        "pressure_accept" => Ok(pipeline_resume::pressure_accept_decision(
            as_i64(payload, "total_tokens", 0),
            as_i64(payload, "after", 0),
            as_i64(payload, "target_tokens", 0),
            as_bool(payload, "mandatory", false),
            as_bool(payload, "reduction_floor", false),
            as_f64(payload, "min_reduction_ratio", 0.05),
            as_i64(payload, "warm_prefix_tokens", 0),
            payload.get("payback_rounds").and_then(Value::as_f64),
            as_f64(payload, "horizon", 1.0),
        )),
        "pressure_build_evidence" => {
            if as_bool(payload, "with_log", false) {
                Ok(pipeline_resume::pressure_build_evidence_with_log(
                    as_i64(payload, "round_num", 0),
                    as_bool(payload, "mandatory", false),
                    as_i64(payload, "total_tokens", 0),
                    as_i64(payload, "after", 0),
                    as_i64(payload, "target_tokens", 0),
                    as_bool(payload, "accepted", false),
                    as_str(payload, "mode"),
                    as_usize(payload, "first_change", 0),
                    payload.get("stable_prefix").and_then(Value::as_i64),
                    payload.get("payback").and_then(Value::as_f64),
                    as_str(payload, "conv_id"),
                ))
            } else {
                Ok(pipeline_resume::pressure_build_evidence(
                    as_i64(payload, "round_num", 0),
                    as_bool(payload, "mandatory", false),
                    as_i64(payload, "total_tokens", 0),
                    as_i64(payload, "after", 0),
                    as_i64(payload, "target_tokens", 0),
                    as_bool(payload, "accepted", false),
                    as_str(payload, "mode"),
                    as_usize(payload, "first_change", 0),
                    payload.get("stable_prefix").and_then(Value::as_i64),
                    payload.get("payback").and_then(Value::as_f64),
                ))
            }
        }
        "pressure_match_batch" => Ok(pipeline_resume::pressure_match_batch_envelopes(
            as_slice(payload, "batch_messages"),
            as_usize(payload, "start", 0),
            as_slice(payload, "calls"),
            as_slice(payload, "rows"),
        )),
        "pipeline_extract_l1_config" => Ok(pipeline_resume::pipeline_extract_l1_config(
            payload.get("comp_cfg"),
        )),
        "pipeline_budget_diagnostic" => Ok(pipeline_resume::pipeline_budget_diagnostic(
            as_i64(payload, "used", 0),
            as_i64(payload, "context_limit", 0),
            as_i64(payload, "usable", 0),
            as_f64(payload, "diagnostic_ratio", 0.8),
            payload.get("current_round"),
        )),
        "pipeline_analytics_info" => Ok(pipeline_resume::pipeline_analytics_info(
            as_str(payload, "conv_id"),
            as_i64(payload, "current_round", 0),
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "tokens_after", 0),
            as_usize(payload, "msgs_before", 0),
            as_usize(payload, "msgs_after", 0),
            as_str(payload, "trigger"),
        )),
        "manual_stamp_summary_stats" => Ok(pipeline_resume::manual_stamp_summary_stats(
            as_slice(payload, "messages"),
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "tokens_after", 0),
            as_usize(payload, "msgs_before", 0),
            as_usize(payload, "msgs_after", 0),
            as_usize(payload, "folded_rounds", 0),
        )),
        "reactive_pre_reason" => Ok(Value::String(pipeline_resume::reactive_pre_reason(
            payload.get("reported_tokens").and_then(Value::as_i64),
            as_i64(payload, "wire_before", 0),
            as_i64(payload, "wire_soft_limit", 0),
        ))),
        "reactive_phase0_decision" => Ok(pipeline_resume::reactive_phase0_decision(
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "context_limit_hint", 0),
            as_i64(payload, "wire_before", 0),
            as_i64(payload, "wire_soft_limit", 0),
            as_bool(payload, "preserve_source", false),
        )),
        "layer1_default_steps" => Ok(pipeline_resume::layer1_default_steps(
            payload.get("explicit_steps"),
            as_bool(payload, "enable_paired", false),
            as_bool(payload, "enable_assistant", false),
        )),
        "layer1_sent_step_start" => {
            let roles: Vec<String> = as_slice(payload, "roles")
                .iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect();
            Ok(
                pipeline_resume::layer1_sent_step_start(&roles, as_usize(payload, "sent_count", 0))
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            )
        }
        "layer1_format_verdict" => Ok(Value::String(pipeline_resume::layer1_format_verdict(
            payload.get("verdict").unwrap_or(&Value::Null),
        ))),

        // ── Orchestration helpers ───────────────────────────────────────
        "summary_cost_complete_usage" => {
            let empty = Map::new();
            let key_aliases = payload
                .get("key_aliases")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let nested_aliases = payload
                .get("nested_aliases")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Bool(
                orchestration_helpers::summary_cost_complete_usage_check(
                    payload.get("usage").unwrap_or(&Value::Null),
                    key_aliases,
                    nested_aliases,
                    as_i64(payload, "split_prompt_tokens", 0),
                    as_i64(payload, "cache_sum", 0),
                ),
            ))
        }
        "summary_cost_finalize_price" => Ok(orchestration_helpers::summary_cost_finalize_price(
            payload.get("cost"),
            as_str(payload, "model"),
            as_str(payload, "provider_id"),
            payload.get("rates").unwrap_or(&Value::Null),
            as_bool(payload, "is_zero_usage", false),
            as_i64(payload, "prompt_tokens", 0),
            payload.get("selected_tier"),
        )),
        "routing_fits_bucket" => Ok(Value::Bool(orchestration_helpers::routing_fits_bucket(
            as_slice(payload, "members"),
            as_i64(payload, "input_tokens", 0),
            as_i64(payload, "output_tokens", 0),
        ))),
        "routing_parent_identities" => Ok(Value::Array(
            orchestration_helpers::routing_parent_identities(as_slice(payload, "members")),
        )),
        "summary_build_request_key" => Ok(Value::String(
            orchestration_helpers::summary_build_request_key(
                as_slice(payload, "messages"),
                payload.get("owner_user_id"),
                payload.get("summary_route").unwrap_or(&Value::Null),
                payload.get("model"),
                payload.get("pinned_provider"),
                as_str(payload, "codex_provider"),
                payload.get("compaction_cfg"),
                payload.get("expected_route"),
                payload.get("output_tokens"),
            ),
        )),
        "summary_codex_resolve" => {
            let candidates: Vec<String> = as_slice(payload, "candidates")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            let codex_providers = as_string_set(payload, "codex_providers");
            Ok(Value::String(orchestration_helpers::summary_codex_resolve(
                as_str(payload, "pinned"),
                &candidates,
                &codex_providers,
            )))
        }
        "source_plan_budget_step" => Ok(orchestration_helpers::source_plan_budget_step(
            as_i64(payload, "retained_tokens", 0),
            as_i64(payload, "summary_output_budget", 0),
            as_i64(payload, "dispatch_target", 0),
            as_i64(payload, "budget_tokens", 0),
            as_i64(payload, "summary_max_tokens", 4096),
            as_bool(payload, "has_folded_observations", false),
        )),
        "steps_check_grant" => {
            let allow_kinds: Vec<String> = as_slice(payload, "allow_kinds")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            Ok(Value::String(
                orchestration_helpers::steps_check_grant(
                    as_bool(payload, "step_exists", false),
                    as_str(payload, "step_kind"),
                    as_bool(payload, "step_needs_llm", false),
                    &allow_kinds,
                    as_bool(payload, "allow_llm", false),
                )
                .to_owned(),
            ))
        }
        "compact_persist_meta_prep" => Ok(orchestration_helpers::compact_persist_meta_prep(
            payload.get("budget_decision"),
            payload.get("prompt_evidence"),
            as_bool(payload, "has_economics", false),
            as_str(payload, "trigger"),
            as_bool(payload, "summary_fallback", false),
            as_bool(payload, "summary_rejected", false),
        )),
        "settlement_build_rounds" => Ok(Value::Array(
            orchestration_helpers::settlement_build_rounds(
                as_slice(payload, "calls"),
                as_usize(payload, "existing_compaction_count", 0),
                as_str(payload, "default_model"),
                as_str(payload, "default_provider"),
            ),
        )),
        "summary_transport_validate_finish" => {
            Ok(orchestration_helpers::summary_transport_validate_finish(
                payload.get("finish_reason").and_then(Value::as_str),
            ))
        }
        "summary_transport_route_fields" => {
            Ok(orchestration_helpers::summary_transport_route_fields(
                payload.get("metadata").unwrap_or(&Value::Null),
                payload.get("summary_route").unwrap_or(&Value::Null),
            ))
        }
        "methods_summarize_turn_blob" => {
            let indices: Vec<usize> = as_slice(payload, "indices")
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect();
            Ok(orchestration_helpers::methods_summarize_turn_blob(
                as_slice(payload, "messages"),
                &indices,
            ))
        }
        "faithful_openclaw_plan" => Ok(orchestration_helpers::faithful_openclaw_plan_full(
            as_i64(payload, "ctx_window", 0),
            as_i64(payload, "reserve", 20_000),
            as_i64(payload, "total", 0),
            payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            as_usize(payload, "keep_recent", 20_000),
            as_str(payload, "conv_id"),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
        )),
        "summary_codex_resolve_full" => {
            let explicit: Vec<String> = as_slice(payload, "explicit_candidates")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            Ok(Value::String(
                orchestration_helpers::summary_codex_resolve_full(
                    as_str(payload, "pinned"),
                    &explicit,
                    as_str(payload, "sticky_key"),
                    as_str(payload, "model_hint"),
                    as_slice(payload, "slots"),
                ),
            ))
        }
        "routing_join_buckets" => {
            let excluded_caps = as_string_set(payload, "excluded_caps");
            Ok(Value::Array(orchestration_helpers::routing_join_buckets(
                as_slice(payload, "profiles"),
                as_slice(payload, "groups"),
                payload.get("owner").unwrap_or(&Value::Null),
                payload.get("tenant").unwrap_or(&Value::Null),
                as_str(payload, "pin"),
                as_str(payload, "provider"),
                as_bool(payload, "allow_mixed_scope", false),
                &excluded_caps,
            )))
        }

        // ── Audio token LRU cache (Tier 0 regression fix) ───────────────
        "tokens_estimate_audio" => Ok(Value::from(
            state
                .audio_cache
                .estimate(payload.get("block").unwrap_or(&Value::Null)),
        )),
        "tokens_audio_cache_len" => Ok(Value::from(state.audio_cache.len())),
        "tokens_audio_cache_clear" => {
            state.audio_cache.clear();
            Ok(Value::Bool(true))
        }

        // ── Wave 2: Compact, Manual & Tokens ────────────────────────────
        "compact_init_context" => Ok(wave2_compact::compact_init_context(
            as_slice(payload, "messages"),
            as_str(payload, "conv_id"),
            as_str(payload, "pfx"),
            as_i64(payload, "context_limit", tokens::DEFAULT_CONTEXT_LIMIT),
            as_i64(payload, "output_reserve", tokens::OUTPUT_RESERVE),
            as_i64(payload, "compaction_reserve", tokens::COMPACTION_RESERVE),
            as_f64(payload, "preserve_budget_ratio", 0.30),
            as_i64(
                payload,
                "max_preserve_turns",
                anchor::MAX_PRESERVE_TURNS as i64,
            ),
            payload.get("premeasured_tokens"),
            payload.get("preserve_budget_override"),
            payload.get("keep_recent_pairs"),
            as_str(payload, "persist_dir_base"),
            as_i64(payload, "max_recent_files", 8),
        )),
        "compact_build_handoff" => wave2_compact::compact_build_handoff(
            as_str(payload, "compact_result"),
            as_str(payload, "phase"),
            payload.get("coverage"),
            as_slice(payload, "summary_input"),
            as_str(payload, "explicit_scheduled_request_id"),
            as_str(payload, "continuity_digest"),
        )
        .map_err(RpcError::value),
        "compact_build_adopted_meta" => Ok(wave2_compact::compact_build_adopted_meta(payload)),
        "compact_build_persist_receipt" => {
            wave2_compact::compact_build_persist_receipt(payload).map_err(RpcError::value)
        }
        "compact_unadopted_event_plan" => Ok(wave2_compact::compact_unadopted_event_plan(payload)),
        "compact_head_truncate_settlement" => {
            Ok(wave2_compact::compact_head_truncate_settlement(payload))
        }
        "compact_done_event_payload" => Ok(wave2_compact::compact_done_event_payload(payload)),
        "manual_apply_plan" => Ok(wave2_compact::manual_apply_plan(payload)),
        "manual_prepare_fold_context" => Ok(wave2_compact::manual_prepare_fold_context(payload)),
        "manual_cas_step_verdict" => Ok(wave2_compact::manual_cas_step_verdict(payload)),
        "manual_finalize_result" => Ok(wave2_compact::manual_finalize_result(payload)),
        "tokens_should_force_compact_plan" => {
            Ok(wave2_compact::tokens_should_force_compact_plan(payload))
        }
        "tokens_finalize_measurement" => Ok(wave2_compact::tokens_finalize_measurement(
            as_i64(payload, "tokens", 0),
            as_i64(payload, "local", 0),
            as_i64(payload, "tools_local", 0),
            as_str(payload, "method"),
            as_str(payload, "measured_source"),
            as_usize(payload, "message_count", 0),
            payload.get("token_units").unwrap_or(&Value::Null),
        )),
        "tokens_extract_pricing_route" => Ok(wave2_compact::tokens_extract_pricing_route(
            payload.get("task"),
            payload.get("model_arg").and_then(Value::as_str),
            payload.get("provider_id_arg").and_then(Value::as_str),
            payload.get("boundary"),
            as_i64(payload, "micro_hot_tail_tokens", 48_000),
        )),

        // ── Wave 2: Budget v2 orchestration ─────────────────────────────
        "budget_v2_render_envelope" => {
            wave2_budget::budget_v2_render_envelope(payload).map_err(RpcError::value)
        }
        "budget_v2_file_read_stage" => Ok(wave2_budget::budget_v2_file_read_stage(
            as_slice(payload, "items"),
            as_bool(payload, "has_error", false),
            as_bool(payload, "failed_execution", false),
            payload.get("max_preview_chars"),
        )),
        "budget_v2_existing_plan" => Ok(wave2_budget::budget_v2_existing_plan(
            as_str(payload, "content"),
            payload.get("producer_metadata"),
            payload.get("recovery_policy"),
            as_bool(payload, "retention_attempted", false),
            as_str(payload, "canonical_exec_status"),
            as_str(payload, "canonical_retention_coverage"),
            as_bool(payload, "has_retained_error", false),
        )),
        "budget_v2_fresh_plan" => Ok(wave2_budget::budget_v2_fresh_plan(
            payload.get("producer_metadata"),
            as_i64(payload, "user_id", 0),
            as_bool(payload, "canonical_private_children", false),
            payload
                .get("canonical_source_omitted")
                .and_then(Value::as_bool),
            as_bool(payload, "canonical_projection_normalized", false),
            as_bool(payload, "projection_changed", false),
            as_usize(payload, "canonical_parts_len", 0),
            as_bool(payload, "canonical_requires_reference", false),
            as_str(payload, "canonical_exec_status"),
        )),
        "budget_v2_prepare_view" => Ok(wave2_budget::budget_v2_prepare_view(
            payload.get("recovery_policy"),
            payload.get("content").unwrap_or(&Value::Null),
            as_bool(payload, "is_trusted_envelope", false),
            payload.get("error_message").and_then(Value::as_str),
            payload.get("error_code").and_then(Value::as_str),
        )),
        "budget_v2_classify_and_plan" => Ok(wave2_budget::budget_v2_classify_and_plan(payload)),
        "budget_v2_prepare_round_fit_full" => Ok(wave2_budget::budget_v2_prepare_round_fit_full(
            as_str(payload, "content"),
            as_bool(payload, "trusted_envelope", false),
            payload.get("declared"),
            payload.get("canonical_exec_status").and_then(Value::as_str),
            as_i64(payload, "observed_at_ms", 0),
            as_bool(payload, "retention_attempted", false),
        )),
        "budget_v2_round_fit_after_artifact" => {
            Ok(wave2_budget::budget_v2_round_fit_after_artifact(
                as_str(payload, "tool_name"),
                as_bool(payload, "require_retention", false),
                as_str(payload, "artifact_ref"),
                as_bool(payload, "wants_source_recovery", false),
                payload.get("source_arguments"),
                as_bool(payload, "has_supplied_error_recovery", false),
                as_str(payload, "base_summary"),
                as_bool(payload, "failed_execution", false),
                as_str(payload, "recovery_policy"),
                as_bool(payload, "has_retained_error", false),
                as_bool(payload, "is_file_read_proj", false),
                as_i64(payload, "result_limit", 0),
            ))
        }
        "budget_v2_reclaim_step" => Ok(wave2_budget::budget_v2_reclaim_step(payload)),

        // ── Wave 2: Summary, Routing, Input, Transport, Budget, Cost, Failure ─
        "summary_initial_route_gate" => {
            Ok(wave2_summary_routing::summary_initial_route_gate(payload))
        }
        "summary_plan_reroute_decision" => Ok(
            wave2_summary_routing::summary_plan_reroute_decision(payload),
        ),
        "summary_apply_qualified_main" => {
            Ok(wave2_summary_routing::summary_apply_qualified_main(payload))
        }
        "summary_handle_local_prep_error" => Ok(
            wave2_summary_routing::summary_handle_local_prep_error(payload),
        ),
        "summary_finalize_output_verdict" => Ok(
            wave2_summary_routing::summary_finalize_output_verdict(payload),
        ),
        "routing_evaluate_main_bucket" => {
            Ok(wave2_summary_routing::routing_evaluate_main_bucket(payload))
        }
        "routing_resolve_legacy_fallback" => Ok(
            wave2_summary_routing::routing_resolve_legacy_fallback(payload),
        ),
        "routing_qualify_exhausted_main" => Ok(
            wave2_summary_routing::routing_qualify_exhausted_main(payload),
        ),
        "routing_absent_legacy_main_check" => Ok(
            wave2_summary_routing::routing_absent_legacy_main_check(payload),
        ),
        "routing_aux_filter_and_aa" => {
            Ok(wave2_summary_routing::routing_aux_filter_and_aa(payload))
        }
        "routing_aux_select_and_finalize" => Ok(
            wave2_summary_routing::routing_aux_select_and_finalize(payload),
        ),
        "summary_input_prepare_continuity_and_budget" => {
            wave2_summary_routing::summary_input_prepare_continuity_and_budget(payload)
                .map_err(RpcError::value)
        }
        "summary_input_next_pass" => {
            wave2_summary_routing::summary_input_next_pass(payload).map_err(RpcError::value)
        }
        "summary_input_archived_prior_receipt" => Ok(
            wave2_summary_routing::summary_input_archived_prior_receipt(payload),
        ),
        "summary_transport_prepare_dispatch" => Ok(
            wave2_summary_routing::summary_transport_prepare_dispatch(payload),
        ),
        "summary_transport_finish_stream" => Ok(
            wave2_summary_routing::summary_transport_finish_stream(payload),
        ),
        "summary_budget_validate_and_project" => Ok(
            wave2_summary_routing::summary_budget_validate_and_project(payload),
        ),
        "summary_budget_is_bounded" => Ok(Value::Bool(
            wave2_summary_routing::summary_budget_is_bounded(
                payload.get("task"),
                as_bool(payload, "is_child_invocation", false),
            ),
        )),
        "summary_cost_validate_and_aggregate" => Ok(
            wave2_summary_routing::summary_cost_validate_and_aggregate(as_slice(payload, "rows")),
        ),
        "summary_failure_reconstruct_check" => Ok(
            wave2_summary_routing::summary_failure_reconstruct_check(payload),
        ),

        // ── Wave 2: Admission, Resume & Projection ──────────────────────
        "admission_eval_initial_gate" => {
            Ok(wave2_admission_resume::admission_eval_initial_gate(payload))
        }
        "admission_plan_summary_dispatch" => Ok(
            wave2_admission_resume::admission_plan_summary_dispatch(payload),
        ),
        "admission_extract_failure_and_decide" => {
            Ok(wave2_admission_resume::admission_extract_failure_and_decide(payload))
        }
        "resume_build_witness" => Ok(wave2_admission_resume::resume_build_witness(payload)),
        "resume_select_retained_text_archive" => Ok(
            wave2_admission_resume::resume_select_retained_text_archive(payload),
        ),
        "resume_prepare_suspended_checkpoint" => Ok(
            wave2_admission_resume::resume_prepare_suspended_checkpoint(payload),
        ),
        "resume_merge_fresh_tail" => Ok(wave2_admission_resume::resume_merge_fresh_tail(payload)),
        "resume_build_report_event" => {
            Ok(wave2_admission_resume::resume_build_report_event(payload))
        }
        "admission_resolve_budget_plan" => {
            wave2_admission_resume::admission_resolve_budget_plan(payload).map_err(RpcError::value)
        }
        "admission_build_budget_decision" => Ok(
            wave2_admission_resume::admission_build_budget_decision(payload),
        ),
        "projection_retained_and_log" => {
            Ok(wave2_admission_resume::projection_retained_and_log(payload))
        }

        // ── Wave 2: Pressure, Source Plan, Pipeline, Archive, Reactive, L1, Misc ─
        "pressure_plan_retain_batch" => Ok(wave2_steps_misc::pressure_plan_retain_batch(
            as_slice(payload, "messages"),
            as_bool(payload, "aborted", false),
            as_slice(payload, "rows"),
            as_i64(payload, "target_tokens", 0),
            as_i64(payload, "schema_tokens", 0),
        )),
        "pressure_apply_retained_batch" => {
            let empty = Map::new();
            let reduced = payload
                .get("reduced_contents")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let origin = payload
                .get("origin_status")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            wave2_steps_misc::pressure_apply_retained_batch(
                as_slice(payload, "messages"),
                reduced,
                origin,
            )
            .map_err(RpcError::value)
        }
        "pressure_plan_l1_options" => Ok(wave2_steps_misc::pressure_plan_l1_options(
            as_slice(payload, "messages"),
            as_i64(payload, "total_tokens", 0),
            as_i64(payload, "target_tokens", 0),
            as_i64(payload, "schema_tokens", 0),
            as_bool(payload, "aborted", false),
            as_bool(payload, "mandatory", false),
            as_i64(payload, "micro_hot_tail_tokens", 48_000),
        )),
        "source_plan_partition" => wave2_steps_misc::source_plan_partition(
            as_slice(payload, "messages"),
            as_usize(payload, "boundary", 0),
            &as_usize_vec(payload, "recent_indices"),
            &as_usize_vec(payload, "cold_indices"),
            &as_usize_vec(payload, "protected_skill_indices"),
            payload
                .get("anchor_idx")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            as_str(payload, "handoff_phase"),
            as_str(payload, "recent_files_block"),
            as_str(payload, "turn_diff_block"),
            as_str(payload, "task_model"),
            as_i64(payload, "tokens_before", 0),
            as_str(payload, "log_prefix"),
            payload.get("dispatch_target").and_then(Value::as_i64),
            as_i64(payload, "summary_max_tokens", prompt::SUMMARY_MAX_TOKENS),
            as_i64(payload, "summary_dispatch_max_tokens", 4096),
            payload.get("continuity_text").and_then(Value::as_str),
        )
        .map_err(RpcError::value),
        "source_plan_fold_continuity" => Ok(wave2_steps_misc::source_plan_fold_continuity(
            payload.get("state").unwrap_or(&Value::Null),
            as_usize(payload, "allowance", 0),
            as_str(payload, "log_prefix"),
        )),
        "pipeline_post_stage_plan" => Ok(wave2_steps_misc::pipeline_post_stage_plan(
            payload.get("task"),
            as_i64(payload, "saved", 0),
            as_bool(payload, "compacted", false),
            as_i64(payload, "adv_saved", 0),
            as_str(payload, "conv_id"),
            payload.get("post_l2_tokens").and_then(Value::as_i64),
            payload.get("l2_measurement"),
            payload.get("l1_cfg"),
        )),
        "pipeline_request_size_event" => Ok(wave2_steps_misc::pipeline_request_size_event(
            payload.get("pending").unwrap_or(&Value::Null),
            as_str(payload, "conv_id"),
            as_i64(payload, "tokens_after", 0),
            as_str(payload, "method"),
            as_usize(payload, "msgs_after", 0),
            as_i64(payload, "ts", 0),
        )),
        "pipeline_recompose_args" => Ok(wave2_steps_misc::pipeline_recompose_args(
            payload.get("task"),
        )),
        "step_toolresults_disk_archive_record" => Ok(
            wave2_steps_misc::step_toolresults_disk_archive_record(payload),
        ),
        "receipt_summary_usage_details" => Ok(wave2_steps_misc::receipt_summary_usage_details(
            payload.get("normalized"),
            payload.get("input_tokens"),
        )),
        "archive_build_cancel_payload" => Ok(wave2_steps_misc::archive_build_cancel_payload(
            as_str(payload, "archive_id"),
            as_slice(payload, "messages"),
            as_str(payload, "conv_id"),
            as_str(payload, "trigger"),
            as_i64(payload, "round_num", 0),
            as_i64(payload, "tokens_before", 0),
            as_usize(payload, "msgs_before", 0),
            payload.get("summary_usage"),
            payload.get("summary_duration_ms"),
            payload.get("usage_details"),
            payload.get("cost_details"),
        )),
        "archive_build_fail_payload" => Ok(wave2_steps_misc::archive_build_fail_payload(
            payload.get("archive_id"),
            as_str(payload, "conv_id"),
            payload.get("meta"),
        )),
        "archive_prepare_transcript_meta" => Ok(wave2_steps_misc::archive_prepare_transcript_meta(
            payload.get("task"),
            as_str(payload, "conv_id"),
            as_usize(payload, "messages_len", 0),
            as_str(payload, "trigger"),
            as_i64(payload, "round_num", 0),
            as_i64(payload, "tokens_before", 0),
            as_i64(payload, "tokens_after", 0),
            as_i64(payload, "msgs_before", 0),
            as_i64(payload, "msgs_after", 0),
            as_str(payload, "reason"),
            payload.get("receipt"),
            payload.get("archive_id"),
            payload.get("boundary"),
            as_i64(payload, "ts", 0),
        )),
        "anchor_split_cold_rounds" => {
            let costs_vec: Option<Vec<i64>> = payload
                .get("round_costs")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_i64().unwrap_or(0)).collect());
            Ok(wave2_steps_misc::anchor_split_cold_rounds(
                as_slice(payload, "rounds"),
                as_usize(payload, "hot_rounds", anchor::INTRA_TURN_HOT_ROUNDS),
                payload.get("hot_budget_tokens").and_then(Value::as_i64),
                as_i64(payload, "base_tokens", 0),
                costs_vec.as_deref(),
            ))
        }
        "reactive_post_phase3_plan" => Ok(wave2_steps_misc::reactive_post_phase3_plan(
            as_i64(payload, "usable_context", 0),
            as_bool(payload, "preserve_source", false),
            as_bool(payload, "over_wire", false),
            as_bool(payload, "compacted", false),
            as_i64(payload, "wire_after_phases", 0),
            as_i64(payload, "wire_soft_limit", 0),
            payload.get("reported_tokens").and_then(Value::as_i64),
            as_str(payload, "pfx"),
        )),
        "reactive_build_settlement_payload" => {
            Ok(wave2_steps_misc::reactive_build_settlement_payload(
                payload.get("archive_id"),
                as_bool(payload, "phase3_updated_archive", false),
                as_bool(payload, "preserve_source", false),
                as_bool(payload, "compacted", false),
                as_str(payload, "conv_id"),
                as_str(payload, "archive_scope"),
                as_str(payload, "task_conv_id"),
                as_i64(payload, "round_num", 0),
                as_i64(payload, "tokens_before", 0),
                as_i64(payload, "tokens_after", 0),
                as_usize(payload, "msgs_before", 0),
                as_usize(payload, "msgs_after", 0),
                as_i64(payload, "wire_before", 0),
                as_i64(payload, "wire_after", 0),
                as_i64(payload, "stripped_images", 0),
                as_i64(payload, "truncated_chars", 0),
                as_i64(payload, "dropped_messages", 0),
                as_str(payload, "pre_reason"),
                payload.get("summary_meta"),
                payload.get("usage_details"),
                payload.get("cost_details"),
                payload.get("accepted_receipt"),
                as_str(payload, "pfx"),
            ))
        }
        "faithful_hermes_plan" => Ok(wave2_steps_misc::faithful_hermes_plan(
            as_slice(payload, "messages"),
            as_i64(payload, "ctx_len", 0),
            as_i64(payload, "total", 0),
            as_str(payload, "prev_summary"),
            as_str(payload, "conv_id"),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
        )),
        "faithful_opencode_plan" => Ok(wave2_steps_misc::faithful_opencode_plan(
            as_slice(payload, "messages"),
            as_i64(payload, "ctx_len", 0),
            as_i64(payload, "max_output_tokens", 0),
            as_i64(payload, "total", 0),
            as_str(payload, "prev_summary"),
            as_str(payload, "conv_id"),
            as_usize(payload, "cache_prefix_count", 0),
            as_bool(payload, "ignore_cache_prefix", false),
        )),
        "persist_plan_dispatch" => Ok(wave2_steps_misc::persist_plan_dispatch(
            as_str(payload, "content"),
            as_str(payload, "tool_name"),
            as_str(payload, "tool_use_id"),
            as_str(payload, "conv_id"),
            as_str(payload, "persist_dir_base"),
            as_usize(payload, "preview_chars", persist::PERSIST_PREVIEW_CHARS),
            as_usize(payload, "max_chars_for_tool", 60_000),
        )),
        "layer1_build_stamp_event" => Ok(wave2_steps_misc::layer1_build_stamp_event(
            payload.get("msg").unwrap_or(&Value::Null),
            as_i64(payload, "before_chars", 0),
            as_i64(payload, "after_chars", 0),
            payload.get("round_entry"),
            payload.get("tool_tokens").and_then(Value::as_i64),
        )),
        "layer1_resolve_prefix_plan" => Ok(wave2_steps_misc::layer1_resolve_prefix_plan(
            payload.get("task_config"),
            as_usize(payload, "messages_len", 0),
            as_str(payload, "conv_id"),
            as_bool(payload, "ignore_cache_prefix", false),
            as_bool(payload, "dry_run", false),
            as_i64(payload, "idle_activity", 0),
            as_bool(payload, "route_cache_cold", false),
            as_usize(payload, "sent_count", 0),
            payload.get("explicit_steps"),
            as_bool(payload, "enable_paired", false),
            as_bool(payload, "enable_assistant", false),
            payload.get("sent_step_verdict"),
            payload
                .get("step_start")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            payload.get("before_tokens").and_then(Value::as_i64),
            payload.get("after_tokens").and_then(Value::as_i64),
        )),
        "layer1_post_compact_plan" => Ok(wave2_steps_misc::layer1_post_compact_plan(
            as_str(payload, "task_id"),
            as_str(payload, "conv_id"),
            as_bool(payload, "aborted", false),
            as_i64(payload, "idle_activity", 0),
            as_bool(payload, "cold_route", false),
            as_i64(payload, "tokens_saved", 0),
            as_i64(payload, "emitted_count", 0),
            as_i64(payload, "failed_count", 0),
            as_f64(payload, "event_ms", 0.0),
            as_f64(payload, "total_ms", 0.0),
        )),
        "steps_plan_grants" => {
            let step_names: Vec<String> = as_slice(payload, "step_names")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            let empty = Map::new();
            let registry = payload
                .get("registry")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let allow_kinds: Vec<String> = as_slice(payload, "allow_kinds")
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            Ok(Value::Array(wave2_steps_misc::steps_plan_grants(
                &step_names,
                registry,
                &allow_kinds,
                as_bool(payload, "allow_llm", false),
            )))
        }
        "advanced_prepare_summarize_call" => {
            Ok(wave2_steps_misc::advanced_prepare_summarize_call(payload))
        }
        "l2_preparation_steps" => Ok(wave2_steps_misc::l2_preparation_steps(payload.get("task"))),
        "lifecycle_validate_marker" => Ok(wave2_steps_misc::lifecycle_validate_marker(
            as_str(payload, "kind"),
            payload.get("value").unwrap_or(&Value::Null),
        )),
        "coverage_compute_cursor" => Ok(wave2_steps_misc::coverage_compute_cursor(
            payload.get("coverage").unwrap_or(&Value::Null),
            as_bool(payload, "anchor_is_user", false),
            payload.get("turn_row"),
        )),

        other => Err(RpcError::value(format!(
            "unknown tofu-compaction op: {other}"
        ))),
    }
}
