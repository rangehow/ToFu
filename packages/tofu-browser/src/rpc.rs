//! JSONL RPC state and operation dispatcher for `tofu-browser`.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::access;
use crate::adapters_workflows;
use crate::advanced;
use crate::authenticated_read;
use crate::availability;
use crate::content;
use crate::content_contract::{self, JsonReadSource, ReadTarget};
use crate::cookie_capture;
use crate::data_islands;
use crate::devtools;
use crate::dispatch::{self, StickyClientCache};
use crate::display;
use crate::download_target;
use crate::element_receipt;
use crate::error::BrowserError;
use crate::fetch::{self, FallbackTracker};
use crate::file_transfer::{self, TransferStoreInstance};
use crate::handlers;
use crate::log_safety;
use crate::media;
use crate::network_evidence;
use crate::page;
use crate::presentation;
use crate::preview;
use crate::protocol;
use crate::read_pipeline;
use crate::research;
use crate::resolve::{self, WorkTabCache};
use crate::site_observations;
use crate::stateful_ops::{self, PollAdmissionInstance, SitePacingState};
use crate::tab_titles::TabTitleCache;
use crate::url_util;

/// Persistent in-memory state held across calls in `tofu-browser-cli jsonl`.
#[derive(Default)]
pub struct RpcState {
    next_handle: u64,
    pub ft_stores: HashMap<u64, TransferStoreInstance>,
    pub poll_admissions: HashMap<u64, PollAdmissionInstance>,
    pub fallback_tracker: FallbackTracker,
    pub tab_titles: TabTitleCache,
    pub site_pacing: SitePacingState,
    pub work_tabs: WorkTabCache,
    pub sticky_clients: StickyClientCache,
}

impl RpcState {
    pub fn new() -> Self {
        Self {
            next_handle: 1,
            ft_stores: HashMap::new(),
            poll_admissions: HashMap::new(),
            fallback_tracker: FallbackTracker::new(),
            tab_titles: TabTitleCache::new(),
            site_pacing: SitePacingState::new(),
            work_tabs: WorkTabCache::new(),
            sticky_clients: StickyClientCache::new(),
        }
    }

    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.saturating_add(1);
        h
    }
}

fn s<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_s<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn i64_val(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn usize_val(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn f64_val(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn bool_val(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn handle_val(payload: &Value, key: &str) -> Result<u64, BrowserError> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| BrowserError::value_error(format!("Missing integer handle '{key}'")))
}

fn string_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn value_slice<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn allowed_map_from_payload(payload: &Value, key: &str) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            out.insert(k.clone(), v.as_bool().unwrap_or(false));
        }
    }
    out
}

fn string_map_from_payload(payload: &Value, key: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(sv) = v.as_str() {
                out.insert(k.clone(), sv.to_owned());
            }
        }
    }
    out
}

fn i64_string_map_from_payload(payload: &Value, key: &str) -> HashMap<i64, String> {
    let mut out = HashMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let (Ok(idx), Some(sv)) = (k.parse::<i64>(), v.as_str()) {
                out.insert(idx, sv.to_owned());
            }
        }
    }
    out
}

fn check_allowed_from_map(map: &HashMap<String, bool>, has_map: bool, url: &str) -> bool {
    if !has_map {
        return true;
    }
    if let Some(&b) = map.get(url) {
        return b;
    }
    let dom = url_util::normalize_domain(url);
    if !dom.is_empty() {
        if let Some(&b) = map.get(&dom) {
            return b;
        }
    }
    false
}

fn wrap_ft_result(res: Result<Value, (BrowserError, Vec<String>)>) -> Value {
    match res {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err((err, unlink_paths)) => json!({
            "ok": false,
            "error": Value::Object(err.to_response_map()),
            "unlink_paths": unlink_paths,
        }),
    }
}

/// Dispatch a single named RPC operation against `RpcState`.
pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, BrowserError> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-browser",
            "version": crate::VERSION,
            "protocol_version": protocol::PROTOCOL_VERSION,
        })),

        // ── URL / domain / log safety ─────────────────────────────────────────
        "normalize_domain" => Ok(Value::String(url_util::normalize_domain(s(
            payload, "value",
        )))),
        "domain_matches" => Ok(Value::Bool(url_util::domain_matches(
            s(payload, "host"),
            s(payload, "rule"),
        ))),
        "matches_site_domain" => Ok(Value::Bool(url_util::matches_site_domain(
            s(payload, "url"),
            &string_vec(payload, "domains"),
        ))),
        "url_for_log" => Ok(Value::String(log_safety::url_for_log(s(payload, "value")))),
        "text_for_log" => Ok(Value::String(log_safety::text_for_log(
            s(payload, "value"),
            usize_val(payload, "max_chars", 200),
        ))),

        // ── Protocol & capabilities ───────────────────────────────────────────
        "protocol_normalize_version" => {
            let v = protocol::normalize_protocol_version(payload.get("value"))?;
            Ok(json!(v))
        }
        "protocol_normalize_capabilities" => {
            let caps = protocol::normalize_capabilities(
                payload.get("values"),
                payload.get("protocol_version"),
            )?;
            Ok(json!(caps))
        }
        "protocol_client_snapshot" => {
            protocol::client_protocol_snapshot(s(payload, "client_id"), payload.get("row"))
        }
        "protocol_check_capabilities" => {
            let info = payload.get("info").unwrap_or(&Value::Null);
            let required = string_vec(payload, "required");
            protocol::check_capabilities(info, &required)?;
            Ok(Value::Bool(true))
        }

        // ── Access policy & site scope ────────────────────────────────────────
        "access_extract_policy" => Ok(access::extract_access_policy(
            payload.get("store_data").unwrap_or(&Value::Null),
            s(payload, "user_id"),
        )),
        "access_is_read_allowed" => Ok(Value::Bool(access::is_read_allowed_against(
            payload.get("policy").unwrap_or(&Value::Null),
            s(payload, "url_or_domain"),
        ))),
        "access_has_write_grant" => Ok(Value::Bool(access::has_write_grant_against(
            payload.get("policy").unwrap_or(&Value::Null),
            s(payload, "url_or_domain"),
            s(payload, "client_id"),
            s(payload, "profile"),
        ))),
        "access_mutate_touch_write_grant" => Ok(access::mutate_touch_write_grant(
            payload.get("store_data").unwrap_or(&Value::Null),
            s(payload, "user_id"),
            s(payload, "host"),
            s(payload, "client_id"),
            s(payload, "profile"),
            f64_val(payload, "now", 0.0),
        )),
        "access_mutate_replace_read_denials" => {
            let (updated, count) = access::mutate_replace_read_denials(
                payload.get("store_data").unwrap_or(&Value::Null),
                s(payload, "user_id"),
                &string_vec(payload, "domains"),
            );
            Ok(json!({ "store_data": updated, "count": count }))
        }
        "access_mutate_grant_write" => {
            let (updated, normalized) = access::mutate_grant_write(
                payload.get("store_data").unwrap_or(&Value::Null),
                s(payload, "user_id"),
                s(payload, "domain"),
                s(payload, "client_id"),
                s(payload, "profile"),
                s(payload, "granted_by"),
                f64_val(payload, "now", 0.0),
            )?;
            Ok(json!({ "store_data": updated, "domain": normalized }))
        }
        "access_mutate_revoke_write" => {
            let (updated, normalized) = access::mutate_revoke_write(
                payload.get("store_data").unwrap_or(&Value::Null),
                s(payload, "user_id"),
                s(payload, "domain"),
                s(payload, "client_id"),
                s(payload, "profile"),
            );
            Ok(json!({ "store_data": updated, "domain": normalized }))
        }
        "access_mutate_replace_write_grants" => {
            let (updated, count) = access::mutate_replace_write_grants(
                payload.get("store_data").unwrap_or(&Value::Null),
                s(payload, "user_id"),
                payload.get("grants").unwrap_or(&Value::Null),
                s(payload, "granted_by"),
                f64_val(payload, "now", 0.0),
            )?;
            Ok(json!({ "store_data": updated, "count": count }))
        }
        "access_summarize_parameters" => Ok(access::summarize_parameters(payload.get("params"))),
        "access_tool_requires_write" => Ok(Value::Bool(access::browser_tool_requires_write(
            s(payload, "fn_name"),
            payload.get("fn_args"),
        ))),
        "access_tool_domain_direct" => Ok(
            match access::browser_tool_domain_direct(s(payload, "fn_name"), payload.get("fn_args"))
            {
                Some(d) => Value::String(d),
                None => Value::Null,
            },
        ),
        "access_tool_domain_from_tabs" => Ok(Value::String(access::browser_tool_domain_from_tabs(
            payload.get("tabs").unwrap_or(&Value::Null),
            payload.get("tab_id"),
        ))),
        "access_devtools_source_url" => Ok(
            match access::devtools_source_url(s(payload, "fn_name"), payload.get("fn_args")) {
                Some(u) => Value::String(u),
                None => Value::Null,
            },
        ),
        "site_scope_check" => {
            access::check_site_scope(
                s(payload, "url"),
                &string_vec(payload, "domains"),
                s(payload, "site"),
                s(payload, "login_url"),
                bool_val(payload, "redirect", false),
            )?;
            Ok(Value::Bool(true))
        }

        // ── Content contract ──────────────────────────────────────────────────
        "content_contract_parse_read_target" => {
            let target = ReadTarget::from_value(payload.get("value"))?;
            Ok(target.to_json())
        }
        "content_contract_budget" => {
            let budget = content_contract::content_budget(
                payload.get("value"),
                i64_val(payload, "default", 80_000),
            )?;
            Ok(json!(budget))
        }
        "content_contract_http_origin" => {
            let (scheme, host, port) = content_contract::http_origin(s(payload, "url"))?;
            Ok(json!([scheme, host, port]))
        }
        "content_contract_parse_json_read_source" => {
            let src = JsonReadSource::from_value(
                payload.get("value").unwrap_or(&Value::Null),
                s(payload, "expected_document_url"),
            )?;
            Ok(src.to_json())
        }
        "content_contract_schemas" => Ok(content_contract::content_contract_schemas()),

        // ── Network evidence & redaction ──────────────────────────────────────
        "ne_character_budget" => Ok(json!(network_evidence::character_budget(
            payload.get("value")
        ))),
        "ne_truncate_text" => Ok(Value::String(network_evidence::truncate_text(
            s(payload, "text"),
            usize_val(payload, "limit", 0),
        ))),
        "ne_is_sensitive_key" => Ok(Value::Bool(network_evidence::is_sensitive_key(s(
            payload, "key",
        )))),
        "ne_redact_text" => Ok(Value::String(network_evidence::redact_text(s(
            payload, "value",
        )))),
        "ne_secret_shape_findings" => {
            let findings = network_evidence::secret_shape_findings(s(payload, "text"));
            Ok(Value::Array(
                findings
                    .into_iter()
                    .map(|(label, pos)| json!([label, pos]))
                    .collect(),
            ))
        }
        "ne_redact_json" => Ok(network_evidence::redact_json(
            payload.get("value").unwrap_or(&Value::Null),
            usize_val(payload, "max_string_chars", 2_000),
        )),
        "ne_redact_url" => Ok(Value::String(network_evidence::redact_url(
            payload.get("url"),
        ))),
        "ne_shape_counts" => {
            let (items, fields, truncated) =
                network_evidence::shape_counts(payload.get("value").unwrap_or(&Value::Null));
            Ok(json!([items, fields, truncated]))
        }
        "ne_score_response" => {
            let empty_map = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let body = payload.get("body").unwrap_or(&Value::Null);
            let counts = match payload.get("counts").and_then(Value::as_array) {
                Some(arr) if arr.len() >= 3 => (
                    arr[0].as_i64().unwrap_or(0),
                    arr[1].as_i64().unwrap_or(0),
                    arr[2].as_bool().unwrap_or(false),
                ),
                _ => network_evidence::shape_counts(body),
            };
            Ok(json!(network_evidence::score_response(row, body, counts)))
        }
        "ne_infer_shape" => Ok(Value::Object(network_evidence::infer_shape(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "ne_render_shape" => Ok(Value::String(network_evidence::render_shape(
            payload.get("shape"),
        ))),
        "ne_endpoint_key" => {
            let empty_map = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::String(network_evidence::endpoint_key(row)))
        }
        "ne_merge_page_and_network" => Ok(Value::String(network_evidence::merge_page_and_network(
            s(payload, "page_text"),
            s(payload, "network_text"),
            usize_val(payload, "max_chars", 80_000),
        ))),
        "ne_response_url_scheme_ok" => Ok(Value::Bool(network_evidence::response_url_scheme_ok(
            s(payload, "url"),
        ))),
        "ne_inventory" => {
            let allowed_map = allowed_map_from_payload(payload, "allowed_map");
            Ok(network_evidence::inventory_network_evidence(
                payload.get("payload").unwrap_or(&Value::Null),
                i64_val(payload, "max_entries", 48),
                value_slice(payload, "accepted_items"),
                &allowed_map,
            ))
        }
        "ne_project_business_records" => {
            Ok(Value::Array(network_evidence::project_business_records(
                payload.get("receipt").unwrap_or(&Value::Null),
                payload.get("limit"),
            )))
        }

        // ── Content extraction & rendering ────────────────────────────────────
        "content_extract_candidate_urls" => Ok(json!(content::extract_candidate_urls(
            payload.get("payload").unwrap_or(&Value::Null)
        ))),
        "content_collect" => {
            let target = ReadTarget::from_value(payload.get("target"))?;
            let has_map = payload
                .get("allowed_map")
                .and_then(Value::as_object)
                .is_some();
            let allowed_map = allowed_map_from_payload(payload, "allowed_map");
            let representation = opt_s(payload, "representation").unwrap_or("summary");
            let observe_network = bool_val(payload, "observe_network", true);
            let (receipt, dom, accepted_items) = content::collect_content(
                payload.get("payload").unwrap_or(&Value::Null),
                &target,
                representation,
                observe_network,
                &|u| check_allowed_from_map(&allowed_map, has_map, u),
            );
            Ok(json!({
                "receipt": receipt,
                "dom": dom,
                "accepted_items": accepted_items,
            }))
        }
        "content_render" => Ok(Value::String(content::render_content(
            payload.get("receipt").unwrap_or(&Value::Null),
        ))),
        "content_clean_text" => Ok(Value::String(content::clean_text(s(payload, "text")))),
        "content_http_error_document" => Ok(
            match content::http_error_document(s(payload, "title"), s(payload, "dom")) {
                Some(code) => json!(code),
                None => Value::Null,
            },
        ),
        "content_authentication_gate" => {
            Ok(Value::Bool(content::authentication_gate(s(payload, "url"))))
        }
        "content_observed_url" => {
            let has_map = payload
                .get("allowed_map")
                .and_then(Value::as_object)
                .is_some();
            let allowed_map = allowed_map_from_payload(payload, "allowed_map");
            Ok(Value::String(content::observed_url_with_policy(
                payload.get("value"),
                s(payload, "page"),
                &|u| check_allowed_from_map(&allowed_map, has_map, u),
            )))
        }

        // ── Data islands ──────────────────────────────────────────────────────
        "data_islands_script" => Ok(Value::String(data_islands::data_islands_script())),
        "data_islands_parse_flight_rows" => {
            let rows = data_islands::parse_flight_rows(s(payload, "text"));
            Ok(Value::Array(
                rows.into_iter()
                    .map(|(rid, tag, data)| json!([rid, tag, data]))
                    .collect(),
            ))
        }
        "data_islands_parse" => Ok(data_islands::parse_islands(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "page_url"),
        )),
        "data_islands_with_islands" => Ok(data_islands::with_islands(
            payload.get("payload").unwrap_or(&Value::Null),
            payload.get("read").unwrap_or(&Value::Null),
        )),
        "data_islands_render_note" => Ok(Value::String(data_islands::render_islands_note(
            payload.get("read").unwrap_or(&Value::Null),
        ))),
        "data_islands_render_report" => {
            let target = ReadTarget::from_value(payload.get("target"))?;
            Ok(Value::String(data_islands::render_islands_report(
                payload.get("read").unwrap_or(&Value::Null),
                payload.get("receipt").unwrap_or(&Value::Null),
                &target,
            )))
        }

        // ── Media inventory ───────────────────────────────────────────────────
        "media_script" => Ok(Value::String(media::media_inventory_script())),
        "media_extract_urls" => Ok(json!(media::extract_media_urls(
            payload.get("result").unwrap_or(&Value::Null)
        ))),
        "media_accept_inventory" => {
            let has_map = payload
                .get("allowed_map")
                .and_then(Value::as_object)
                .is_some();
            let allowed_map = allowed_map_from_payload(payload, "allowed_map");
            Ok(media::accept_media_inventory(
                payload.get("result").unwrap_or(&Value::Null),
                &|u| check_allowed_from_map(&allowed_map, has_map, u),
            ))
        }
        "media_render_inventory" => Ok(Value::String(media::render_media_inventory(
            payload.get("inventory").unwrap_or(&Value::Null),
            payload.get("tab_id").unwrap_or(&Value::Null),
        ))),

        // ── Presentation safety ───────────────────────────────────────────────
        "presentation_validate_display_url" => Ok(Value::Bool(presentation::validate_display_url(
            payload.get("owner_user_id"),
            payload.get("raw_url"),
        ))),
        "presentation_url" => Ok(Value::String(presentation::presentation_url(
            s(payload, "source"),
            bool_val(payload, "has_known", false),
        ))),
        "presentation_extract_candidates" => Ok(json!(
            presentation::extract_presentation_decoded_candidates(s(payload, "source"))
        )),
        "presentation_text" => {
            let known_map = string_map_from_payload(payload, "known_map");
            Ok(Value::String(presentation::presentation_text(
                s(payload, "source"),
                bool_val(payload, "has_known", false),
                &known_map,
            )))
        }
        "presentation_content" => {
            let known_map = string_map_from_payload(payload, "known_map");
            Ok(presentation::presentation_content(
                s(payload, "text"),
                bool_val(payload, "has_known", false),
                &known_map,
            ))
        }

        // ── Advanced form-fill / menu / snapshots / tool defs ─────────────────
        "advanced_fill_form_template" => {
            Ok(Value::String(advanced::fill_form_page_script_template()))
        }
        "advanced_tag_file_template" => {
            Ok(Value::String(advanced::tag_file_inputs_script_template()))
        }
        "advanced_compile_plan_fields" => Ok(Value::Array(advanced::compile_plan_fields(
            value_slice(payload, "fields"),
        ))),
        "advanced_build_tag_file_script" => Ok(Value::String(advanced::build_tag_file_script(
            value_slice(payload, "tag_targets"),
        ))),
        "advanced_build_fill_form_script" => Ok(advanced::build_fill_form_script(
            value_slice(payload, "script_fields"),
            f64_val(payload, "field_delay", 0.08),
            f64_val(payload, "timeout", 60.0),
            s(payload, "submit_selector"),
            s(payload, "submit_text"),
            bool_val(payload, "has_pre_failures", false),
        )),
        "advanced_reconcile_fill_form" => {
            let pre_failures = i64_string_map_from_payload(payload, "pre_failures");
            Ok(advanced::reconcile_fill_form_result(
                value_slice(payload, "plan_fields"),
                payload.get("page").unwrap_or(&Value::Null),
                &pre_failures,
                s(payload, "submit_selector"),
                s(payload, "submit_text"),
                opt_s(payload, "snapshot_path"),
                f64_val(payload, "elapsed_ms", 0.0),
            ))
        }
        "advanced_match_menu_item" => Ok(advanced::match_menu_item(
            value_slice(payload, "elements"),
            s(payload, "needle"),
        )),
        "advanced_sanitize_snapshot_owner" => Ok(Value::String(advanced::sanitize_snapshot_owner(
            s(payload, "owner"),
        ))),
        "advanced_tool_definitions" => Ok(advanced::advanced_tool_definitions()),
        "advanced_validate_upload_size" => Ok(
            match advanced::validate_upload_size(
                s(payload, "basename"),
                i64_val(payload, "size", 0),
            ) {
                Some(msg) => Value::String(msg),
                None => Value::Null,
            },
        ),
        "advanced_classify_tag_results" => Ok(Value::Object(advanced::classify_tag_results(
            value_slice(payload, "tag_targets"),
            payload.get("tag_page").unwrap_or(&Value::Null),
            opt_s(payload, "tag_error"),
        ))),
        "advanced_fill_failure" => Ok(advanced::fill_failure(
            s(payload, "shape"),
            usize_val(payload, "total", 0),
            payload.get("elapsed_ms").and_then(Value::as_f64),
        )),

        // ── File transfer state machine & helpers ─────────────────────────────
        "ft_positive_owner" => Ok(Value::String(file_transfer::positive_owner(s(
            payload, "raw",
        ))?)),
        "ft_token_matches" => Ok(Value::Bool(file_transfer::token_matches(
            s(payload, "expected"),
            s(payload, "candidate"),
        ))),
        "ft_validate_http_url" => Ok(Value::String(file_transfer::validate_http_url(
            s(payload, "value"),
            opt_s(payload, "field_name").unwrap_or("url"),
        )?)),
        "ft_bounded_text" => Ok(Value::String(file_transfer::bounded_text(
            s(payload, "value"),
            usize_val(payload, "limit", 512),
        ))),
        "ft_content_disposition_filename" => Ok(Value::String(
            file_transfer::content_disposition_filename(s(payload, "value")),
        )),
        "ft_safe_filename_core" => Ok(Value::String(file_transfer::safe_filename_core(
            s(payload, "prefix"),
            s(payload, "id"),
            s(payload, "hint_primary"),
            s(payload, "fallback_url"),
            s(payload, "content_type"),
            opt_s(payload, "default_stem").unwrap_or("download"),
            opt_s(payload, "guessed_ext_override"),
        ))),
        "ft_plan_reclaim_staging" => Ok(file_transfer::plan_reclaim_staging(
            value_slice(payload, "entries"),
            &string_vec(payload, "protected"),
            f64_val(payload, "now", 0.0),
            f64_val(payload, "partial_ttl", 600.0),
            f64_val(payload, "committed_ttl", 14_400.0),
            i64_val(payload, "budget_bytes", 0),
            i64_val(payload, "additional_bytes", 0),
            i64_val(payload, "additional_files", 0),
        )),
        "ft_classify_fetch_file_result" => {
            file_transfer::classify_fetch_file_result(
                s(payload, "transfer_id"),
                i64_val(payload, "max_bytes", 0),
                payload.get("result").unwrap_or(&Value::Null),
                opt_s(payload, "error"),
            )?;
            Ok(Value::Bool(true))
        }
        "ft_prepare_server_stage" => file_transfer::prepare_server_stage(
            s(payload, "owner_user_id"),
            s(payload, "source_url"),
            i64_val(payload, "size_bytes", 0),
            s(payload, "content_type"),
            s(payload, "suggested_filename"),
            opt_s(payload, "guessed_ext_override"),
        ),
        "ft_prepare_fetch_file" => file_transfer::prepare_fetch_file(
            s(payload, "owner_user_id"),
            s(payload, "client_id"),
            s(payload, "url"),
            i64_val(payload, "timeout", 35),
        ),
        "ft_build_fetch_file_params" => Ok(file_transfer::build_fetch_file_params(
            s(payload, "source"),
            payload.get("transfer").unwrap_or(&Value::Null),
            i64_val(payload, "timeout_ms", 25_000),
        )),
        "ft_store_create" => {
            let ttl = i64_val(payload, "ttl_seconds", file_transfer::TRANSFER_TTL_SECONDS);
            let handle = state.alloc_handle();
            state
                .ft_stores
                .insert(handle, TransferStoreInstance::new(ttl));
            Ok(json!({ "handle": handle }))
        }
        "ft_store_drop" => {
            if let Some(h) = payload.get("handle").and_then(Value::as_u64) {
                state.ft_stores.remove(&h);
            }
            Ok(Value::Bool(true))
        }
        "ft_store_protected_paths" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            Ok(json!(store.protected_paths()))
        }
        "ft_store_sweep_expired" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            let (count, unlink_paths) = store.sweep_expired(f64_val(payload, "now", 0.0));
            Ok(json!({ "count": count, "unlink_paths": unlink_paths }))
        }
        "ft_store_new_transfer" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            store.create(
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                s(payload, "profile"),
                s(payload, "source_url"),
                payload.get("max_bytes").unwrap_or(&Value::Null),
                f64_val(payload, "now", 0.0),
                s(payload, "part_path_template"),
            )
        }
        "ft_store_authorize_info" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            Ok(wrap_ft_result(store.authorize_info(
                s(payload, "transfer_id"),
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                s(payload, "token"),
                f64_val(payload, "now", 0.0),
            )))
        }
        "ft_store_start_prepare" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            Ok(wrap_ft_result(store.start_prepare(
                s(payload, "transfer_id"),
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                s(payload, "token"),
                s(payload, "final_url"),
                payload.get("response_status").unwrap_or(&Value::Null),
                s(payload, "content_type"),
                s(payload, "content_disposition"),
                payload.get("content_length"),
                s(payload, "suggested_filename"),
                f64_val(payload, "now", 0.0),
            )))
        }
        "ft_store_start_commit" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            store.start_commit(
                s(payload, "transfer_id"),
                payload.get("metadata").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "ft_store_append_validate" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            Ok(wrap_ft_result(store.append_validate(
                s(payload, "transfer_id"),
                payload.get("sequence").unwrap_or(&Value::Null),
                i64_val(payload, "chunk_len", 0),
                s(payload, "chunk_sha256"),
                s(payload, "declared_sha256"),
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                s(payload, "token"),
                f64_val(payload, "now", 0.0),
            )))
        }
        "ft_store_append_commit" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            store.append_commit(
                s(payload, "transfer_id"),
                i64_val(payload, "seq", 0),
                i64_val(payload, "chunk_len", 0),
                s(payload, "chunk_sha256"),
            )
        }
        "ft_store_complete_prepare" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            Ok(wrap_ft_result(store.complete_prepare(
                s(payload, "transfer_id"),
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                s(payload, "token"),
                payload.get("total_bytes").unwrap_or(&Value::Null),
                payload.get("chunk_count").unwrap_or(&Value::Null),
                opt_s(payload, "guessed_ext"),
                f64_val(payload, "now", 0.0),
            )))
        }
        "ft_store_complete_commit" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            store.complete_commit(
                s(payload, "transfer_id"),
                s(payload, "final_path"),
                s(payload, "filename"),
                s(payload, "sha256_hex"),
                f64_val(payload, "now", 0.0),
            )
        }
        "ft_store_consume_lookup" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            store.consume_lookup(
                s(payload, "transfer_id"),
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
            )
        }
        "ft_store_consume_finish" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            let unlink_paths = store.consume_finish(
                s(payload, "transfer_id"),
                bool_val(payload, "denied", false),
            );
            Ok(json!({ "unlink_paths": unlink_paths }))
        }
        "ft_store_abort" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            let (aborted, unlink_paths) = store.abort(
                s(payload, "transfer_id"),
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                opt_s(payload, "token"),
                bool_val(payload, "internal", false),
            )?;
            Ok(json!({ "aborted": aborted, "unlink_paths": unlink_paths }))
        }
        "ft_store_clear_all" => {
            let h = handle_val(payload, "handle")?;
            let store = state
                .ft_stores
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown file transfer store handle"))?;
            Ok(json!({ "unlink_paths": store.clear_all() }))
        }

        // ── Download target resolution ────────────────────────────────────────
        "download_link_reader_script" => Ok(Value::String(download_target::link_reader_script(
            s(payload, "selector"),
            bool_val(payload, "exact", false),
        ))),
        "download_select_owned_client" => Ok(Value::String(download_target::select_owned_client(
            value_slice(payload, "clients"),
            s(payload, "requested_client_id"),
        )?)),
        "download_validate_target_inputs" => download_target::validate_target_inputs(
            s(payload, "owner_user_id"),
            s(payload, "text"),
            s(payload, "selector"),
        ),
        "download_check_resolved_element" => Ok(Value::String(
            download_target::check_resolved_element_for_download(
                payload.get("element").unwrap_or(&Value::Null),
                s(payload, "query"),
            )?,
        )),
        "download_classify_link_reader" => {
            Ok(Value::String(download_target::classify_link_reader_result(
                payload.get("result").unwrap_or(&Value::Null),
                opt_s(payload, "error"),
            )?))
        }
        "download_stage_error" => Err(download_target::download_stage_error(
            s(payload, "stage"),
            s(payload, "query"),
            s(payload, "note"),
            &string_vec(payload, "candidates"),
        )),

        // ── Fetch helpers & fallback tracker ──────────────────────────────────
        "fetch_document_http" => {
            let (status, retry_after) =
                fetch::browser_fetch_document_http(payload.get("result").unwrap_or(&Value::Null));
            Ok(json!([status, retry_after]))
        }
        "fetch_failure_reason" => Ok(Value::String(
            fetch::browser_command_failure_reason(opt_s(payload, "error")).to_owned(),
        )),
        "fetch_record_fallback" => {
            state.fallback_tracker.record(
                s(payload, "url"),
                bool_val(payload, "ok", false),
                s(payload, "client_id"),
                s(payload, "owner_user_id"),
                s(payload, "detail"),
                f64_val(payload, "now", 0.0),
            );
            Ok(Value::Bool(true))
        }
        "fetch_last_fallback" => Ok(state
            .fallback_tracker
            .last(opt_s(payload, "user_id"))
            .unwrap_or(Value::Null)),
        "fetch_build_command_params" => Ok(fetch::build_fetch_command_params(
            s(payload, "url"),
            i64_val(payload, "max_chars", 50_000),
            i64_val(payload, "timeout", 45),
            i64_val(payload, "navigation_timeout_ms", 20_000),
            payload.get("transfer"),
        )),
        "fetch_is_completed_transfer" => Ok(Value::Bool(fetch::is_completed_transfer(
            payload.get("transfer"),
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "fetch_classify_content_outcome" => Ok(fetch::classify_content_outcome(
            payload.get("result").unwrap_or(&Value::Null),
            payload.get("content").unwrap_or(&Value::Null),
        )),

        // ── Cookie capture ────────────────────────────────────────────────────
        "cookie_looks_like_login_wall" => Ok(Value::Bool(cookie_capture::looks_like_login_wall(
            s(payload, "target_url"),
            s(payload, "final_url"),
            s(payload, "title"),
        ))),
        "cookie_evaluate_probe_result" => Ok(Value::Bool(cookie_capture::evaluate_probe_result(
            s(payload, "url"),
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "cookie_filter_rows" => Ok(Value::Array(cookie_capture::filter_cookie_rows(
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "cookie_is_cooldown_active" => Ok(Value::Bool(cookie_capture::is_cooldown_active(
            payload.get("last_attempt").and_then(Value::as_f64),
            f64_val(payload, "now", 0.0),
            f64_val(payload, "cooldown_s", 900.0),
        ))),
        "cookie_is_auth_source_fresh" => Ok(Value::Bool(cookie_capture::is_auth_source_fresh(
            payload.get("updated_at").and_then(Value::as_f64),
            f64_val(payload, "now", 0.0),
        ))),

        // ── Preview ───────────────────────────────────────────────────────────
        "preview_is_passive_document" => {
            use base64::Engine;
            let raw_b64 = s(payload, "content_b64");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(raw_b64)
                .map_err(|e| BrowserError::value_error(format!("invalid base64: {e}")))?;
            Ok(Value::Bool(preview::is_passive_document(&bytes)))
        }
        "preview_guess_mime" => Ok(match preview::guess_mime(s(payload, "path")) {
            Some(m) => Value::String(m.to_owned()),
            None => Value::Null,
        }),
        "preview_build_report" => Ok(Value::String(preview::build_preview_report(
            s(payload, "payload_desc"),
            payload.get("res").unwrap_or(&Value::Null),
        ))),
        "preview_validate_url_and_viewport" => {
            match preview::validate_preview_url_and_viewport(
                opt_s(payload, "url"),
                i64_val(payload, "width", 1280),
                i64_val(payload, "height", 800),
                bool_val(payload, "full_page", false),
                i64_val(payload, "wait_ms", 1200),
            ) {
                Ok(v) => Ok(json!({ "ok": true, "params": v })),
                Err(msg) => Ok(json!({ "ok": false, "error": msg })),
            }
        }
        "preview_policy_refusal_spec" => Ok(preview::policy_refusal_spec(s(payload, "message"))),
        "preview_check_operator_bans" => Ok(Value::Bool(preview::check_operator_bans(
            &string_vec(payload, "persisted"),
            &string_vec(payload, "prior"),
            bool_val(payload, "host_valid", false),
            &string_vec(payload, "host"),
            bool_val(payload, "scoped_valid", false),
            &string_vec(payload, "scoped"),
        )?)),
        "preview_validate_input" => Ok(preview::validate_preview_input(
            bool_val(payload, "has_path", false),
            bool_val(payload, "has_url", false),
            bool_val(payload, "has_project", false),
            opt_s(payload, "url"),
            i64_val(payload, "width", 1280),
            i64_val(payload, "height", 800),
            bool_val(payload, "full_page", false),
            i64_val(payload, "wait_ms", 1500),
        )),
        "preview_validate_file_target" => Ok(preview::validate_file_target(
            s(payload, "path"),
            s(payload, "root"),
            s(payload, "abs_path"),
            bool_val(payload, "is_file", false),
            opt_s(payload, "sep").unwrap_or("/"),
        )),
        "preview_classify_virtual_request" => Ok(preview::classify_virtual_request(
            s(payload, "url"),
            s(payload, "method"),
            opt_s(payload, "pinned_entry"),
            bool_val(payload, "has_pinned_content", false),
        )),
        "preview_classify_outcome" => Ok(preview::classify_preview_outcome(
            s(payload, "desc"),
            payload.get("result").unwrap_or(&Value::Null),
            bool_val(payload, "full_page", false),
            i64_val(payload, "width", 1280),
            i64_val(payload, "height", 800),
        )),

        // ── Research ──────────────────────────────────────────────────────────
        "research_bounded_int" => Ok(json!(research::bounded_int(
            payload.get("val"),
            i64_val(payload, "default", 0),
            i64_val(payload, "minimum", 0),
            i64_val(payload, "maximum", 0),
        ))),
        "research_anti_bot_report" => {
            let allowed_map = allowed_map_from_payload(payload, "allowed_map");
            Ok(research::anti_bot_report(
                payload.get("payload").unwrap_or(&Value::Null),
                &allowed_map,
            ))
        }
        "research_build_analysis" => Ok(research::build_research_analysis(
            payload.get("payload").unwrap_or(&Value::Null),
            payload.get("content_receipt").unwrap_or(&Value::Null),
            payload.get("network").unwrap_or(&Value::Null),
            payload.get("anti_bot").cloned().unwrap_or(Value::Null),
        )),
        "research_render_analysis" => Ok(Value::String(research::render_analysis(
            payload.get("analysis").unwrap_or(&Value::Null),
            payload.get("payload").unwrap_or(&Value::Null),
        ))),
        "research_content_observation_outcome" => Ok(Value::String(
            research::content_observation_outcome(
                payload.get("content").unwrap_or(&Value::Null),
                payload.get("analysis").unwrap_or(&Value::Null),
                bool_val(payload, "has_prior", false),
            )
            .to_owned(),
        )),
        "research_build_command_params" => Ok(research::build_research_command_params(
            s(payload, "url"),
            payload.get("max_scrolls"),
            payload.get("max_pages"),
            s(payload, "pagination"),
            payload.get("prior_observation"),
            &string_vec(payload, "available_capabilities"),
        )),
        "research_prepare_inputs" => Ok(research::prepare_research_inputs(
            payload.get("fn_args").unwrap_or(&Value::Null),
            s(payload, "target_kind"),
        )),
        "research_finalize_evidence" => Ok(research::finalize_research_evidence(
            payload.get("analysis").unwrap_or(&Value::Null),
            payload.get("content_receipt").unwrap_or(&Value::Null),
            bool_val(payload, "has_prior", false),
            payload.get("elapsed_raw"),
        )),

        // ── Site observations ─────────────────────────────────────────────────
        "site_obs_owner_id_int" => Ok(json!(site_observations::owner_id_int(
            payload.get("val").unwrap_or(&Value::Null)
        )?)),
        "site_obs_origin_of_url" => Ok(Value::String(site_observations::origin_of_url(s(
            payload, "url",
        ))?)),
        "site_obs_template_path" => Ok(Value::String(site_observations::template_path(s(
            payload, "url",
        )))),
        "site_obs_identity" => site_observations::site_observation_identity(
            s(payload, "url"),
            opt_s(payload, "operation").unwrap_or(site_observations::SITE_OBSERVATION_OPERATION),
        ),
        "site_obs_distill" => site_observations::distill_site_observation(
            payload.get("analysis").unwrap_or(&Value::Null),
            i64_val(payload, "elapsed_ms", 0),
        ),
        "site_obs_render" => Ok(Value::String(site_observations::render_site_observation(
            payload.get("observation"),
        ))),
        "site_obs_render_promotion" => Ok(Value::String(
            site_observations::render_adapter_promotion(payload.get("observation")),
        )),

        // ── Authenticated read ────────────────────────────────────────────────
        "auth_read_js" => Ok(Value::String(authenticated_read::READ_JSON_JS.to_owned())),
        "auth_read_validate" => {
            authenticated_read::validate_authenticated_read(
                s(payload, "origin"),
                s(payload, "path"),
                &string_vec(payload, "query_parameters"),
                s(payload, "token_storage"),
                s(payload, "token_key"),
                s(payload, "token_header"),
                s(payload, "token_prefix"),
            )?;
            Ok(Value::Bool(true))
        }
        "auth_read_normalize_query" => authenticated_read::normalize_authenticated_query(
            payload.get("query").unwrap_or(&Value::Null),
            &string_vec(payload, "allowed_params"),
        ),

        // ── Read pipeline ─────────────────────────────────────────────────────
        "rp_extract_result" => Ok(read_pipeline::extract_result(
            payload.get("receipt").unwrap_or(&Value::Null),
        )),
        "rp_receipt_document_url" => Ok(Value::String(read_pipeline::receipt_document_url(
            payload.get("receipt").unwrap_or(&Value::Null),
        ))),
        "rp_names_query" => Ok(Value::Bool(read_pipeline::names_query(
            s(payload, "url"),
            s(payload, "query"),
        ))),
        "rp_prepare_page_content_payload" => Ok(read_pipeline::prepare_page_content_payload(
            payload.get("payload").unwrap_or(&Value::Null),
            payload.get("target"),
            payload.get("candidates"),
        )),
        "rp_shape_search_records" => read_pipeline::shape_search_records(
            payload.get("content").unwrap_or(&Value::Null),
            usize_val(payload, "limit", 20),
            s(payload, "source_id"),
            s(payload, "source_name"),
        ),
        "rp_shape_detail_result" => Ok(read_pipeline::shape_detail_result(
            payload.get("content").unwrap_or(&Value::Null),
            payload.get("fields"),
        )),
        "rp_validate_json_payload_source" => read_pipeline::validate_json_payload_source(
            payload.get("payload").unwrap_or(&Value::Null),
            s(payload, "document_url"),
            s(payload, "site"),
        ),
        "rp_clean_json_payload_data" => read_pipeline::clean_json_payload_data(
            payload.get("payload").unwrap_or(&Value::Null),
            s(payload, "document_url"),
            s(payload, "site"),
            opt_s(payload, "data_field").unwrap_or("data"),
            opt_s(payload, "coverage_scope").unwrap_or("page"),
            usize_val(payload, "max_output_bytes", 131_072),
        ),

        // ── Dispatch / Resolve / Display / Tab titles / Element receipt / Availability ──
        "dispatch_normalize_args" => {
            dispatch::normalize_browser_args(payload.get("fn_args").unwrap_or(&Value::Null))
        }
        "dispatch_origin_relative_js_requires_tab" => Ok(Value::Bool(
            dispatch::origin_relative_js_requires_explicit_tab(
                s(payload, "fn_name"),
                payload.get("fn_args").unwrap_or(&Value::Null),
            ),
        )),
        "dispatch_terminal_access_error_spec" => Ok(dispatch::terminal_access_error_spec(
            s(payload, "code"),
            s(payload, "exc_message"),
            s(payload, "domain"),
            s(payload, "fn_name"),
            payload.get("fn_args"),
        )),
        "dispatch_route_unpinned_client" => Ok(dispatch::route_unpinned_client(
            value_slice(payload, "owned"),
            opt_s(payload, "default_client"),
        )),
        "dispatch_format_advanced_result" => Ok(Value::String(dispatch::format_advanced_result(
            s(payload, "fn_name"),
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "receipt"),
        ))),
        "dispatch_pick_most_recent_client" => Ok(Value::String(dispatch::pick_most_recent_client(
            value_slice(payload, "owned"),
        ))),
        "dispatch_validate_owner" => Ok(Value::Bool(dispatch::validate_dispatch_owner(s(
            payload,
            "owner_user_id",
        )))),
        "dispatch_is_working_tab_tool" => Ok(Value::Bool(dispatch::is_working_tab_tool(s(
            payload, "fn_name",
        )))),
        "dispatch_error_spec" => Ok(dispatch::dispatch_error_spec(s(payload, "kind"))),

        "resolve_normalize_route_key" => Ok(json!(resolve::normalize_route_key(value_slice(
            payload, "parts"
        ))?)),
        "resolve_score_element" => Ok(json!(resolve::score_element(
            payload.get("el").unwrap_or(&Value::Null),
            s(payload, "query"),
            s(payload, "kinds"),
        ))),
        "resolve_candidate_line" => Ok(Value::String(resolve::candidate_line(
            payload.get("el").unwrap_or(&Value::Null),
        ))),
        "resolve_rank_elements" => Ok(resolve::rank_elements(
            value_slice(payload, "elements"),
            s(payload, "query"),
            s(payload, "kinds"),
        )),
        "resolve_is_unsettled_tab" => Ok(Value::Bool(resolve::is_unsettled_tab(
            payload.get("tab").unwrap_or(&Value::Null),
        ))),
        "resolve_pick_new_tabs" => Ok(resolve::pick_new_tabs(
            value_slice(payload, "before_ids"),
            value_slice(payload, "tabs"),
        )),
        "resolve_pick_seed_automation_tab" => Ok(
            match resolve::pick_seed_automation_tab(value_slice(payload, "tabs")) {
                Some(tid) => json!(tid),
                None => Value::Null,
            },
        ),
        "resolve_format_action_receipt" => Ok(resolve::format_action_receipt(
            i64_val(payload, "tab_id", 0),
            opt_s(payload, "before_title"),
            opt_s(payload, "before_url"),
            payload.get("new_tab_info"),
            payload.get("current_tab"),
            opt_s(payload, "displayed_new"),
            opt_s(payload, "displayed_current"),
            opt_s(payload, "displayed_current_title"),
        )),
        "resolve_extract_tab_snapshot" => Ok(resolve::extract_tab_snapshot(
            payload.get("tabs").unwrap_or(&Value::Null),
            i64_val(payload, "tab_id", 0),
        )),
        "resolve_format_auto_wait" => Ok(Value::String(resolve::format_auto_wait(
            payload.get("result").unwrap_or(&Value::Null),
            opt_s(payload, "error"),
            i64_val(payload, "timeout_ms", 3000),
        ))),

        "display_tab_label" => Ok(Value::String(display::tab_label(
            payload.get("tab_id"),
            payload.get("title"),
        ))),
        "display_format_handler" => Ok(
            match display::format_display_handler(
                s(payload, "fn_name"),
                payload.get("args").unwrap_or(&Value::Null),
            ) {
                Some(out) => Value::String(out),
                None => Value::Null,
            },
        ),
        "display_tool_names" => Ok(json!(display::DISPLAY_TOOL_NAMES)),

        "tab_titles_ingest" => {
            state.tab_titles.ingest(
                s(payload, "owner_user_id"),
                s(payload, "client_id"),
                value_slice(payload, "tabs"),
                f64_val(payload, "now", 0.0),
            );
            Ok(Value::Bool(true))
        }
        "tab_titles_lookup_tab" => Ok(Value::Array(state.tab_titles.lookup_tab_candidates(
            s(payload, "owner_user_id"),
            i64_val(payload, "tab_id", 0),
            &string_vec(payload, "client_ids"),
            f64_val(payload, "now", 0.0),
        ))),
        "tab_titles_lookup_work_tab" => {
            let client_tabs: Vec<(String, i64)> = value_slice(payload, "client_tabs")
                .iter()
                .filter_map(|v| {
                    let arr = v.as_array()?;
                    let cid = arr.first()?.as_str()?.to_owned();
                    let tid = arr.get(1)?.as_i64()?;
                    Some((cid, tid))
                })
                .collect();
            Ok(Value::Array(state.tab_titles.lookup_work_tab_candidates(
                s(payload, "owner_user_id"),
                &client_tabs,
                f64_val(payload, "now", 0.0),
            )))
        }
        "tab_titles_replace_all" => {
            state
                .tab_titles
                .replace_all(value_slice(payload, "entries"));
            Ok(Value::Bool(true))
        }
        "tab_titles_reset" => {
            state.tab_titles.reset();
            Ok(Value::Bool(true))
        }

        "element_receipt_validate" => Ok(element_receipt::validate_interactive_structure(
            payload.get("result").unwrap_or(&Value::Null),
            payload.get("tab_id"),
            payload.get("frame_id"),
            payload.get("expected_document_id"),
        )),

        "availability_extension_payload" => Ok(availability::extension_availability_payload(
            i64_val(payload, "owner_user_id", 0),
            s(payload, "state"),
        )),
        "availability_search_classify" => Ok(availability::search_availability_classify(
            s(payload, "query"),
            s(payload, "namespace"),
            &string_vec(payload, "catalog_names"),
            &string_vec(payload, "known_names"),
            &string_vec(payload, "preview_names"),
            payload.get("base_evidence"),
        )),

        // ── Devtools & Handlers ───────────────────────────────────────────────
        "devtools_validate_args" => {
            match devtools::validate_and_normalize_devtools_args(
                payload.get("fn_args").unwrap_or(&Value::Null),
            ) {
                Ok(v) => Ok(json!({ "ok": true, "data": v })),
                Err(msg) => Ok(json!({ "ok": false, "error": msg })),
            }
        }
        "devtools_extract_urls" => Ok(json!(devtools::extract_devtools_http_urls(
            payload.get("payload").unwrap_or(&Value::Null)
        ))),
        "devtools_sanitize" => {
            let allowed_map = allowed_map_from_payload(payload, "allowed_map");
            Ok(devtools::sanitize_devtools_result(
                payload.get("payload").unwrap_or(&Value::Null),
                &allowed_map,
            ))
        }
        "devtools_render_output" => Ok(devtools::render_devtools_output(
            s(payload, "action"),
            s(payload, "final_url"),
            payload.get("sanitized").unwrap_or(&Value::Null),
        )),

        "handlers_trusted_suffix" => Ok(Value::String(handlers::trusted_suffix(
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "handlers_format_interactive" => Ok(Value::String(handlers::format_interactive_elements(
            s(payload, "title"),
            s(payload, "url"),
            i64_val(payload, "total", 0),
            value_slice(payload, "elements"),
        ))),
        "handlers_format_scroll" => Ok(Value::String(handlers::format_scroll_result(
            payload.get("result").unwrap_or(&Value::Null),
            opt_s(payload, "selector"),
            s(payload, "direction"),
        ))),
        "handlers_format_check" => Ok(Value::String(handlers::format_check_result(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "selector"),
            s(payload, "receipt"),
        ))),
        "handlers_format_page_summary" => Ok(Value::String(handlers::format_page_summary(
            payload.get("projected").unwrap_or(&Value::Null),
        ))),
        "handlers_format_app_state" => Ok(Value::String(handlers::format_app_state(
            payload.get("projected").unwrap_or(&Value::Null),
        ))),
        "handlers_validate_tab_list_shape" => Ok(Value::Bool(handlers::validate_tab_list_shape(
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "handlers_format_tab_list" => Ok(handlers::format_tab_list(
            value_slice(payload, "visible"),
            usize_val(payload, "total_raw", 0),
            usize_val(payload, "withheld", 0),
        )),
        "handlers_format_cookies_list" => Ok(Value::String(handlers::format_cookies_list(
            value_slice(payload, "cookies"),
        ))),
        "handlers_format_history_list" => Ok(Value::String(handlers::format_history_list(
            value_slice(payload, "rows"),
        ))),
        "handlers_format_execute_js" => Ok(Value::String(handlers::format_execute_js_result(
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "handlers_format_render_read_elements" => {
            let total_count = payload
                .get("total_count")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            Ok(Value::String(handlers::format_render_read_elements(
                s(payload, "title"),
                s(payload, "url"),
                value_slice(payload, "elements"),
                usize_val(payload, "budget", 40_000),
                total_count,
            )))
        }
        "handlers_tab_gone_matches" => {
            Ok(Value::Bool(handlers::tab_gone_matches(s(payload, "note"))))
        }
        "handlers_format_no_match" => Ok(Value::String(handlers::format_no_match(
            s(payload, "kind"),
            s(payload, "query"),
            s(payload, "note"),
            &string_vec(payload, "candidates"),
            bool_val(payload, "add_no_auto_note", false),
        ))),
        "handlers_format_click" => Ok(Value::String(handlers::format_click_result(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "selector"),
            s(payload, "matched_note"),
            s(payload, "wait_note"),
            s(payload, "receipt"),
            payload.get("presented").unwrap_or(&Value::Null),
        ))),
        "handlers_format_press" => Ok(Value::String(handlers::format_press_result(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "keys"),
            s(payload, "receipt"),
        ))),
        "handlers_format_select" => Ok(Value::String(handlers::format_select_result(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "selector"),
            s(payload, "receipt"),
            payload.get("presented").unwrap_or(&Value::Null),
        ))),
        "handlers_error_spec" => Ok(handlers::handler_error_spec(s(payload, "kind"))),
        "handlers_prepare_screenshot" => Ok(handlers::prepare_screenshot_request(
            payload.get("fn_args").unwrap_or(&Value::Null),
            i64_val(payload, "tab_id", 0),
        )),
        "handlers_build_screenshot_envelope" => Ok(handlers::build_screenshot_envelope(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "compressed_url"),
            s(payload, "fmt"),
            usize_val(payload, "original_size", 0),
            bool_val(payload, "compression_applied", false),
        )),
        "handlers_clip_utf16_title" => Ok(Value::String(handlers::clip_utf16_title(
            s(payload, "title"),
            usize_val(payload, "max_bytes", 480),
        ))),
        "handlers_format_target_miss" => Ok(Value::String(handlers::format_target_miss(
            s(payload, "body"),
            s(payload, "target_kind"),
            s(payload, "target_query"),
            usize_val(payload, "page_text_len", 0),
            s(payload, "islands_report"),
        ))),
        "handlers_format_sparse_diagnostic" => {
            Ok(Value::String(handlers::format_sparse_diagnostic(
                s(payload, "body"),
                s(payload, "summary"),
                s(payload, "original_url"),
                s(payload, "shown_url"),
                usize_val(payload, "page_text_len", 0),
                s(payload, "islands_report"),
            )))
        }

        // ── High-level BrowserPage helpers ───────────────────────────────────
        "page_validate_frame_state" => page::validate_frame_state(
            payload.get("state").unwrap_or(&Value::Null),
            i64_val(payload, "frame_id", -1),
        ),
        "page_pick_active_tab" => {
            page::pick_active_tab(payload.get("tabs").unwrap_or(&Value::Null))
        }
        "page_validate_research_result" => {
            page::validate_research_result(payload.get("result").unwrap_or(&Value::Null))
        }
        "page_build_command" => page::build_page_command(
            s(payload, "method"),
            payload.get("args").unwrap_or(&Value::Null),
        ),

        // ── Adapters / Workflows / Site tool ──────────────────────────────────
        "adapter_validate_command" => {
            adapters_workflows::validate_adapter_command(
                payload.get("cmd").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "adapter_validate_site" => {
            adapters_workflows::validate_site_adapter(
                s(payload, "id"),
                &string_vec(payload, "domains"),
                &string_vec(payload, "command_names"),
            )?;
            Ok(Value::Bool(true))
        }
        "adapter_validate_invocation" => {
            let domain = adapters_workflows::validate_adapter_invocation_inputs(
                s(payload, "command_name"),
                payload.get("params").unwrap_or(&Value::Null),
                &string_vec(payload, "adapter_domains"),
            )?;
            Ok(Value::String(domain))
        }
        "adapter_compute_health" => Ok(adapters_workflows::compute_adapter_health(
            payload.get("info").unwrap_or(&Value::Null),
            &string_vec(payload, "required_caps"),
        )),
        "workflow_contract_schemas" => Ok(adapters_workflows::workflow_contract_schemas()),
        "workflow_build_session_status" => Ok(adapters_workflows::build_session_status(
            s(payload, "owner"),
            s(payload, "device"),
            s(payload, "profile"),
            s(payload, "site"),
            bool_val(payload, "permitted", false),
            bool_val(payload, "has_client", false),
            bool_val(payload, "healthy", false),
            &string_vec(payload, "missing_capabilities"),
            f64_val(payload, "now", 0.0),
        )),
        "workflow_decode_session_ref" => {
            adapters_workflows::decode_session_ref(s(payload, "reference_b64"))
        }
        "workflow_verify_session_match" => {
            adapters_workflows::verify_session_match(
                payload.get("reference").unwrap_or(&Value::Null),
                opt_s(payload, "expected_ref_b64"),
                f64_val(payload, "now", 0.0),
            )?;
            Ok(Value::Bool(true))
        }
        "site_tool_validate_args" => {
            adapters_workflows::validate_site_tool_args(
                payload.get("args").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "site_tool_classify_action" => Ok(Value::String(
            adapters_workflows::classify_site_tool_action(
                payload.get("args").unwrap_or(&Value::Null),
            )?
            .to_owned(),
        )),
        "adapter_validate_shared_page" => {
            adapters_workflows::validate_shared_page(
                s(payload, "lease_owner"),
                s(payload, "owner_user_id"),
                s(payload, "lease_client"),
                opt_s(payload, "client_id"),
                s(payload, "access"),
                s(payload, "session"),
                s(payload, "window_mode"),
            )?;
            Ok(Value::Bool(true))
        }
        "workflow_validate_structure" => {
            adapters_workflows::validate_workflow_structure(
                payload.get("workflow").unwrap_or(&Value::Null),
                payload.get("commands_meta").unwrap_or(&Value::Null),
                s(payload, "adapter_id"),
            )?;
            Ok(Value::Bool(true))
        }
        "workflow_expand_foreach" => Ok(Value::Array(adapters_workflows::expand_workflow_foreach(
            payload.get("step").unwrap_or(&Value::Null),
            payload.get("previous").unwrap_or(&Value::Null),
        )?)),
        "workflow_build_receipt" => Ok(adapters_workflows::build_workflow_receipt(
            value_slice(payload, "completed"),
            payload.get("error"),
            usize_val(payload, "requested_steps", 0),
            payload.get("timings_summary").unwrap_or(&Value::Null),
            i64_val(payload, "elapsed_ms", 0),
        )),

        // ── Metrics / Poll admission / Site pacing / Queue registry & ban ─────
        "metrics_normalize_sample" => Ok(stateful_ops::normalize_timing_sample(
            f64_val(payload, "queue_ms", 0.0),
            f64_val(payload, "total_ms", 0.0),
            payload.get("execution_ms").and_then(Value::as_f64),
            bool_val(payload, "failed", false),
            s(payload, "phase"),
        )),
        "metrics_summarize_timings" => Ok(stateful_ops::summarize_timings(
            value_slice(payload, "samples"),
            i64_val(payload, "dropped", 0),
        )),

        "poll_admission_create" => {
            let handle = state.alloc_handle();
            state
                .poll_admissions
                .insert(handle, PollAdmissionInstance::new());
            Ok(json!({ "handle": handle }))
        }
        "poll_admission_drop" => {
            if let Some(h) = payload.get("handle").and_then(Value::as_u64) {
                state.poll_admissions.remove(&h);
            }
            Ok(Value::Bool(true))
        }
        "poll_admission_enter" => {
            let h = handle_val(payload, "handle")?;
            let inst = state
                .poll_admissions
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown poll admission handle"))?;
            let (id, state_str) = inst.enter(s(payload, "credential"));
            Ok(json!({ "identity": id, "state": state_str }))
        }
        "poll_admission_admit_owner" => {
            let h = handle_val(payload, "handle")?;
            let inst = state
                .poll_admissions
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown poll admission handle"))?;
            let owner = inst.admit_owner(s(payload, "identity"), s(payload, "owner_user_id"))?;
            Ok(json!({ "owner_user_id": owner }))
        }
        "poll_admission_release" => {
            let h = handle_val(payload, "handle")?;
            let inst = state
                .poll_admissions
                .get_mut(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown poll admission handle"))?;
            inst.release(s(payload, "identity"))?;
            Ok(Value::Bool(true))
        }
        "poll_admission_snapshot" => {
            let h = handle_val(payload, "handle")?;
            let inst = state
                .poll_admissions
                .get(&h)
                .ok_or_else(|| BrowserError::runtime_error("Unknown poll admission handle"))?;
            Ok(inst.snapshot())
        }

        "site_pacing_admit" => {
            let wait = state.site_pacing.admit(
                s(payload, "owner"),
                s(payload, "device"),
                s(payload, "site"),
                f64_val(payload, "interval_s", 0.0),
                f64_val(payload, "cooldown_s", 0.0),
                f64_val(payload, "now", 0.0),
            )?;
            Ok(json!(wait))
        }
        "site_pacing_settle" => {
            state.site_pacing.settle(
                s(payload, "owner"),
                s(payload, "device"),
                s(payload, "site"),
                f64_val(payload, "cooldown_s", 0.0),
                bool_val(payload, "empty", false),
                bool_val(payload, "blocked", false),
                f64_val(payload, "now", 0.0),
            );
            Ok(Value::Bool(true))
        }
        "site_pacing_clear" => {
            state.site_pacing.clear();
            Ok(Value::Bool(true))
        }

        "queue_is_passive_command" => Ok(
            match stateful_ops::is_passive_queue_command(opt_s(payload, "command_type")) {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        ),
        "queue_normalize_credit_hub_quota" => Ok(stateful_ops::normalize_credit_hub_quota(
            payload.get("snapshot"),
        )?
        .unwrap_or(Value::Null)),
        "queue_validate_mark_poll" => stateful_ops::validate_mark_poll(
            s(payload, "client_id"),
            s(payload, "owner_user_id"),
            payload.get("protocol_version"),
            payload.get("capabilities"),
            s(payload, "profile"),
            payload.get("credit_hub_quota"),
        ),
        "queue_project_connected_clients" => {
            let empty_map = Map::new();
            let clients = payload
                .get("clients")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::Array(stateful_ops::project_connected_clients(
                clients,
                opt_s(payload, "owner_user_id"),
                f64_val(payload, "now", 0.0),
            )))
        }
        "queue_project_recovery_notes" => Ok(Value::Array(stateful_ops::project_recovery_notes(
            value_slice(payload, "entries"),
            s(payload, "owner_user_id"),
            f64_val(payload, "ttl_s", 300.0),
            f64_val(payload, "now", 0.0),
            bool_val(payload, "include_incompatible_fields", false),
        )?)),
        "queue_select_best_credit_hub_quota" => {
            let empty_map = Map::new();
            let clients = payload
                .get("clients")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(stateful_ops::select_best_credit_hub_quota(
                clients,
                s(payload, "owner_user_id"),
                f64_val(payload, "now", 0.0),
            )
            .unwrap_or(Value::Null))
        }
        "queue_normalize_route" => Ok(json!(stateful_ops::normalize_queue_route(
            s(payload, "client_id"),
            s(payload, "owner_user_id"),
        )?)),
        "queue_validate_positive_owner" => Ok(Value::String(
            stateful_ops::validate_positive_owner(s(payload, "owner_user_id"))?,
        )),
        "queue_validate_wait_connected" => {
            Ok(Value::String(stateful_ops::validate_wait_connected_args(
                s(payload, "owner_user_id"),
                payload.get("timeout").and_then(Value::as_f64),
            )?))
        }
        "sessions_choose_client" => stateful_ops::sessions_choose_client(
            value_slice(payload, "clients"),
            opt_s(payload, "client_id"),
        ),
        "queue_validate_locked_out" => Ok(stateful_ops::validate_locked_out_entry(
            s(payload, "client_id"),
            s(payload, "owner_user_id"),
            s(payload, "ext_version"),
        )?
        .unwrap_or(Value::Null)),
        "queue_validate_incompatible" => Ok(stateful_ops::validate_incompatible_entry(
            s(payload, "client_id"),
            s(payload, "owner_user_id"),
            s(payload, "ext_version"),
            payload.get("protocol_version"),
            s(payload, "reason"),
        )?
        .unwrap_or(Value::Null)),
        "queue_has_retained_client" => {
            let empty_map = Map::new();
            let clients = payload
                .get("clients")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::Bool(stateful_ops::has_retained_client(
                clients,
                s(payload, "owner_user_id"),
                f64_val(payload, "now", 0.0),
                f64_val(payload, "retention_s", 300.0),
            )))
        }
        "queue_is_extension_connected" => Ok(Value::Bool(stateful_ops::is_extension_connected(
            payload.get("client_info"),
            s(payload, "owner_user_id"),
            f64_val(payload, "now", 0.0),
        ))),
        "queue_validate_tool_runtime" => stateful_ops::validate_tool_runtime(
            s(payload, "owner_user_id"),
            s(payload, "client_id"),
            s(payload, "work_key"),
        ),

        // ---- Deep-cut Pass 1 ops ----
        "resolve_work_tab_remember" => {
            let parts: Vec<Value> = payload
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let key = resolve::normalize_route_key(&parts)?;
            state.work_tabs.remember(
                key,
                i64_val(payload, "tab_id", 0),
                f64_val(payload, "now", 0.0),
                usize_val(payload, "capacity", 1024),
            );
            Ok(Value::Bool(true))
        }
        "resolve_work_tab_forget" => {
            let parts: Vec<Value> = payload
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let key = resolve::normalize_route_key(&parts)?;
            state.work_tabs.forget(&key, i64_val(payload, "tab_id", 0));
            Ok(Value::Bool(true))
        }
        "resolve_work_tab_lookup" => {
            let parts: Vec<Value> = payload
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let key = resolve::normalize_route_key(&parts)?;
            Ok(state
                .work_tabs
                .lookup(
                    &key,
                    f64_val(payload, "now", 0.0),
                    bool_val(payload, "touch_action", false),
                )
                .map(|id| json!(id))
                .unwrap_or(Value::Null))
        }
        "resolve_work_tab_clear" => Ok(json!(state.work_tabs.clear())),
        "dispatch_sticky_pick" => {
            let owned = payload
                .get("owned")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(state.sticky_clients.pick(
                s(payload, "owner_user_id"),
                &owned,
                usize_val(payload, "capacity", 1024),
            )))
        }
        "dispatch_sticky_clear" => Ok(json!(state.sticky_clients.clear())),
        "preview_prepare_render_plan" => Ok(preview::prepare_render_plan(
            payload.get("payload").unwrap_or(&Value::Null),
        )),
        "preview_build_screenshot_envelope" => Ok(preview::build_screenshot_envelope(
            usize_val(payload, "original_size", 0),
            usize_val(payload, "compressed_size", 0),
            bool_val(payload, "compression_applied", false),
            bool_val(payload, "full_page", false),
            i64_val(payload, "width", 1280),
            i64_val(payload, "height", 800),
            s(payload, "b64"),
            s(payload, "report"),
        )),
        "advanced_format_menu_step_error" => {
            let avail = payload
                .get("avail")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            Ok(advanced::format_menu_step_error(
                s(payload, "kind"),
                s(payload, "label"),
                s(payload, "detail"),
                s(payload, "needle"),
                avail,
                payload.get("step").and_then(Value::as_i64),
            ))
        }
        "advanced_format_menu_success" => Ok(advanced::format_menu_success(
            opt_s(payload, "via"),
            s(payload, "target"),
            s(payload, "menu_item"),
            opt_s(payload, "submenu_item"),
            f64_val(payload, "elapsed_ms", 0.0),
            payload.get("steps").and_then(Value::as_i64),
        )),
        "advanced_validate_fill_page_result" => Ok(advanced::validate_fill_page_result(
            payload.get("page").unwrap_or(&Value::Null),
            opt_s(payload, "error"),
            usize_val(payload, "total", 0),
        )
        .unwrap_or(Value::Null)),
        "page_prepare_run" => page::prepare_page_run(
            s(payload, "command"),
            payload.get("params").unwrap_or(&Value::Null),
            payload.get("tab_id").and_then(Value::as_i64),
            opt_s(payload, "access"),
            bool_val(payload, "trusted_read", false),
            s(payload, "current_url"),
        ),
        "page_validate_created_tab" => page::validate_created_tab(
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "fallback_url"),
        ),
        "ft_build_server_stage_receipt" => Ok(file_transfer::build_server_stage_receipt(
            s(payload, "final_path"),
            s(payload, "filename"),
            s(payload, "content_type"),
            usize_val(payload, "size_bytes", 0),
            s(payload, "digest"),
        )),

        // ---- Deep-cut Pass 2 ops ----
        "handlers_build_interact_command" => Ok(handlers::build_interact_command(
            s(payload, "kind"),
            payload.get("fn_args").unwrap_or(&Value::Null),
            payload.get("tab_id").and_then(Value::as_i64),
            s(payload, "selector"),
            s(payload, "forward_target"),
        )),
        "handlers_format_type" => Ok(Value::String(handlers::format_type_result(
            payload.get("result").unwrap_or(&Value::Null),
            usize_val(payload, "value_len", 0),
            s(payload, "selector"),
            bool_val(payload, "clear_first", true),
            s(payload, "matched_note"),
            s(payload, "receipt"),
        ))),
        "handlers_format_navigate" => Ok(Value::String(handlers::format_navigate_result(
            bool_val(payload, "is_create", false),
            payload.get("tab_id").and_then(Value::as_i64),
            payload.get("result").unwrap_or(&Value::Null),
            s(payload, "dest"),
        ))),
        "queue_merge_poll_row" => {
            let caps = payload
                .get("capabilities")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(stateful_ops::queue_merge_poll_row(
                payload.get("existing").filter(|v| !v.is_null()),
                f64_val(payload, "now", 0.0),
                s(payload, "owner"),
                i64_val(payload, "protocol_version", 2),
                &caps,
                s(payload, "profile"),
                i64_val(payload, "chrome_major", 0),
                s(payload, "ext_version"),
                payload.get("credit_hub_quota"),
            ))
        }
        "queue_merge_recovery_row" => Ok(stateful_ops::queue_merge_recovery_row(
            payload.get("existing").filter(|v| !v.is_null()),
            f64_val(payload, "now", 0.0),
            s(payload, "ext_version"),
            i64_val(payload, "protocol_version", 0),
            s(payload, "reason"),
            bool_val(payload, "is_incompatible", false),
        )),
        "access_plan_tool_precheck" => access::plan_tool_access_precheck(
            s(payload, "fn_name"),
            payload.get("fn_args"),
            s(payload, "owner_user_id"),
            s(payload, "resolved_client"),
            s(payload, "client_owner"),
        ),

        _ => Err(BrowserError::value_error(format!(
            "Unknown tofu-browser RPC operation: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_and_domain_ops() {
        let mut st = RpcState::new();
        let ver = dispatch_op(&mut st, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-browser");
        assert_eq!(ver["protocol_version"], 2);

        let dom = dispatch_op(
            &mut st,
            "normalize_domain",
            &json!({"value": "https://Sub.Example.COM:8443/a/b"}),
        )
        .unwrap();
        assert_eq!(dom, "sub.example.com");

        let matched = dispatch_op(
            &mut st,
            "domain_matches",
            &json!({"host": "a.example.com", "rule": "example.com"}),
        )
        .unwrap();
        assert_eq!(matched, true);
    }

    #[test]
    fn test_redaction_and_protocol_ops() {
        let mut st = RpcState::new();
        let redacted = dispatch_op(
            &mut st,
            "ne_redact_url",
            &json!({"url": "https://example.com/path?token=abc123&page=2#access_token=secret"}),
        )
        .unwrap();
        let s = redacted.as_str().unwrap();
        assert!(s.contains("page=2"));
        assert!(!s.contains("abc123"));
        assert!(!s.contains("secret"));

        let caps = dispatch_op(
            &mut st,
            "protocol_normalize_capabilities",
            &json!({"values": ["read", "click", "read"], "protocol_version": 2}),
        )
        .unwrap();
        assert_eq!(caps, json!(["click", "read"]));
    }

    #[test]
    fn test_file_transfer_store_lifecycle() {
        let mut st = RpcState::new();
        let created = dispatch_op(&mut st, "ft_store_create", &json!({"ttl_seconds": 60})).unwrap();
        let h = created["handle"].as_u64().unwrap();
        let tr = dispatch_op(
            &mut st,
            "ft_store_new_transfer",
            &json!({
                "handle": h,
                "owner_user_id": "42",
                "client_id": "cli-1",
                "profile": "default",
                "source_url": "https://example.com/file.pdf",
                "max_bytes": 1024,
                "now": 1000.0,
                "part_path_template": "/tmp/{name}"
            }),
        )
        .unwrap();
        let tid = tr["response"]["transferId"].as_str().unwrap().to_owned();
        let token = tr["response"]["transferToken"].as_str().unwrap().to_owned();
        let auth = dispatch_op(
            &mut st,
            "ft_store_authorize_info",
            &json!({
                "handle": h,
                "transfer_id": tid,
                "owner_user_id": "42",
                "client_id": "cli-1",
                "token": token,
                "now": 1005.0
            }),
        )
        .unwrap();
        assert_eq!(auth["ok"], true);
        let dropped = dispatch_op(&mut st, "ft_store_drop", &json!({"handle": h})).unwrap();
        assert_eq!(dropped, true);
    }

    #[test]
    fn test_poll_admission_and_pacing() {
        let mut st = RpcState::new();
        let h = dispatch_op(&mut st, "poll_admission_create", &json!({})).unwrap()["handle"]
            .as_u64()
            .unwrap();
        let entered = dispatch_op(
            &mut st,
            "poll_admission_enter",
            &json!({"handle": h, "credential": "tok-1"}),
        )
        .unwrap();
        let ident = entered["identity"].as_str().unwrap();
        let admitted = dispatch_op(
            &mut st,
            "poll_admission_admit_owner",
            &json!({"handle": h, "identity": ident, "owner_user_id": "7"}),
        )
        .unwrap();
        assert_eq!(admitted["owner_user_id"], "7");
        dispatch_op(
            &mut st,
            "poll_admission_release",
            &json!({"handle": h, "identity": ident}),
        )
        .unwrap();
        dispatch_op(&mut st, "poll_admission_drop", &json!({"handle": h})).unwrap();
    }

    #[test]
    fn test_fetch_http_and_preview_passive() {
        let mut st = RpcState::new();
        let http = dispatch_op(
            &mut st,
            "fetch_document_http",
            &json!({"result": {"url": "https://a.test/page", "mainDocument": {"status": 429, "retryAfter": "120"}}}),
        )
        .unwrap();
        assert_eq!(http, json!([429, "120"]));

        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"<html><body>hi</body></html>");
        let passive = dispatch_op(
            &mut st,
            "preview_is_passive_document",
            &json!({"content_b64": b64}),
        )
        .unwrap();
        assert_eq!(passive, true);

        let b64_js = base64::engine::general_purpose::STANDARD
            .encode(b"<html><body><script>alert(1)</script></body></html>");
        let not_passive = dispatch_op(
            &mut st,
            "preview_is_passive_document",
            &json!({"content_b64": b64_js}),
        )
        .unwrap();
        assert_eq!(not_passive, false);
    }

    #[test]
    fn test_unknown_op_errors() {
        let mut st = RpcState::new();
        let err = dispatch_op(&mut st, "nonexistent_op", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
