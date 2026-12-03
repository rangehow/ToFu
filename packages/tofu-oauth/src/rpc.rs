//! JSONL RPC state and operation dispatcher for `tofu-oauth-cli`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::account_usage::{
    aggregate_account_usage, aggregate_subscription_usage, compile_conversation_turns,
    observed_usage_tokens, summarize_request_records, summarize_subscription_records,
};
use crate::accounts::{
    account_default_scope, account_id_for_credential, accounts_apply_plan_add,
    accounts_apply_plan_rekey, accounts_apply_tier_change, accounts_apply_update,
    accounts_bind_local_cli, accounts_bind_row, accounts_check_duplicate_subject,
    accounts_clear_local_cli, accounts_complete_oauth, accounts_reject_generation,
    accounts_revalidate_row, apply_bundle_to_document, authored_plan_wires_from_template,
    build_credential, confirmed_model_count_many, connected_plan_targets, credential_for_account,
    credit_account_rows, credit_base_url, credit_subject_fingerprint, issued_default_row,
    issued_for_account_row, plan_access, plan_account_rows, plan_credentials, project_directory,
    project_inventory, reconcile_plan_supply, rekey_bundle_identity,
    resolve_credit_base_url_checked, secret_payload, subject_fingerprint,
    update_credit_base_url_in_document, validate_alias,
};
use crate::cloaking::{
    apply_claude_cloak, billing_header_text, build_claude_headers, build_codex_headers,
    claude_oauth_url, codex_tier_models, compute_billing_fingerprint, merge_betas,
    outbound_constants_json, restore_claude_tool_names, validate_codex_account_proof,
    SessionIdCache, CLAUDE_CODE_VERSION,
};
use crate::codex_catalog::{
    build_codex_catalog_cache_doc, codex_catalog_status, codex_user_agent_for_version,
    evaluate_codex_catalog_cache, evaluate_codex_version_cache, evaluate_registration_evidence,
    max_codex_version, next_refresh_interval, normalise_codex_models, parse_codex_catalog_response,
    parse_npm_codex_version, parse_semver_tuple, prepare_codex_catalog_request,
    registration_requires_catalog, shape_codex_provider_models, token_refresh_poll_interval,
    validate_codex_version_string,
};
use crate::codex_native::{
    codex_native_child_env_and_revision, codex_native_decide_publication,
    codex_native_extract_policy, codex_native_launch_command, codex_native_learn_budget,
    codex_native_recheck_home_failure, codex_native_source_revision, codex_native_validate_account,
    codex_native_validate_ceiling, codex_native_validate_hello, codex_read_file_login,
    codex_shared_classify_recovery, codex_shared_decide_reconcile, codex_shared_filter_agents,
    codex_shared_validate_reference, validate_codex_account_snapshot, validate_native_codex_source,
};
use crate::codex_usage::{
    apply_pending_redeem_for_write, build_available_entry, build_unknown_entry,
    build_usage_refresh_entry, classify_consume_response, codex_usage_identity,
    credit_set_fingerprint, entry_recency, evaluate_usage_reset_status, filter_clear_usage_entries,
    merge_usage_entry_for_write, needs_refresh, normalise_usage_entry, parse_credit_details,
    parse_iso_timestamp, parse_usage_available_count, parse_usage_cache_document,
    prepare_entries_for_write, project_usage_reset, retain_entry, select_redeem_request_id,
    validate_usage_json_response,
};
use crate::error::OAuthError;
use crate::flow_manager::{
    antigravity_normalize_models, antigravity_offers_personal_login,
    antigravity_permission_outcome, antigravity_session_models, antigravity_text_delta,
    exchange_error_kind, is_flow_expired, project_oauth_status, render_relay_html,
    validate_antigravity_manifest, validate_callback_exchange, validate_codex_destination,
    validate_desktop_snapshot, validate_scoped_native_headers, TurnStateStore, RELAY_HTML,
};
use crate::json_util::{bounded_text, redact_oauth_secrets, safe_expiry_f64};
use crate::jwt::{
    account_fingerprint, codex_access_token_account_id, decode_jwt_exp, decode_jwt_header,
    decode_jwt_payload, extract_codex_access_snapshot, extract_email_from_token_response,
    namespaced_fingerprint, parse_codex_jwt_claims,
};
use crate::pkce::{
    compute_pkce_challenge, generate_pkce_codes, generate_prefixed_id, generate_state_hex,
    generate_uuid_v4, verify_pkce_challenge,
};
use crate::providers::{
    build_claude_token_data, build_codex_token_data, claude_apply_refresh_success,
    claude_build_auth_url, claude_oauth_config_json, codex_apply_refresh_success,
    codex_build_auth_url, codex_oauth_config_json, codex_parse_device_poll,
    codex_parse_device_usercode, codex_refresh_error_code, evaluate_token_expiry,
    explain_exchange_failure, invalidate_refresh_token_record, is_terminal_codex_refresh_error,
    kimi_apply_refresh_updates, kimi_classify_refresh_response, kimi_header_text,
    kimi_identity_headers, kimi_oauth_config_json, kimi_oauth_error,
    kimi_parse_device_code_response, kimi_parse_device_poll_response, kimi_token_record,
    parse_callback_input, positive_seconds, valid_https_url,
};
use crate::routing_sync::{
    apply_codex_history, baseline_codex_history, build_managed_oauth_entry,
    default_grant_new_codex_supply, default_grant_new_subscription_supply,
    disable_codex_seen_history, evaluate_oauth_upsert_preconditions, filter_maintained_codex_rows,
    has_complete_codex_history, managed_oauth_status_projection, merge_managed_oauth_collections,
    plan_reconcile_oauth_providers, preserve_codex_offering_ids, restrict_to_observed_account,
    suppress_recreated_codex_grants, unavailable_oauth_statuses,
};
use crate::subscriptions::{
    build_plan_specs_from_templates, build_subscription_pricing, build_subscription_specs,
    canonical_subscription_id, channel_tier, classify_provider, companion_api_preset,
    companion_credit_provider_id, detect_codex_tier, extract_exchange_rate,
    is_folded_plan_template, normalize_subscription_tiers, oauth_subscription_specs_json,
    preferred_provider_rank, primary_provider_id_for_subscription, resolve_companion_base_url,
    retain_private_tiers, selectable_tier_names, subscription_id_from_credit_provider,
    subscription_price, subscription_prices_catalog_json, tier_selections, validate_tier,
};
use crate::token_store::{
    token_store_eval_singleflight, token_store_merge_shared_snapshot, token_store_prepare_save,
    token_store_sf_key, token_store_validate_provider,
};

pub struct RpcState {
    pub claude_sessions: SessionIdCache,
    pub turn_states: TurnStateStore,
}

impl Default for RpcState {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcState {
    pub fn new() -> Self {
        Self {
            claude_sessions: SessionIdCache::new(256),
            turn_states: TurnStateStore::default(),
        }
    }
}

fn str_arg<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn opt_str_arg<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_str)
}

fn bool_arg(payload: &Value, key: &str, default: bool) -> bool {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn i64_arg(payload: &Value, key: &str, default: i64) -> i64 {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(default)
}

fn f64_arg(payload: &Value, key: &str, default: f64) -> f64 {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .unwrap_or(default)
}

fn string_vec_arg(payload: &Value, key: &str) -> Vec<String> {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn string_set_arg(payload: &Value, key: &str) -> BTreeSet<String> {
    string_vec_arg(payload, key).into_iter().collect()
}

fn string_hashset_arg(payload: &Value, key: &str) -> HashSet<String> {
    string_vec_arg(payload, key).into_iter().collect()
}

fn obj_arg<'a>(payload: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_object)
}

fn arr_arg<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, OAuthError> {
    let canonical_op = op.replace('-', "_");
    match canonical_op.as_str() {
        // ── Meta / version ───────────────────────────────────────────
        "version" => Ok(json!({
            "crate": "tofu-oauth",
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "pure-rust",
            "libpython": false,
        })),

        // ── PKCE / IDs / Redaction ───────────────────────────────────
        "generate_pkce_codes" | "pkce" => {
            let pair = generate_pkce_codes()?;
            Ok(json!({
                "code_verifier": pair.code_verifier,
                "code_challenge": pair.code_challenge,
            }))
        }
        "compute_pkce_challenge" => Ok(Value::String(compute_pkce_challenge(str_arg(
            payload,
            "code_verifier",
        )))),
        "verify_pkce_challenge" => Ok(Value::Bool(verify_pkce_challenge(
            str_arg(payload, "code_verifier"),
            str_arg(payload, "code_challenge"),
        ))),
        "generate_state_hex" => Ok(Value::String(generate_state_hex())),
        "generate_uuid_v4" => Ok(Value::String(generate_uuid_v4())),
        "generate_prefixed_id" => Ok(Value::String(generate_prefixed_id(
            str_arg(payload, "prefix"),
            i64_arg(payload, "num_bytes", 16).clamp(1, 64) as usize,
        )?)),
        "redact_secrets" | "redact" => Ok(Value::String(redact_oauth_secrets(str_arg(
            payload, "text",
        )))),

        // ── JWT & Fingerprints ───────────────────────────────────────
        "decode_jwt_header" => Ok(decode_jwt_header(str_arg(payload, "token"))
            .map(Value::Object)
            .unwrap_or(Value::Null)),
        "decode_jwt_payload" | "jwt_decode" => Ok(decode_jwt_payload(str_arg(payload, "token"))
            .map(Value::Object)
            .unwrap_or(Value::Null)),
        "decode_jwt_exp" => Ok(decode_jwt_exp(str_arg(payload, "token"))
            .map(Value::from)
            .unwrap_or(Value::Null)),
        "parse_codex_jwt_claims" => {
            let claims = parse_codex_jwt_claims(
                str_arg(payload, "token"),
                bool_arg(payload, "require_account_claim", false),
            );
            Ok(json!({
                "email": claims.email,
                "account_id": claims.account_id,
                "plan_type": claims.plan_type,
            }))
        }
        "codex_access_token_account_id" => Ok(Value::String(codex_access_token_account_id(
            str_arg(payload, "token"),
        ))),
        "extract_email_from_token" => {
            let empty = Map::new();
            let resp = obj_arg(payload, "token_response").unwrap_or(&empty);
            Ok(Value::String(extract_email_from_token_response(resp)))
        }
        "account_fingerprint" => Ok(Value::String(account_fingerprint(str_arg(
            payload,
            "account_id",
        )))),
        "namespaced_fingerprint" => Ok(Value::String(namespaced_fingerprint(
            str_arg(payload, "namespace"),
            str_arg(payload, "value"),
            i64_arg(payload, "length", 24).clamp(1, 64) as usize,
        ))),
        "extract_codex_access_snapshot" => {
            Ok(extract_codex_access_snapshot(obj_arg(payload, "stored"))
                .map(|s| {
                    json!({
                        "access_token": s.access_token,
                        "account_id": s.account_id,
                        "bearer_account_id": s.bearer_account_id,
                    })
                })
                .unwrap_or(Value::Null))
        }

        // ── Provider configs, auth URLs, response parsers ────────────
        "provider_configs" => Ok(json!({
            "claude": claude_oauth_config_json(),
            "codex": codex_oauth_config_json(),
            "kimi": kimi_oauth_config_json(),
        })),
        "claude_build_auth_url" => claude_build_auth_url(bool_arg(payload, "use_loopback", false)),
        "codex_build_auth_url" => codex_build_auth_url(),
        "auth_url" => {
            if str_arg(payload, "provider") == "claude" {
                claude_build_auth_url(bool_arg(payload, "use_loopback", false))
            } else {
                codex_build_auth_url()
            }
        }
        "parse_callback_input" => Ok(parse_callback_input(str_arg(payload, "raw"))),
        "explain_exchange_failure" => Ok(Value::String(explain_exchange_failure(
            i64_arg(payload, "status", 0),
            str_arg(payload, "body"),
            str_arg(payload, "provider"),
        ))),
        "codex_refresh_error_code" => {
            let code = codex_refresh_error_code(payload.get("payload"));
            Ok(json!({
                "code": code,
                "terminal": is_terminal_codex_refresh_error(&code),
            }))
        }
        "build_claude_token_data" => build_claude_token_data(
            payload.get("data").unwrap_or(&Value::Null),
            f64_arg(payload, "now", 0.0),
            bool_arg(payload, "from_browser", false),
            i64_arg(payload, "status_code", 200),
        ),
        "build_codex_token_data" => build_codex_token_data(
            payload.get("data").unwrap_or(&Value::Null),
            f64_arg(payload, "now", 0.0),
            bool_arg(payload, "from_browser", false),
            i64_arg(payload, "status_code", 200),
        ),
        "codex_parse_device_usercode" => {
            codex_parse_device_usercode(i64_arg(payload, "status", 0), str_arg(payload, "body"))
        }
        "codex_parse_device_poll" => {
            codex_parse_device_poll(i64_arg(payload, "status", 0), str_arg(payload, "body"))
        }
        "kimi_header_text" => Ok(Value::String(kimi_header_text(
            payload.get("value"),
            str_arg(payload, "fallback"),
        ))),
        "kimi_identity_headers" => Ok(Value::Object(kimi_identity_headers(
            str_arg(payload, "version"),
            str_arg(payload, "device_name"),
            str_arg(payload, "device_model"),
            str_arg(payload, "os_version"),
            str_arg(payload, "device_id"),
        ))),
        "kimi_oauth_error" => {
            let empty = Map::new();
            let (code, desc) = kimi_oauth_error(obj_arg(payload, "data").unwrap_or(&empty));
            Ok(json!([code, desc]))
        }
        "kimi_positive_seconds" => Ok(Value::from(positive_seconds(payload.get("value")))),
        "kimi_https_url" => Ok(Value::String(valid_https_url(payload.get("value")))),
        "kimi_token_record" => {
            let empty = Map::new();
            Ok(kimi_token_record(
                obj_arg(payload, "data").unwrap_or(&empty),
                str_arg(payload, "device_id"),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "kimi_parse_device_code_response" => {
            let empty = Map::new();
            kimi_parse_device_code_response(
                i64_arg(payload, "status", 0),
                obj_arg(payload, "data").unwrap_or(&empty),
            )
        }
        "kimi_parse_device_poll_response" => {
            let empty = Map::new();
            kimi_parse_device_poll_response(
                i64_arg(payload, "status", 0),
                obj_arg(payload, "data").unwrap_or(&empty),
                str_arg(payload, "device_id"),
                f64_arg(payload, "now", 0.0),
            )
        }
        "kimi_classify_refresh_response" => {
            let empty = Map::new();
            Ok(kimi_classify_refresh_response(
                i64_arg(payload, "status", 0),
                obj_arg(payload, "data").unwrap_or(&empty),
                str_arg(payload, "refresh_tok"),
                str_arg(payload, "device_id"),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "evaluate_token_expiry" => Ok(evaluate_token_expiry(
            obj_arg(payload, "stored"),
            f64_arg(payload, "now", 0.0),
            f64_arg(payload, "buffer", 300.0),
        )),

        // ── Cloaking & Outbound Headers ──────────────────────────────
        "outbound_constants" => Ok(outbound_constants_json()),
        "compute_billing_fingerprint" => Ok(Value::String(compute_billing_fingerprint(
            str_arg(payload, "message_text"),
            opt_str_arg(payload, "version").unwrap_or(CLAUDE_CODE_VERSION),
        ))),
        "billing_header_text" => Ok(Value::String(billing_header_text(
            str_arg(payload, "fingerprint_source"),
            opt_str_arg(payload, "version"),
        ))),
        "claude_oauth_url" => Ok(Value::String(claude_oauth_url(str_arg(payload, "url")))),
        "merge_betas" => Ok(Value::String(merge_betas(
            str_arg(payload, "existing"),
            bool_arg(payload, "has_tools", false),
        ))),
        "apply_claude_cloak" | "cloak" => {
            let (body, reverse) = apply_claude_cloak(payload.get("body").unwrap_or(&Value::Null))?;
            Ok(json!({"body": body, "reverse": Value::Object(reverse)}))
        }
        "restore_claude_tool_names" => {
            let empty = Map::new();
            let rev = obj_arg(payload, "reverse").unwrap_or(&empty);
            Ok(restore_claude_tool_names(
                payload.get("tool_calls").unwrap_or(&Value::Null),
                rev,
            ))
        }
        "codex_tier_models" => Ok(json!(codex_tier_models(str_arg(payload, "plan_type")))),
        "validate_codex_account_proof" => {
            validate_codex_account_proof(
                str_arg(payload, "account_id"),
                str_arg(payload, "bearer_account"),
                opt_str_arg(payload, "expected_account_id"),
                &string_vec_arg(payload, "codex_account_fingerprints"),
                bool_arg(payload, "require_codex_account_proof", false),
            )?;
            Ok(Value::Bool(true))
        }
        "build_codex_headers" => {
            let empty = Map::new();
            let hdrs = build_codex_headers(
                obj_arg(payload, "existing_headers").unwrap_or(&empty),
                str_arg(payload, "model"),
                str_arg(payload, "client_version"),
                str_arg(payload, "user_agent"),
                opt_str_arg(payload, "affinity_id"),
                str_arg(payload, "account_id"),
                str_arg(payload, "turn_state"),
            );
            Ok(Value::Object(hdrs))
        }
        "build_claude_headers" => {
            let empty = Map::new();
            let hdrs = build_claude_headers(
                obj_arg(payload, "existing_headers").unwrap_or(&empty),
                bool_arg(payload, "has_tools", false),
                str_arg(payload, "token"),
                &mut state.claude_sessions,
            );
            Ok(Value::Object(hdrs))
        }
        "claude_session_id_for_token" => Ok(Value::String(
            state
                .claude_sessions
                .get_or_create(str_arg(payload, "token")),
        )),
        "claude_session_id_clear" => {
            state.claude_sessions.clear();
            Ok(Value::Bool(true))
        }
        "claude_session_id_len" => Ok(Value::from(state.claude_sessions.len())),

        // ── Subscriptions, Pricing, Tiers ────────────────────────────
        "canonical_subscription_id" => Ok(Value::String(canonical_subscription_id(str_arg(
            payload, "value",
        )))),
        "is_folded_plan_template" => Ok(Value::Bool(is_folded_plan_template(str_arg(
            payload,
            "template_key",
        )))),
        "companion_credit_provider_id" => Ok(Value::String(companion_credit_provider_id(str_arg(
            payload,
            "subscription_id",
        )))),
        "subscription_id_from_credit_provider" => Ok(subscription_id_from_credit_provider(
            str_arg(payload, "provider_id"),
        )
        .map(Value::String)
        .unwrap_or(Value::Null)),
        "primary_provider_id_for_subscription" => Ok(primary_provider_id_for_subscription(
            str_arg(payload, "subscription_id"),
        )
        .map(Value::String)
        .unwrap_or(Value::Null)),
        "classify_provider" => {
            let plans = string_set_arg(payload, "plan_subscription_ids");
            let (role, sub) = classify_provider(str_arg(payload, "provider_id"), &plans);
            Ok(json!([role, sub]))
        }
        "companion_api_preset" => Ok(companion_api_preset(str_arg(payload, "subscription_id"))),
        "resolve_companion_base_url" => Ok(Value::String(resolve_companion_base_url(
            str_arg(payload, "subscription_id"),
            opt_str_arg(payload, "custom_base_url"),
        )?)),
        "preferred_provider_rank" => {
            let plans = string_set_arg(payload, "plan_subscription_ids");
            Ok(Value::from(preferred_provider_rank(
                str_arg(payload, "provider_id"),
                str_arg(payload, "preferred_provider_id"),
                &plans,
            )))
        }
        "channel_tier" => {
            let plans = string_set_arg(payload, "plan_subscription_ids");
            Ok(Value::from(channel_tier(
                str_arg(payload, "provider_id"),
                &plans,
            )))
        }
        "oauth_subscription_specs" => Ok(Value::Array(oauth_subscription_specs_json())),
        "build_plan_specs" => Ok(Value::Array(build_plan_specs_from_templates(arr_arg(
            payload,
            "templates",
        )))),
        "build_subscription_specs" => Ok(Value::Array(build_subscription_specs(
            arr_arg(payload, "templates"),
            bool_arg(payload, "include_folded", false),
        ))),
        "subscription_prices_catalog" => Ok(subscription_prices_catalog_json()),
        "extract_exchange_rate" => Ok(extract_exchange_rate(payload.get("pricing_data"))),
        "subscription_price" | "pricing" => {
            let rate = payload
                .as_object()
                .and_then(|o| o.get("rate"))
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite());
            Ok(subscription_price(
                str_arg(payload, "provider"),
                rate,
                opt_str_arg(payload, "selected_tier"),
                bool_arg(payload, "cleared", false),
            ))
        }
        "build_subscription_pricing" => Ok(build_subscription_pricing(
            arr_arg(payload, "subscriptions"),
            payload.get("exchange").unwrap_or(&Value::Null),
            obj_arg(payload, "selections"),
            obj_arg(payload, "detected"),
        )),
        "normalize_subscription_tiers" => Ok(Value::Object(normalize_subscription_tiers(
            payload.get("value").unwrap_or(&Value::Null),
        )?)),
        "tier_selections" => Ok(Value::Object(tier_selections(
            payload.get("document").unwrap_or(&Value::Null),
        ))),
        "retain_private_tiers" => retain_private_tiers(
            payload.get("candidate").unwrap_or(&Value::Null),
            payload.get("current").unwrap_or(&Value::Null),
            bool_arg(payload, "tier_mutation", false),
        ),
        "selectable_tier_names" => Ok(json!(selectable_tier_names(str_arg(payload, "provider"))?)),
        "validate_tier" => Ok(Value::String(validate_tier(
            str_arg(payload, "provider"),
            opt_str_arg(payload, "tier"),
        )?)),
        "detect_codex_tier" => Ok(detect_codex_tier(
            arr_arg(payload, "subscriptions"),
            payload.get("codex_token"),
        )),

        // ── Accounts & Plan Accounts ─────────────────────────────────
        "account_default_scope" => Ok(Value::String(
            account_default_scope(str_arg(payload, "method")).to_owned(),
        )),
        "account_id_for_credential" => Ok(Value::String(account_id_for_credential(
            str_arg(payload, "provider"),
            str_arg(payload, "credential_id"),
        ))),
        "subject_fingerprint" => Ok(Value::String(subject_fingerprint(
            str_arg(payload, "provider"),
            str_arg(payload, "api_key"),
        ))),
        "credit_subject_fingerprint" => Ok(Value::String(credit_subject_fingerprint(
            str_arg(payload, "provider"),
            str_arg(payload, "api_key"),
            str_arg(payload, "base_url"),
        ))),
        "secret_payload" => Ok(Value::String(secret_payload(str_arg(payload, "api_key")))),
        "validate_alias" => Ok(Value::String(validate_alias(payload.get("value"))?)),
        "plan_access" => Ok(plan_access(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
        )
        .cloned()
        .map(Value::Object)
        .unwrap_or(Value::Null)),
        "plan_credentials" => Ok(Value::Array(plan_credentials(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
        ))),
        "build_credential" => build_credential(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            str_arg(payload, "credential_id"),
            str_arg(payload, "secret_reference"),
        ),
        "authored_plan_wires" => Ok(json!(authored_plan_wires_from_template(
            payload.get("template")
        ))),
        "reconcile_plan_supply" => {
            let (doc, withdrawn) = reconcile_plan_supply(
                payload.get("document").unwrap_or(&Value::Null),
                str_arg(payload, "provider"),
                &string_vec_arg(payload, "authored_wires"),
                arr_arg(payload, "probed_models"),
            );
            Ok(json!({"document": doc, "withdrawn": withdrawn}))
        }
        "rekey_bundle_identity" => Ok(rekey_bundle_identity(
            payload.get("bundle").unwrap_or(&Value::Null),
            str_arg(payload, "provider_id"),
            str_arg(payload, "display_name"),
            str_arg(payload, "brand"),
            str_arg(payload, "base_url"),
        )),
        "plan_account_rows" => Ok(Value::Array(plan_account_rows(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            arr_arg(payload, "account_rows"),
        ))),
        "credential_for_account" => Ok(credential_for_account(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            str_arg(payload, "account_id"),
        )
        .unwrap_or(Value::Null)),
        "credit_base_url" => Ok(Value::String(credit_base_url(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
        ))),
        "credit_account_rows" => Ok(Value::Array(credit_account_rows(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            arr_arg(payload, "account_rows"),
        ))),
        "confirmed_model_count_many" => Ok(Value::from(confirmed_model_count_many(
            payload.get("document").unwrap_or(&Value::Null),
            &string_vec_arg(payload, "provider_ids"),
        ))),
        "project_inventory" => Ok(project_inventory(
            payload.get("document").unwrap_or(&Value::Null),
            i64_arg(payload, "revision", 0),
            str_arg(payload, "provider"),
            arr_arg(payload, "rows"),
            bool_arg(payload, "is_plan", false),
            f64_arg(payload, "now", 0.0),
        )),
        "project_directory" => {
            let empty = Map::new();
            Ok(project_directory(
                payload.get("document").unwrap_or(&Value::Null),
                i64_arg(payload, "revision", 0),
                arr_arg(payload, "specs"),
                obj_arg(payload, "oauth_tokens").unwrap_or(&empty),
                i64_arg(payload, "antigravity_cached_model_count", 0).max(0) as usize,
                bool_arg(payload, "is_personal_tenant", false),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "issued_default_row" => Ok(issued_default_row(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            str_arg(payload, "namespace"),
        )?
        .unwrap_or(Value::Null)),
        "issued_for_account_row" => issued_for_account_row(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            str_arg(payload, "namespace"),
            str_arg(payload, "account_id"),
        ),

        // ── Account Usage Records ────────────────────────────────────
        "observed_usage_tokens" => Ok(Value::from(observed_usage_tokens(payload.get("usage")))),
        "summarize_request_records" => Ok(summarize_request_records(
            arr_arg(payload, "records"),
            &string_vec_arg(payload, "account_ids"),
            str_arg(payload, "provider"),
        )),
        "summarize_subscription_records" => Ok(summarize_subscription_records(
            arr_arg(payload, "records"),
            &string_vec_arg(payload, "plan_provider_ids"),
        )),
        "compile_conversation_turns" => Ok(compile_conversation_turns(arr_arg(payload, "turns"))),
        "aggregate_account_usage" => Ok(aggregate_account_usage(
            arr_arg(payload, "compiled_entries"),
            str_arg(payload, "provider"),
            &string_vec_arg(payload, "account_ids"),
            i64_arg(payload, "total_conversations", 0).max(0) as usize,
        )),
        "aggregate_subscription_usage" => Ok(aggregate_subscription_usage(
            arr_arg(payload, "compiled_entries"),
            &string_vec_arg(payload, "plan_provider_ids"),
            i64_arg(payload, "total_conversations", 0).max(0) as usize,
        )),

        // ── Codex Catalog & Version ──────────────────────────────────
        "normalise_codex_models" => Ok(Value::Array(normalise_codex_models(
            payload.get("payload").unwrap_or(&Value::Null),
        )?)),
        "evaluate_registration_evidence" => Ok(evaluate_registration_evidence(
            payload.get("payload").unwrap_or(&Value::Null),
            arr_arg(payload, "rows"),
            str_arg(payload, "fingerprint"),
        )
        .unwrap_or(Value::Null)),
        "registration_requires_catalog" => Ok(Value::Bool(registration_requires_catalog(
            payload.get("document"),
            arr_arg(payload, "cache_models"),
            str_arg(payload, "fingerprint"),
        ))),
        "codex_catalog_status" => Ok(codex_catalog_status(
            payload.get("cache").unwrap_or(&Value::Null),
            f64_arg(payload, "now", 0.0),
            str_arg(payload, "last_error"),
        )),
        "next_refresh_interval" => Ok(json!(next_refresh_interval(
            f64_arg(payload, "current", 180.0),
            payload.get("result").unwrap_or(&Value::Null),
            bool_arg(payload, "explicit_wake", false),
        ))),
        "token_refresh_poll_interval" => Ok(json!(token_refresh_poll_interval(
            f64_arg(payload, "interval", 180.0),
            payload.get("stored"),
            f64_arg(payload, "now", 0.0),
        ))),
        "parse_semver_tuple" => Ok(json!(parse_semver_tuple(str_arg(payload, "version"))?)),
        "max_codex_version" => Ok(Value::String(max_codex_version(
            str_arg(payload, "a"),
            str_arg(payload, "b"),
        ))),
        "evaluate_codex_version_cache" => Ok(evaluate_codex_version_cache(
            payload.get("cached"),
            str_arg(payload, "floor"),
            f64_arg(payload, "now", 0.0),
        )),
        "validate_codex_version_string" => Ok(Value::Bool(validate_codex_version_string(str_arg(
            payload, "version",
        )))),
        "codex_user_agent_for_version" => Ok(Value::String(codex_user_agent_for_version(str_arg(
            payload, "version",
        )))),

        // ── Codex Usage Reset Credits ────────────────────────────────
        "bounded_text" => Ok(Value::String(bounded_text(
            payload.get("value"),
            i64_arg(payload, "limit", 0).max(0) as usize,
        ))),
        "codex_usage_identity" => Ok(codex_usage_identity(
            payload.get("stored"),
            str_arg(payload, "owner_user_id"),
        )
        .unwrap_or(Value::Null)),
        "normalise_usage_entry" => Ok(normalise_usage_entry(
            payload.get("raw").unwrap_or(&Value::Null),
        )
        .unwrap_or(Value::Null)),
        "parse_usage_cache_document" => Ok(Value::Object(parse_usage_cache_document(
            payload.get("raw"),
            bool_arg(payload, "strict", false),
            bool_arg(payload, "file_exists", false),
        )?)),
        "entry_recency" => {
            let empty = Map::new();
            Ok(Value::from(entry_recency(
                obj_arg(payload, "entry").unwrap_or(&empty),
            )))
        }
        "retain_usage_entry" => {
            let empty = Map::new();
            Ok(Value::Bool(retain_entry(
                obj_arg(payload, "entry").unwrap_or(&empty),
                i64_arg(payload, "now", 0),
            )))
        }
        "prepare_usage_entries_for_write" => {
            let empty = Map::new();
            let now = payload
                .as_object()
                .and_then(|o| o.get("now"))
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));
            Ok(prepare_entries_for_write(
                obj_arg(payload, "entries").unwrap_or(&empty),
                now,
            ))
        }
        "parse_usage_available_count" => Ok(parse_usage_available_count(
            payload.get("payload").unwrap_or(&Value::Null),
        )
        .map(Value::from)
        .unwrap_or(Value::Null)),
        "parse_iso_timestamp" => Ok(parse_iso_timestamp(payload.get("value"))
            .map(Value::from)
            .unwrap_or(Value::Null)),
        "parse_credit_details" => Ok(Value::Array(parse_credit_details(
            payload.get("payload").unwrap_or(&Value::Null),
        ))),
        "credit_set_fingerprint" => Ok(Value::String(credit_set_fingerprint(
            str_arg(payload, "account_fingerprint"),
            arr_arg(payload, "details"),
        ))),
        "build_available_entry" => {
            let empty = Map::new();
            Ok(build_available_entry(
                obj_arg(payload, "identity").unwrap_or(&empty),
                i64_arg(payload, "available_count", 0),
                arr_arg(payload, "details"),
                obj_arg(payload, "previous"),
                i64_arg(payload, "now", 0),
            ))
        }
        "build_unknown_entry" => {
            let empty = Map::new();
            Ok(build_unknown_entry(
                obj_arg(payload, "identity").unwrap_or(&empty),
                str_arg(payload, "reason"),
                i64_arg(payload, "now", 0),
                i64_arg(payload, "retry_at", 0),
            ))
        }
        "usage_needs_refresh" => Ok(Value::Bool(needs_refresh(
            obj_arg(payload, "entry"),
            i64_arg(payload, "now", 0),
        ))),
        "project_usage_reset" => Ok(project_usage_reset(
            obj_arg(payload, "entry"),
            i64_arg(payload, "now", 0),
            bool_arg(payload, "refreshing", false),
            opt_str_arg(payload, "missing_reason").unwrap_or("not_checked"),
        )),
        "select_redeem_request_id" => Ok(Value::String(select_redeem_request_id(
            obj_arg(payload, "entry"),
            str_arg(payload, "credit_id"),
            i64_arg(payload, "now", 0),
        ))),
        "classify_consume_response" => Ok(classify_consume_response(
            i64_arg(payload, "status", 0),
            payload.get("payload"),
        )),
        "filter_clear_usage_entries" => {
            let empty = Map::new();
            let (kept, removed) = filter_clear_usage_entries(
                obj_arg(payload, "entries").unwrap_or(&empty),
                str_arg(payload, "account_id"),
                opt_str_arg(payload, "owner_user_id"),
                bool_arg(payload, "clear_all", false),
            );
            Ok(json!({"kept": Value::Object(kept), "removed": removed}))
        }

        // ── Routing Sync / Codex Baseline / History / Grants ─────────
        "baseline_codex_history" => baseline_codex_history(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "account_fingerprint"),
            payload.get("catalog_rows").unwrap_or(&Value::Null),
            bool_arg(payload, "preserve_complete", false),
        ),
        "has_complete_codex_history" => Ok(Value::Bool(has_complete_codex_history(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "fingerprint"),
        ))),
        "apply_codex_history" => {
            let wire_pending_eligible: HashMap<String, bool> =
                obj_arg(payload, "wire_pending_eligible")
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| (k.clone(), v.as_bool().unwrap_or(false)))
                            .collect()
                    })
                    .unwrap_or_default();
            apply_codex_history(
                payload.get("previous").unwrap_or(&Value::Null),
                payload.get("candidate").unwrap_or(&Value::Null),
                str_arg(payload, "account_fingerprint"),
                &string_set_arg(payload, "wires"),
                &string_set_arg(payload, "visible_wires"),
                &wire_pending_eligible,
            )
        }
        "suppress_recreated_codex_grants" => Ok(suppress_recreated_codex_grants(
            payload.get("previous").unwrap_or(&Value::Null),
            payload.get("candidate").unwrap_or(&Value::Null),
        )),
        "restrict_to_observed_account" => restrict_to_observed_account(
            payload.get("candidate").unwrap_or(&Value::Null),
            payload.get("imported").unwrap_or(&Value::Null),
            str_arg(payload, "fingerprint"),
        ),
        "preserve_codex_offering_ids" => Ok(preserve_codex_offering_ids(
            payload.get("previous").unwrap_or(&Value::Null),
            payload.get("incoming").unwrap_or(&Value::Null),
        )),
        "default_grant_new_codex_supply" => Ok(default_grant_new_codex_supply(
            payload.get("previous").unwrap_or(&Value::Null),
            payload.get("candidate").unwrap_or(&Value::Null),
            str_arg(payload, "account_fingerprint"),
            &string_hashset_arg(payload, "wires"),
            &string_hashset_arg(payload, "visible_wires"),
        )),
        "default_grant_new_subscription_supply" => Ok(default_grant_new_subscription_supply(
            payload.get("previous").unwrap_or(&Value::Null),
            payload.get("candidate").unwrap_or(&Value::Null),
            payload.get("admitted").unwrap_or(&Value::Null),
            payload.get("plan_document").unwrap_or(&Value::Null),
            str_arg(payload, "entry_id"),
        )),
        "merge_managed_oauth_collections" => Ok(merge_managed_oauth_collections(
            payload.get("current_document").unwrap_or(&Value::Null),
            payload.get("plan_document").unwrap_or(&Value::Null),
            payload.get("candidate").unwrap_or(&Value::Null),
            str_arg(payload, "entry_id"),
            str_arg(payload, "entry_oauth"),
            &string_hashset_arg(payload, "managed_tier_tags"),
        )),
        "managed_oauth_status_projection" => Ok(managed_oauth_status_projection(
            str_arg(payload, "provider_id"),
            payload.get("document").unwrap_or(&Value::Null),
        )),

        // ── Flow Manager, Relay HTML, Antigravity, Turn State ────────
        "relay_html_template" => Ok(Value::String(RELAY_HTML.to_owned())),
        "render_relay_html" | "relay_html" => Ok(render_relay_html(
            str_arg(payload, "provider"),
            str_arg(payload, "request_path"),
            str_arg(payload, "expected_state"),
        )),
        "exchange_error_kind" => Ok(Value::String(
            exchange_error_kind(i64_arg(payload, "status_code", 0)).to_owned(),
        )),
        "validate_callback_exchange" => Ok(validate_callback_exchange(
            obj_arg(payload, "flow"),
            str_arg(payload, "code"),
            str_arg(payload, "state"),
            i64_arg(payload, "owner_user_id", 0),
            bool_arg(payload, "manual", false),
        )),
        "is_flow_expired" => Ok(Value::Bool(is_flow_expired(
            obj_arg(payload, "flow"),
            f64_arg(payload, "now", 0.0),
            f64_arg(payload, "default_timeout", 300.0),
        ))),
        "project_oauth_status" => {
            let empty = Map::new();
            Ok(project_oauth_status(
                str_arg(payload, "provider"),
                obj_arg(payload, "flow"),
                obj_arg(payload, "stored"),
                obj_arg(payload, "provider_status").unwrap_or(&empty),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "validate_codex_destination" => Ok(Value::Bool(validate_codex_destination(str_arg(
            payload, "endpoint",
        )))),
        "validate_scoped_native_headers" => {
            validate_scoped_native_headers(
                payload.get("headers").unwrap_or(&Value::Null),
                &string_vec_arg(payload, "account_fingerprints"),
            )?;
            Ok(Value::Bool(true))
        }
        "validate_desktop_snapshot" => Ok(validate_desktop_snapshot(
            payload.get("value"),
            str_arg(payload, "account"),
            f64_arg(payload, "now", 0.0),
        )),
        "validate_antigravity_manifest" => {
            validate_antigravity_manifest(str_arg(payload, "raw_json"))
        }
        "antigravity_text_delta" => Ok(Value::String(antigravity_text_delta(
            payload.get("frame").unwrap_or(&Value::Null),
            opt_str_arg(payload, "session_id"),
        ))),
        "antigravity_offers_personal_login" => Ok(Value::Bool(antigravity_offers_personal_login(
            payload.get("initialized").unwrap_or(&Value::Null),
        ))),
        "antigravity_session_models" => Ok(Value::Array(antigravity_session_models(
            payload.get("session").unwrap_or(&Value::Null),
        ))),
        "antigravity_normalize_models" => Ok(Value::Array(antigravity_normalize_models(
            payload.get("models").unwrap_or(&Value::Null),
        ))),
        "antigravity_permission_outcome" => Ok(antigravity_permission_outcome(
            payload.get("frame").unwrap_or(&Value::Null),
        )),
        "turn_state_get" => Ok(Value::String(
            state.turn_states.get(str_arg(payload, "task_id")),
        )),
        "turn_state_observe" => {
            state
                .turn_states
                .observe(str_arg(payload, "task_id"), str_arg(payload, "value"));
            Ok(Value::Bool(true))
        }
        "turn_state_observe_headers" => {
            let empty = Map::new();
            state.turn_states.observe_headers(
                str_arg(payload, "task_id"),
                obj_arg(payload, "headers").unwrap_or(&empty),
            );
            Ok(Value::Bool(true))
        }
        "turn_state_release" => {
            state.turn_states.release(str_arg(payload, "task_id"));
            Ok(Value::Bool(true))
        }
        "safe_expiry_f64" => Ok(json!(safe_expiry_f64(payload.get("value")))),

        // ── Native Codex Login, Local/Shared Login, Token Store ──────
        "codex_native_child_env_and_revision" => {
            let empty = Map::new();
            Ok(codex_native_child_env_and_revision(
                obj_arg(payload, "environment").unwrap_or(&empty),
                str_arg(payload, "home"),
                opt_str_arg(payload, "shell"),
            ))
        }
        "codex_native_launch_command" => Ok(codex_native_launch_command(
            opt_str_arg(payload, "shell"),
            opt_str_arg(payload, "codex_home"),
            opt_str_arg(payload, "codex_executable"),
            bool_arg(payload, "is_windows", false),
        )),
        "codex_native_validate_ceiling" => Ok(codex_native_validate_ceiling(
            str_arg(payload, "raw"),
            f64_arg(payload, "exchange_seconds", 4.0),
            f64_arg(payload, "default_ceiling", 30.0),
            f64_arg(payload, "ceiling_limit", 300.0),
        )),
        "codex_native_learn_budget" => Ok(codex_native_learn_budget(
            arr_arg(payload, "entries"),
            str_arg(payload, "provenance"),
            f64_arg(payload, "observed", 0.0),
            f64_arg(payload, "exchange_seconds", 4.0),
            f64_arg(payload, "ceiling", 30.0),
            f64_arg(payload, "decay", 0.75),
            i64_arg(payload, "max_entries", 16).max(1) as usize,
        )),
        "codex_native_recheck_home_failure" => {
            Ok(Value::String(codex_native_recheck_home_failure(
                str_arg(payload, "issue"),
                str_arg(payload, "home_issue"),
            )))
        }
        "codex_native_validate_hello" => Ok(codex_native_validate_hello(
            payload.get("hello").unwrap_or(&Value::Null),
        )),
        "codex_native_extract_policy" => Ok(codex_native_extract_policy(
            payload.get("config_resp").unwrap_or(&Value::Null),
            payload.get("req_resp").unwrap_or(&Value::Null),
        )),
        "codex_native_validate_account" => Ok(codex_native_validate_account(
            payload.get("account_resp").unwrap_or(&Value::Null),
        )),
        "codex_native_source_revision" => {
            let empty = Map::new();
            Ok(codex_native_source_revision(
                obj_arg(payload, "environment").unwrap_or(&empty),
                str_arg(payload, "home"),
                str_arg(payload, "codex_home"),
                opt_str_arg(payload, "shell"),
                opt_str_arg(payload, "executable"),
            ))
        }
        "codex_native_decide_publication" => {
            let session_born = payload
                .as_object()
                .and_then(|o| o.get("session_born"))
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite());
            Ok(codex_native_decide_publication(
                payload.get("context").unwrap_or(&Value::Null),
                str_arg(payload, "fresh_home_issue"),
                bool_arg(payload, "entry_home_unverifiable", false),
                bool_arg(payload, "startup_exhausted", false),
                f64_arg(payload, "exhausted_until", 0.0),
                session_born,
                f64_arg(payload, "now", 0.0),
                f64_arg(payload, "context_ttl", 30.0),
                f64_arg(payload, "context_max_age", 120.0),
            ))
        }
        "codex_read_file_login" => {
            let expected_uid = payload
                .as_object()
                .and_then(|o| o.get("expected_uid"))
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            Ok(codex_read_file_login(
                str_arg(payload, "expected_account_id"),
                opt_str_arg(payload, "codex_home"),
                str_arg(payload, "home_dir"),
                obj_arg(payload, "command_settings"),
                bool_arg(payload, "command_verified", false),
                expected_uid,
                bool_arg(payload, "is_windows", false),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "codex_shared_filter_agents" => Ok(Value::Array(codex_shared_filter_agents(
            arr_arg(payload, "agents"),
            i64_arg(payload, "owner", 0),
        ))),
        "codex_shared_validate_reference" => {
            let local_owner_id = payload
                .as_object()
                .and_then(|o| o.get("local_owner_id"))
                .and_then(Value::as_i64);
            Ok(codex_shared_validate_reference(
                payload.get("reference").unwrap_or(&Value::Null),
                local_owner_id,
            ))
        }
        "codex_shared_classify_recovery" => codex_shared_classify_recovery(
            payload.get("snapshot").unwrap_or(&Value::Null),
            payload.get("reference").unwrap_or(&Value::Null),
        ),
        "codex_shared_decide_reconcile" => Ok(codex_shared_decide_reconcile(
            payload.get("stored"),
            bool_arg(payload, "file_exists", false),
            bool_arg(payload, "explicit", false),
            bool_arg(payload, "shared_disabled", false),
            f64_arg(payload, "now", 0.0),
        )),
        "validate_native_codex_source" => {
            let fallback = payload
                .as_object()
                .and_then(|o| o.get("fallback_local_owner"))
                .and_then(Value::as_i64);
            validate_native_codex_source(
                payload.get("stored"),
                i64_arg(payload, "boundary_owner", 0),
                str_arg(payload, "boundary_tenant"),
                fallback,
                bool_arg(payload, "shared_owner_matches_local", false),
            )
        }
        "validate_codex_account_snapshot" => validate_codex_account_snapshot(
            obj_arg(payload, "stored"),
            str_arg(payload, "expected_subject"),
        ),
        "token_store_validate_provider" => Ok(Value::String(token_store_validate_provider(
            opt_str_arg(payload, "provider"),
        )?)),
        "token_store_sf_key" => Ok(Value::String(token_store_sf_key(
            str_arg(payload, "provider"),
            str_arg(payload, "refresh_tok"),
        ))),
        "token_store_eval_singleflight" => Ok(token_store_eval_singleflight(
            obj_arg(payload, "current"),
            str_arg(payload, "refresh_tok"),
            f64_arg(payload, "now", 0.0),
            bool_arg(payload, "require_current", false),
        )),
        "token_store_prepare_save" => Ok(token_store_prepare_save(
            payload.get("token_data"),
            f64_arg(payload, "now", 0.0),
        )),
        "token_store_merge_shared_snapshot" => Ok(token_store_merge_shared_snapshot(
            payload.get("snapshot").unwrap_or(&Value::Null),
            payload.get("reference").unwrap_or(&Value::Null),
        )),

        // ── Accounts Lifecycle, Plan Accounts & Outbound Ops ─────────
        "accounts_complete_oauth" => Ok(Value::Array(accounts_complete_oauth(
            arr_arg(payload, "rows"),
            str_arg(payload, "namespace"),
            str_arg(payload, "account_id"),
            bool_arg(payload, "reauth", false),
            str_arg(payload, "method"),
            str_arg(payload, "verified_subject"),
            payload.get("expires_at").unwrap_or(&Value::Null),
            str_arg(payload, "secret_reference"),
        )?)),
        "accounts_bind_local_cli" => accounts_bind_local_cli(
            arr_arg(payload, "rows"),
            str_arg(payload, "namespace"),
            str_arg(payload, "verified_subject"),
            f64_arg(payload, "verified_at", 0.0),
        ),
        "accounts_clear_local_cli" => Ok(accounts_clear_local_cli(
            arr_arg(payload, "rows"),
            str_arg(payload, "namespace"),
        )),
        "accounts_check_duplicate_subject" => {
            accounts_check_duplicate_subject(
                arr_arg(payload, "rows"),
                str_arg(payload, "subject"),
                opt_str_arg(payload, "exclude_account_id"),
                &string_vec_arg(payload, "legacy_subjects"),
                bool_arg(payload, "is_credit", false),
            )?;
            Ok(Value::Bool(true))
        }
        "accounts_apply_plan_add" => accounts_apply_plan_add(
            payload.get("document").unwrap_or(&Value::Null),
            arr_arg(payload, "rows"),
            str_arg(payload, "provider"),
            str_arg(payload, "namespace"),
            str_arg(payload, "subject"),
            payload.get("alias"),
            str_arg(payload, "credential_id"),
            str_arg(payload, "secret_reference"),
            str_arg(payload, "key_hint"),
            bool_arg(payload, "is_credit", false),
        ),
        "accounts_apply_plan_rekey" => accounts_apply_plan_rekey(
            payload.get("document").unwrap_or(&Value::Null),
            arr_arg(payload, "rows"),
            str_arg(payload, "provider"),
            str_arg(payload, "namespace"),
            str_arg(payload, "account_id"),
            str_arg(payload, "credential_id"),
            str_arg(payload, "subject"),
            payload.get("alias"),
            bool_arg(payload, "has_alias", false),
            str_arg(payload, "secret_reference"),
            str_arg(payload, "key_hint"),
            bool_arg(payload, "is_credit", false),
            opt_str_arg(payload, "effective_base_url"),
        ),
        "accounts_apply_update" => accounts_apply_update(
            payload.get("document").unwrap_or(&Value::Null),
            arr_arg(payload, "rows"),
            str_arg(payload, "provider"),
            str_arg(payload, "namespace"),
            str_arg(payload, "account_id"),
            str_arg(payload, "action"),
            payload.get("alias"),
            str_arg(payload, "branch"),
            obj_arg(payload, "credential"),
            opt_str_arg(payload, "legacy_subject"),
        ),
        "accounts_bind_row" => accounts_bind_row(
            arr_arg(payload, "rows"),
            str_arg(payload, "namespace"),
            opt_str_arg(payload, "account_id"),
        ),
        "accounts_reject_generation" => accounts_reject_generation(
            arr_arg(payload, "rows"),
            str_arg(payload, "namespace"),
            str_arg(payload, "account_id"),
            str_arg(payload, "secret_reference"),
        ),
        "accounts_revalidate_row" => Ok(Value::String(accounts_revalidate_row(
            arr_arg(payload, "rows"),
            str_arg(payload, "namespace"),
            str_arg(payload, "account_id"),
            str_arg(payload, "secret_reference"),
            f64_arg(payload, "now", 0.0),
        )?)),
        "accounts_apply_tier_change" => accounts_apply_tier_change(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            opt_str_arg(payload, "tier"),
            bool_arg(payload, "is_clear", false),
        ),
        "resolve_credit_base_url_checked" => Ok(Value::String(resolve_credit_base_url_checked(
            str_arg(payload, "provider"),
            opt_str_arg(payload, "base_url"),
            bool_arg(payload, "with_field", false),
        )?)),
        "apply_bundle_to_document" => Ok(apply_bundle_to_document(
            payload.get("document").unwrap_or(&Value::Null),
            payload.get("bundle").unwrap_or(&Value::Null),
            bool_arg(payload, "set_credit_priority", false),
        )),
        "update_credit_base_url_in_document" => Ok(update_credit_base_url_in_document(
            payload.get("document").unwrap_or(&Value::Null),
            str_arg(payload, "provider"),
            str_arg(payload, "base_url"),
        )),
        "connected_plan_targets" => Ok(json!(connected_plan_targets(
            payload.get("document").unwrap_or(&Value::Null),
            &string_vec_arg(payload, "plan_provider_ids"),
        ))),
        "build_managed_oauth_entry" => {
            let obs = payload
                .as_object()
                .and_then(|o| o.get("observed_models"))
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            Ok(build_managed_oauth_entry(
                str_arg(payload, "provider"),
                str_arg(payload, "plan_type"),
                obs,
                bool_arg(payload, "has_observed_models", false),
                arr_arg(payload, "baseline"),
                arr_arg(payload, "template_recipes"),
            ))
        }
        "evaluate_oauth_upsert_preconditions" => Ok(evaluate_oauth_upsert_preconditions(
            payload.get("document").unwrap_or(&Value::Null),
            payload.get("entry").unwrap_or(&Value::Null),
            bool_arg(payload, "has_scoped_fingerprint", false),
        )),
        "plan_reconcile_oauth_providers" => {
            let empty = Map::new();
            Ok(plan_reconcile_oauth_providers(
                obj_arg(payload, "tokens").unwrap_or(&empty),
            ))
        }
        "unavailable_oauth_statuses" => Ok(unavailable_oauth_statuses(&string_vec_arg(
            payload,
            "providers",
        ))),
        "disable_codex_seen_history" => Ok(disable_codex_seen_history(
            payload.get("document").unwrap_or(&Value::Null),
        )),
        "filter_maintained_codex_rows" => Ok(Value::Array(filter_maintained_codex_rows(
            arr_arg(payload, "rows"),
            &string_hashset_arg(payload, "maintained"),
            &string_hashset_arg(payload, "visible_wires"),
        ))),

        // ── Catalog, Usage, Version & Provider Refresh Ops ───────────
        "evaluate_codex_catalog_cache" => Ok(evaluate_codex_catalog_cache(
            payload.get("cached").unwrap_or(&Value::Null),
            bool_arg(payload, "current_account", true),
            str_arg(payload, "wanted_fingerprint"),
            str_arg(payload, "client_version"),
        )),
        "build_codex_catalog_cache_doc" => Ok(build_codex_catalog_cache_doc(
            arr_arg(payload, "rows"),
            str_arg(payload, "etag"),
            str_arg(payload, "account_fingerprint"),
            str_arg(payload, "client_version"),
            f64_arg(payload, "now", 0.0),
        )),
        "shape_codex_provider_models" => Ok(Value::Array(shape_codex_provider_models(arr_arg(
            payload, "rows",
        )))),
        "prepare_codex_catalog_request" => {
            let empty = Map::new();
            Ok(prepare_codex_catalog_request(
                str_arg(payload, "endpoint"),
                obj_arg(payload, "headers").unwrap_or(&empty),
                str_arg(payload, "token"),
                obj_arg(payload, "cache").unwrap_or(&empty),
                str_arg(payload, "client_version"),
            ))
        }
        "parse_codex_catalog_response" => {
            let empty = Map::new();
            parse_codex_catalog_response(
                i64_arg(payload, "status_code", 0),
                i64_arg(payload, "content_len", 0),
                payload.get("payload"),
                obj_arg(payload, "cache").unwrap_or(&empty),
                bool_arg(payload, "revalidate", false),
                str_arg(payload, "fingerprint"),
                obj_arg(payload, "resp_headers").unwrap_or(&empty),
                bool_arg(payload, "allow_evidence", false),
                str_arg(payload, "token"),
                str_arg(payload, "account_id"),
            )
        }
        "parse_npm_codex_version" => Ok(Value::String(parse_npm_codex_version(
            i64_arg(payload, "status_code", 0),
            payload.get("payload"),
        )?)),
        "validate_usage_json_response" => validate_usage_json_response(
            i64_arg(payload, "status", 0),
            i64_arg(payload, "content_len", 0),
            payload.get("payload"),
            str_arg(payload, "label"),
        ),
        "build_usage_refresh_entry" => {
            let empty = Map::new();
            let avail = payload
                .as_object()
                .and_then(|o| o.get("available_count"))
                .and_then(Value::as_i64);
            Ok(build_usage_refresh_entry(
                obj_arg(payload, "identity").unwrap_or(&empty),
                avail,
                arr_arg(payload, "details"),
                obj_arg(payload, "previous"),
                bool_arg(payload, "failed", false),
                i64_arg(payload, "now", 0),
            ))
        }
        "merge_usage_entry_for_write" => {
            let empty = Map::new();
            Ok(merge_usage_entry_for_write(
                obj_arg(payload, "entries").unwrap_or(&empty),
                str_arg(payload, "cache_key"),
                payload.get("entry").unwrap_or(&Value::Null),
                i64_arg(payload, "now", 0),
            ))
        }
        "apply_pending_redeem_for_write" => {
            let empty = Map::new();
            Ok(apply_pending_redeem_for_write(
                obj_arg(payload, "entries").unwrap_or(&empty),
                obj_arg(payload, "identity").unwrap_or(&empty),
                obj_arg(payload, "pending"),
                i64_arg(payload, "now", 0),
            ))
        }
        "evaluate_usage_reset_status" => Ok(evaluate_usage_reset_status(
            obj_arg(payload, "entry"),
            bool_arg(payload, "refresh_if_stale", true),
            bool_arg(payload, "quota_refresh_due", false),
            bool_arg(payload, "is_refreshing", false),
            i64_arg(payload, "now", 0),
        )),
        "invalidate_refresh_token_record" => Ok(invalidate_refresh_token_record(
            obj_arg(payload, "stored"),
            str_arg(payload, "refresh_tok"),
            str_arg(payload, "reason"),
            f64_arg(payload, "now", 0.0),
        )),
        "codex_apply_refresh_success" => {
            let empty = Map::new();
            Ok(codex_apply_refresh_success(
                obj_arg(payload, "data").unwrap_or(&empty),
                obj_arg(payload, "stored"),
                str_arg(payload, "refresh_tok"),
                str_arg(payload, "email"),
                str_arg(payload, "account_id"),
                str_arg(payload, "plan_type"),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "claude_apply_refresh_success" => {
            let empty = Map::new();
            Ok(claude_apply_refresh_success(
                obj_arg(payload, "data").unwrap_or(&empty),
                obj_arg(payload, "stored"),
                str_arg(payload, "refresh_tok"),
                f64_arg(payload, "now", 0.0),
            ))
        }
        "kimi_apply_refresh_updates" => {
            let empty = Map::new();
            Ok(kimi_apply_refresh_updates(
                obj_arg(payload, "current"),
                obj_arg(payload, "classified").unwrap_or(&empty),
            ))
        }

        _ => Err(OAuthError::value_error(format!(
            "unknown tofu-oauth operation: {op}"
        ))),
    }
}
