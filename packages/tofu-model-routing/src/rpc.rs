//! Stateful JSON-RPC dispatcher for `tofu-model-routing-cli`.
//!
//! Exposes every pure-Rust domain, candidate-compilation, health, authorization,
//! catalog, probe, provider, migration, metadata-migration, and template-supply
//! operation over both single-shot CLI subcommands and the persistent `jsonl`
//! daemon protocol.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::authorization::{
    apply_proposed_authorizations, build_cell_states, derive_cell_state,
    derive_proposed_authorizations, ProposedAuthorization,
};
use crate::bootstrap::{
    bootstrap_filter_missing_legacy, bootstrap_merge_missing_legacy_plan,
    bootstrap_parse_pending_provider, bootstrap_plan_credential_secret_repair,
    bootstrap_plan_pending_provider, carried_parse_bundle, carried_prepare_import,
};
use crate::catalog::{
    defer_incomplete_discovered_models, inherit_discovered_metadata,
    merge_missing_catalog_entities, reconcile_catalog_identities,
};
use crate::codex_grants::{
    establish_codex_baseline, history_to_json, parse_history_json, parse_observations_json,
    plan_codex_grants, ModelIdentity,
};
use crate::controls::{reasoning_choices, reasoning_controls};
use crate::display_names::{
    audit_models, canonical_display_name, display_name_issues, duplicate_display_names,
    is_derived_display_name, resolve_display_name, wire_identity_conflicts,
};
use crate::domain::{
    empty_document, normalize_document, parse_native_model_selection, ModelRef,
    NativeModelSelection, ProviderOfferingRef,
};
use crate::envelope::{
    credential_secret_display_hint, decode_credential_envelope, decode_credential_secret,
    validate_secret_put,
};
use crate::health::{classify_failure, target_for_failure, HealthTable, HealthTarget};
use crate::inference::{
    candidate_inference_metadata, profile_from_metadata, resolve_inference_profile,
    validate_inference_profile, validate_media_pricing, validate_media_profile,
};
use crate::json_util::{
    as_exact_i64, as_finite_f64, as_plain_object, py_str, py_text_or_empty, py_truthy, sha256_hex,
};
use crate::locality::is_local_inference;
use crate::metadata_migration::{
    cutover_generated_model_contexts, reconcile_generated_model_context,
    reconcile_offering_metadata,
};
use crate::migration::{
    creator_row, model_lifecycle, normalize_protocol, parse_pricing, plan_legacy_migration,
    quality_rank_of, validate_migration_plan,
};
use crate::model_defaults::{
    apply_model_defaults, index_spelling_identities, spelling_identity, spelling_key,
    unique_spelling_row, ModelDefaultsTable,
};
use crate::native_route::{
    capability_routes_for_authority, dispatch_classify_empty_primary, native_route_finalize,
    native_route_prepare, native_route_strip_wire_tools, native_route_validate_template,
    route_binding_sha256,
};
use crate::offering::{
    apply_inherited_model_fields_val, declared_context_window_val, discovery_context_budget_val,
    inherited_model_fields_val,
};
use crate::probe::{
    apply_recommendations, daily_probe_bundles, manual_probe_bundle, probe_plan_build,
    probe_plan_prepare, provider_bundle, reconcile_probe_identities, validate_probe_scope,
};
use crate::providers::{
    build_discovered_provider_bundle, build_local_provider_bundle, connection_urls,
    discovered_provider_id, listed_model_count, managed_provider_url_claimed,
    prepare_managed_provider_deletion, prepare_managed_provider_replacement,
    preserve_user_configuration, remove_provider_resources, remove_provider_resources_in_place,
    retain_discovered_models, unreferenced_secret_references, validate_local_provider_id,
};
use crate::registration::{
    model_registration_ready, prepare_registration_document, public_projection_document,
    registration_missing_fields, valid_price, validate_registration_metadata,
};
use crate::revocation::{preserve_seen_history, record_explicit_revocations};
use crate::selection::CompiledAuthority;
use crate::snapshot::{finalize_route_snapshot, legacy_route_snapshot};
use crate::subscriptions::{
    account_default_scope, canonical_subscription_id, channel_tier, classify_provider,
    companion_api_preset, companion_credit_provider_id, is_folded_plan_template,
    known_plan_subscription_ids, normalize_accounts, normalize_subscription_tiers,
    preferred_provider_rank, primary_provider_id_for_subscription, resolve_companion_base_url,
    retain_private_accounts, subscription_id_from_credit_provider,
};
use crate::template_supply::{
    apply_convergence_pass, backfill_request_faces, find_template, missing_probe_recipes,
    probe_cell_connection_headers, probe_plan, probe_transport_key, recipe_probe_entry,
    supersede_renamed_supply, transplant_bundle, ConvergencePlan, WireFaceKey,
};
use crate::traversal::{
    account_quota_rank_val, compile_candidates, compile_fallbacks, credential_authorization_val,
    eligible_accounts_val, pricing_allowed_val, traverse_candidates, CompileOptions,
};
use crate::wire::{
    grant_allows_wire_val, grant_exclusions_by_model_val, grant_for_index, grant_key,
};
use crate::world_catalog::{
    adopt_declared_name, assemble_world_catalog, converge_media_kinds, retired_model_keys,
    wc_apply_sync_pass, wc_prepare_sync,
};

/// Structured domain/RPC error preserving `ModelRoutingError` fields across the bridge.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingError {
    pub message: String,
    pub kind: String,
    pub field: String,
    pub candidates: Vec<Map<String, Value>>,
    pub error_type: &'static str,
}

impl RoutingError {
    pub fn routing(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: "model_routing_invalid".to_owned(),
            field: String::new(),
            candidates: Vec::new(),
            error_type: "ModelRoutingError",
        }
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: String::new(),
            field: String::new(),
            candidates: Vec::new(),
            error_type: "ValueError",
        }
    }

    pub fn native_route(kind: impl Into<String>) -> Self {
        Self {
            message: "Native routed execution refused".to_owned(),
            kind: kind.into(),
            field: String::new(),
            candidates: Vec::new(),
            error_type: "NativeRouteError",
        }
    }

    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = field.into();
        self
    }

    pub fn with_candidates(mut self, candidates: Vec<Map<String, Value>>) -> Self {
        self.candidates = candidates;
        self
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert(
            "error_type".into(),
            Value::String(self.error_type.to_owned()),
        );
        if !self.kind.is_empty() {
            obj.insert("kind".into(), Value::String(self.kind.clone()));
        }
        if !self.field.is_empty() {
            obj.insert("field".into(), Value::String(self.field.clone()));
        }
        if !self.candidates.is_empty() {
            obj.insert(
                "candidates".into(),
                Value::Array(self.candidates.iter().cloned().map(Value::Object).collect()),
            );
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}

#[derive(Default)]
pub struct RpcState {
    next_handle: u64,
    compilers: HashMap<u64, CompiledAuthority>,
    health_tables: HashMap<u64, HealthTable>,
    defaults_cache: HashMap<String, ModelDefaultsTable>,
    price_names_cache: HashMap<String, Map<String, Value>>,
    media_facts_cache: HashMap<String, BTreeMap<(String, String), Value>>,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_handle(&mut self) -> u64 {
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.next_handle
    }

    fn get_or_parse_defaults(
        &mut self,
        payload: &Value,
    ) -> Result<ModelDefaultsTable, RoutingError> {
        if let Some(digest) = payload.get("defaults_digest").and_then(Value::as_str) {
            if !digest.is_empty() {
                if let Some(tbl) = self.defaults_cache.get(digest) {
                    return Ok(tbl.clone());
                }
            }
        }
        if let Some(source) = payload.get("defaults_source").and_then(Value::as_str) {
            let digest = sha256_hex(source.as_bytes());
            if let Some(tbl) = self.defaults_cache.get(&digest) {
                return Ok(tbl.clone());
            }
            let tbl = ModelDefaultsTable::parse(source)?;
            self.defaults_cache.insert(digest, tbl.clone());
            return Ok(tbl);
        }
        Ok(ModelDefaultsTable::default())
    }

    fn get_price_names(&self, payload: &Value) -> Map<String, Value> {
        if let Some(obj) = payload.get("price_names").and_then(as_plain_object) {
            return obj.clone();
        }
        if let Some(digest) = payload.get("price_names_digest").and_then(Value::as_str) {
            if let Some(cached) = self.price_names_cache.get(digest) {
                return cached.clone();
            }
        }
        Map::new()
    }

    fn get_media_facts(&self, payload: &Value) -> BTreeMap<(String, String), Value> {
        if let Some(arr) = payload.get("media_facts").and_then(Value::as_array) {
            return parse_media_facts_array(arr);
        }
        if let Some(digest) = payload.get("media_facts_digest").and_then(Value::as_str) {
            if let Some(cached) = self.media_facts_cache.get(digest) {
                return cached.clone();
            }
        }
        BTreeMap::new()
    }
}

fn parse_media_facts_array(arr: &[Value]) -> BTreeMap<(String, String), Value> {
    let mut out = BTreeMap::new();
    for entry in arr {
        if let Some(tuple) = entry.as_array() {
            if tuple.len() >= 3 {
                let c = py_text_or_empty(tuple.first());
                let m = py_text_or_empty(tuple.get(1));
                out.insert((c, m), tuple[2].clone());
            }
        }
    }
    out
}

fn str_arg(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn opt_str_arg<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn str_vec_arg(payload: &Value, key: &str) -> Vec<String> {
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

fn str_set_arg(payload: &Value, key: &str) -> BTreeSet<String> {
    str_vec_arg(payload, key).into_iter().collect()
}

fn plan_ids_arg(payload: &Value) -> BTreeSet<String> {
    match payload.get("plan_subscription_ids") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => known_plan_subscription_ids(),
    }
}

fn array_arg(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn map_arg(payload: &Value, key: &str) -> Map<String, Value> {
    payload
        .get(key)
        .and_then(as_plain_object)
        .cloned()
        .unwrap_or_default()
}

fn opt_f64_arg(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(as_finite_f64)
}

fn parse_selection_arg(val: &Value) -> Result<NativeModelSelection, RoutingError> {
    let Some(obj) = as_plain_object(val) else {
        return Err(RoutingError::routing("selection must be an object"));
    };
    let model = match obj.get("model") {
        None | Some(Value::Null) => None,
        Some(m) => Some(ModelRef::from_value(Some(m), "selection.model")?),
    };
    let provider_offering = match obj.get("provider_offering") {
        None | Some(Value::Null) => None,
        Some(po) => {
            let po_obj = as_plain_object(po)
                .ok_or_else(|| RoutingError::routing("provider_offering must be an object"))?;
            Some(ProviderOfferingRef {
                provider_id: py_text_or_empty(po_obj.get("provider_id")),
                offering_id: py_text_or_empty(po_obj.get("offering_id")),
            })
        }
    };
    let preferred_provider_id = py_text_or_empty(obj.get("preferred_provider_id"));
    Ok(NativeModelSelection {
        model,
        provider_offering,
        preferred_provider_id,
    })
}

fn parse_compile_options(payload: &Value) -> Result<CompileOptions, RoutingError> {
    let max_candidates = match payload.get("max_candidates") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let Some(n) = as_exact_i64(v) else {
                return Err(
                    RoutingError::routing("candidate limit must be a positive integer")
                        .with_kind("model_route_resource_budget_invalid")
                        .with_field("max_candidates"),
                );
            };
            if n < 1 {
                return Err(
                    RoutingError::routing("candidate limit must be a positive integer")
                        .with_kind("model_route_resource_budget_invalid")
                        .with_field("max_candidates"),
                );
            }
            Some(n as usize)
        }
    };
    let required_capabilities = match payload.get("required_capabilities") {
        Some(Value::Array(_)) => str_vec_arg(payload, "required_capabilities"),
        _ => vec!["text".to_owned()],
    };
    let required_context = payload
        .get("required_context")
        .and_then(as_exact_i64)
        .unwrap_or(1);
    let required_protocols = str_vec_arg(payload, "required_protocols");
    let max_input_price = opt_f64_arg(payload, "max_input_price");
    let max_output_price = opt_f64_arg(payload, "max_output_price");
    let price_currency = payload
        .get("price_currency")
        .and_then(Value::as_str)
        .unwrap_or("USD")
        .to_owned();
    let cache_affinity_connection_id = str_arg(payload, "cache_affinity_connection_id");
    let excluded_deployment_ids = str_set_arg(payload, "excluded_deployment_ids");
    let excluded_connection_ids = str_set_arg(payload, "excluded_connection_ids");
    let excluded_credential_ids = str_set_arg(payload, "excluded_credential_ids");
    let one_authorization_witness = payload
        .get("one_authorization_witness")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut account_quota = BTreeMap::new();
    if let Some(aq) = payload.get("account_quota").and_then(as_plain_object) {
        for (k, v) in aq {
            account_quota.insert(k.clone(), v.clone());
        }
    }
    let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
    let health_now = opt_f64_arg(payload, "health_now");
    let track_credential_checks = payload
        .get("track_credential_checks")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(CompileOptions {
        required_capabilities,
        required_context,
        required_protocols,
        max_input_price,
        max_output_price,
        price_currency,
        cache_affinity_connection_id,
        excluded_deployment_ids,
        excluded_connection_ids,
        excluded_credential_ids,
        one_authorization_witness,
        max_candidates,
        account_quota,
        now,
        health_now,
        track_credential_checks,
    })
}

fn parse_health_target(val: &Value) -> Result<HealthTarget, RoutingError> {
    let obj = as_plain_object(val)
        .ok_or_else(|| RoutingError::value_error("target must be an object"))?;
    Ok(HealthTarget::new(
        py_text_or_empty(obj.get("scope")),
        py_text_or_empty(obj.get("entity_id")),
        py_text_or_empty(obj.get("related_id")),
    ))
}

fn health_target_to_json(target: &HealthTarget) -> Value {
    json!({
        "scope": target.scope,
        "entity_id": target.entity_id,
        "related_id": target.related_id,
    })
}

fn parse_wire_face_key(val: &Value) -> Option<WireFaceKey> {
    let arr = val.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let wire = arr[0].as_str()?.to_owned();
    let url = arr[1].as_str()?.to_owned();
    let proto = arr[2].as_str()?.to_owned();
    let mut headers = Vec::new();
    if let Some(harr) = arr[3].as_array() {
        for pair in harr {
            if let Some(pa) = pair.as_array() {
                if pa.len() >= 2 {
                    headers.push((
                        pa[0].as_str().unwrap_or("").to_owned(),
                        pa[1].as_str().unwrap_or("").to_owned(),
                    ));
                }
            }
        }
    }
    Some((wire, url, proto, headers))
}

fn wire_face_key_to_json(key: &WireFaceKey) -> Value {
    json!([
        key.0,
        key.1,
        key.2,
        key.3
            .iter()
            .map(|(k, v)| json!([k, v]))
            .collect::<Vec<Value>>(),
    ])
}

fn parse_revoked_grants_arg(val: Option<&Value>) -> BTreeMap<(String, String, String), Value> {
    let mut out = BTreeMap::new();
    let Some(arr) = val.and_then(Value::as_array) else {
        return out;
    };
    for item in arr {
        let Some(pair) = item.as_array() else {
            continue;
        };
        if pair.len() != 2 {
            continue;
        }
        let Some(key_arr) = pair[0].as_array() else {
            continue;
        };
        if key_arr.len() != 3 {
            continue;
        }
        let k = (
            py_str(&key_arr[0]),
            py_str(&key_arr[1]),
            py_str(&key_arr[2]),
        );
        out.insert(k, pair[1].clone());
    }
    out
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, RoutingError> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-model-routing",
            "version": env!("CARGO_PKG_VERSION"),
        })),

        // ------------------------------------------------------------------
        // Caching helpers (defaults + price_names)
        // ------------------------------------------------------------------
        "register_defaults" => {
            let source = str_arg(payload, "source");
            let digest = sha256_hex(source.as_bytes());
            if !state.defaults_cache.contains_key(&digest) {
                let tbl = ModelDefaultsTable::parse(&source)?;
                state.defaults_cache.insert(digest.clone(), tbl);
            }
            let tbl = &state.defaults_cache[&digest];
            Ok(json!({
                "digest": digest,
                "count": tbl.exact.len(),
            }))
        }
        "register_price_names" => {
            let names = map_arg(payload, "price_names");
            let encoded = serde_json::to_string(&Value::Object(names.clone())).unwrap_or_default();
            let digest = sha256_hex(encoded.as_bytes());
            state
                .price_names_cache
                .entry(digest.clone())
                .or_insert(names);
            Ok(json!({ "digest": digest }))
        }

        // ------------------------------------------------------------------
        // Display names
        // ------------------------------------------------------------------
        "canonical_display_name" | "display-name" => {
            if op == "display-name" {
                let mode = payload
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("canonical");
                match mode {
                    "resolve" => {
                        return dispatch_op(state, "resolve_display_name", payload);
                    }
                    "issues" => {
                        return dispatch_op(state, "display_name_issues", payload);
                    }
                    "audit" => {
                        return dispatch_op(state, "audit_models", payload);
                    }
                    _ => {}
                }
            }
            let val = str_arg(payload, "value");
            Ok(Value::String(canonical_display_name(&val)))
        }
        "resolve_display_name" => {
            let model_id = str_arg(payload, "model_id");
            let declared = opt_str_arg(payload, "declared");
            let price = opt_str_arg(payload, "price");
            Ok(Value::String(resolve_display_name(
                &model_id, declared, price,
            )))
        }
        "is_derived_display_name" => {
            let name = str_arg(payload, "name");
            let model_id = str_arg(payload, "model_id");
            let price = opt_str_arg(payload, "price");
            Ok(Value::Bool(is_derived_display_name(
                &name, &model_id, price,
            )))
        }
        "display_name_issues" => {
            let name = str_arg(payload, "name");
            let model_id = str_arg(payload, "model_id");
            Ok(json!(display_name_issues(&name, &model_id)))
        }
        "audit_models" => {
            let models = array_arg(payload, "models");
            let prices = map_arg(payload, "prices");
            let price_names = state.get_price_names(payload);
            Ok(Value::Array(audit_models(&models, &prices, &price_names)))
        }
        "duplicate_display_names" => {
            let models = array_arg(payload, "models");
            Ok(Value::Array(duplicate_display_names(&models)))
        }
        "wire_identity_conflicts" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            Ok(Value::Array(wire_identity_conflicts(doc)))
        }

        // ------------------------------------------------------------------
        // Wire grants & offering metadata
        // ------------------------------------------------------------------
        "grant_key" => {
            let r = payload.get("reference").unwrap_or(&Value::Null);
            let (c, m) = grant_key(r);
            Ok(json!([c, m]))
        }
        "grant_for_index" => {
            let grants = array_arg(payload, "grants");
            let r = payload.get("reference").unwrap_or(&Value::Null);
            Ok(match grant_for_index(&grants, r) {
                Some(idx) => json!(idx),
                None => Value::Null,
            })
        }
        "grant_allows_wire" => {
            let grant = payload.get("grant").filter(|v| !v.is_null());
            let wire = str_arg(payload, "wire_model_id");
            Ok(Value::Bool(grant_allows_wire_val(grant, &wire)))
        }
        "grant_exclusions_by_model" => {
            let credentials = array_arg(payload, "credentials");
            let rows = grant_exclusions_by_model_val(&credentials);
            let out: Vec<Value> = rows
                .into_iter()
                .map(|((c, m), wires)| json!([[c, m], wires]))
                .collect();
            Ok(Value::Array(out))
        }
        "declared_context_window" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(declared_context_window_val(row).unwrap_or(Value::Null))
        }
        "discovery_context_budget" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(discovery_context_budget_val(row))
        }
        "inherited_model_fields" => {
            let offering = payload.get("offering").unwrap_or(&Value::Null);
            let fields = inherited_model_fields_val(offering)?;
            Ok(json!(fields))
        }
        "apply_inherited_model_fields" => {
            let mut offering = map_arg(payload, "offering");
            let model = payload.get("model").and_then(as_plain_object);
            apply_inherited_model_fields_val(&mut offering, model)?;
            Ok(Value::Object(offering))
        }

        // ------------------------------------------------------------------
        // Subscriptions
        // ------------------------------------------------------------------
        "subscriptions" => {
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("canonical_subscription_id");
            dispatch_op(state, action, payload)
        }
        "canonical_subscription_id" => Ok(Value::String(canonical_subscription_id(&str_arg(
            payload, "value",
        )))),
        "is_folded_plan_template" => Ok(Value::Bool(is_folded_plan_template(&str_arg(
            payload,
            "template_key",
        )))),
        "companion_credit_provider_id" => Ok(Value::String(companion_credit_provider_id(
            &str_arg(payload, "subscription_id"),
        ))),
        "subscription_id_from_credit_provider" => Ok(
            match subscription_id_from_credit_provider(&str_arg(payload, "provider_id")) {
                Some(s) => Value::String(s),
                None => Value::Null,
            },
        ),
        "primary_provider_id_for_subscription" => Ok(
            match primary_provider_id_for_subscription(&str_arg(payload, "subscription_id")) {
                Some(s) => Value::String(s),
                None => Value::Null,
            },
        ),
        "classify_provider" => {
            let pid = str_arg(payload, "provider_id");
            let plan_ids = plan_ids_arg(payload);
            let (role, sub_id) = classify_provider(&pid, &plan_ids);
            Ok(json!([role.as_str(), sub_id]))
        }
        "companion_api_preset" => {
            let sid = str_arg(payload, "subscription_id");
            Ok(companion_api_preset(&sid).to_json())
        }
        "resolve_companion_base_url" => {
            let sid = str_arg(payload, "subscription_id");
            let custom = opt_str_arg(payload, "custom_base_url");
            resolve_companion_base_url(&sid, custom)
                .map(Value::String)
                .map_err(RoutingError::value_error)
        }
        "account_default_scope" => Ok(Value::String(
            account_default_scope(&str_arg(payload, "method")).to_owned(),
        )),
        "preferred_provider_rank" => {
            let pid = str_arg(payload, "provider_id");
            let pref = str_arg(payload, "preferred_provider_id");
            let plan_ids = plan_ids_arg(payload);
            Ok(json!(preferred_provider_rank(&pid, &pref, &plan_ids)))
        }
        "channel_tier" => {
            let pid = str_arg(payload, "provider_id");
            let plan_ids = plan_ids_arg(payload);
            Ok(json!(channel_tier(&pid, &plan_ids)))
        }
        "normalize_accounts" => {
            let rows = payload.get("rows").unwrap_or(&Value::Null);
            Ok(Value::Array(normalize_accounts(rows)?))
        }
        "retain_private_accounts" => {
            let candidate = payload.get("candidate").unwrap_or(&Value::Null);
            let current = payload.get("current").unwrap_or(&Value::Null);
            let account_mutation = payload
                .get("account_mutation")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            retain_private_accounts(candidate, current, account_mutation)
        }
        "normalize_subscription_tiers" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::Object(normalize_subscription_tiers(val)?))
        }

        // ------------------------------------------------------------------
        // Locality, envelope, snapshot
        // ------------------------------------------------------------------
        "is_local_inference" => {
            let protocol = str_arg(payload, "protocol");
            let credential_kind = str_arg(payload, "credential_kind");
            let brand = str_arg(payload, "brand");
            let base_url = str_arg(payload, "base_url");
            let local_cidrs = str_vec_arg(payload, "local_cidrs");
            Ok(Value::Bool(is_local_inference(
                &protocol,
                &credential_kind,
                &brand,
                &base_url,
                &local_cidrs,
            )))
        }
        "decode_credential_envelope" => {
            let plaintext = str_arg(payload, "plaintext");
            Ok(match decode_credential_envelope(&plaintext) {
                Some(map) => Value::Object(map),
                None => Value::Null,
            })
        }
        "credential_secret_display_hint" => {
            let plaintext = str_arg(payload, "plaintext");
            Ok(Value::String(credential_secret_display_hint(&plaintext)))
        }
        "decode_credential_secret" => {
            let plaintext = str_arg(payload, "plaintext");
            let kind = str_arg(payload, "kind");
            let (secret_val, header_val, extra) = decode_credential_secret(&plaintext, &kind)?;
            Ok(json!([secret_val, header_val, Value::Object(extra)]))
        }
        "finalize_route_snapshot" => {
            let selected_model = payload
                .get("selected_model")
                .cloned()
                .unwrap_or(Value::Null);
            let provider_scoped_selection = payload
                .get("provider_scoped_selection")
                .cloned()
                .unwrap_or(Value::Null);
            let preferred_provider_id = str_arg(payload, "preferred_provider_id");
            let actual_model = payload.get("actual_model").cloned().unwrap_or(Value::Null);
            let provider_id = str_arg(payload, "provider_id");
            let offering_id = str_arg(payload, "offering_id");
            let deployment_id = str_arg(payload, "deployment_id");
            let connection_id = str_arg(payload, "connection_id");
            let credential = payload.get("credential").cloned().unwrap_or(Value::Null);
            let wire_model_id = str_arg(payload, "wire_model_id");
            let transitions = array_arg(payload, "transitions");
            let degradation_reasons = array_arg(payload, "degradation_reasons");
            let recorded_at = opt_f64_arg(payload, "recorded_at").unwrap_or(0.0);
            finalize_route_snapshot(
                selected_model,
                provider_scoped_selection,
                &preferred_provider_id,
                actual_model,
                &provider_id,
                &offering_id,
                &deployment_id,
                &connection_id,
                credential,
                &wire_model_id,
                transitions,
                degradation_reasons,
                recorded_at,
            )
        }
        "legacy_route_snapshot" => {
            let model_id = str_arg(payload, "model_id");
            let provider_id = str_arg(payload, "provider_id");
            let route_id = str_arg(payload, "route_id");
            Ok(legacy_route_snapshot(&model_id, &provider_id, &route_id))
        }

        // ------------------------------------------------------------------
        // Inference, model defaults, registration
        // ------------------------------------------------------------------
        "validate_inference_profile" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let field = payload
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("inference_profile");
            Ok(Value::Object(validate_inference_profile(value, field)?))
        }
        "profile_from_metadata" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let source = payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("metadata");
            Ok(Value::Object(profile_from_metadata(row, source)?))
        }
        "resolve_inference_profile" => {
            let model = payload.get("model").filter(|v| !v.is_null());
            let offering = payload.get("offering").filter(|v| !v.is_null());
            let connection = payload.get("connection").filter(|v| !v.is_null());
            let deployment = payload.get("deployment").filter(|v| !v.is_null());
            Ok(Value::Object(resolve_inference_profile(
                model, offering, connection, deployment,
            )?))
        }
        "candidate_inference_metadata" => {
            let model = payload.get("model").filter(|v| !v.is_null());
            let offering = payload.get("offering").filter(|v| !v.is_null());
            let connection = payload.get("connection").filter(|v| !v.is_null());
            let deployment = payload.get("deployment").filter(|v| !v.is_null());
            candidate_inference_metadata(model, offering, connection, deployment)
        }
        "validate_media_pricing" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let field = payload
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("media_pricing");
            validate_media_pricing(value, field)
        }
        "validate_media_profile" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let field = payload
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("media_profile");
            validate_media_profile(value, field)
        }
        "spelling_key" => Ok(Value::String(spelling_key(&str_arg(payload, "model_id")))),
        "spelling_identity" => {
            let cid = str_arg(payload, "creator_id");
            let mid = str_arg(payload, "model_id");
            let (c, k) = spelling_identity(&cid, &mid);
            Ok(json!([c, k]))
        }
        "index_spelling_identities" => {
            let rows = array_arg(payload, "rows");
            let idx = index_spelling_identities(&rows);
            let out: Vec<Value> = idx
                .into_iter()
                .map(|((c, k), items)| json!([[c, k], items]))
                .collect();
            Ok(Value::Array(out))
        }
        "unique_spelling_row" => {
            let rows = array_arg(payload, "rows");
            let cid = opt_str_arg(payload, "creator_id");
            let mid = str_arg(payload, "model_id");
            let idx = index_spelling_identities(&rows);
            Ok(unique_spelling_row(&idx, cid, &mid)
                .cloned()
                .unwrap_or(Value::Null))
        }
        "model_defaults_resolve" => {
            let tbl = state.get_or_parse_defaults(payload)?;
            let cid = str_arg(payload, "creator_id");
            let mid = str_arg(payload, "model_id");
            Ok(match tbl.resolve(&cid, &mid) {
                Some(entry) => json!({
                    "profile": entry.profile,
                    "previous": entry.previous,
                }),
                None => Value::Null,
            })
        }
        "apply_model_defaults" => {
            let tbl = state.get_or_parse_defaults(payload)?;
            let mut model = map_arg(payload, "model");
            let baseline = payload.get("baseline").filter(|v| !v.is_null());
            let changed = apply_model_defaults(&mut model, baseline, &tbl)?;
            Ok(json!({
                "changed": changed,
                "model": Value::Object(model),
            }))
        }
        "validate_registration_metadata" => {
            let model = payload.get("model").unwrap_or(&Value::Null);
            validate_registration_metadata(model)?;
            Ok(Value::Bool(true))
        }
        "valid_price" => {
            let price = payload.get("price").filter(|v| !v.is_null());
            Ok(Value::Bool(valid_price(price)))
        }
        "model_registration_ready" => {
            let model = payload.get("model").unwrap_or(&Value::Null);
            Ok(Value::Bool(model_registration_ready(model)))
        }

        // ------------------------------------------------------------------
        // Domain & selection resolution
        // ------------------------------------------------------------------
        "empty_document" => {
            let rev = payload.get("revision").and_then(as_exact_i64).unwrap_or(0);
            Ok(empty_document(rev))
        }
        "parse_native_model_selection" | "parse-selection" => {
            let raw = payload.get("payload").unwrap_or(payload);
            let sel = parse_native_model_selection(raw)?;
            Ok(sel.to_json())
        }
        "normalize_document" | "normalize-document" => {
            let doc = payload.get("document").unwrap_or(payload);
            let revision = payload.get("revision").and_then(as_exact_i64);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            normalize_document(doc, revision, &defaults, &extra)
        }
        "resolve_compatible_model" | "resolve-compatible-model" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let normalized = payload
                .get("normalized")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let authority = CompiledAuthority::build(doc, normalized, &defaults, &extra)?;
            let model_id = str_arg(payload, "model_id");
            let creator_id = str_arg(payload, "creator_id");
            let preferred_provider_id = str_arg(payload, "preferred_provider_id");
            let sel = authority.resolve_compatible_model(
                &model_id,
                &creator_id,
                &preferred_provider_id,
            )?;
            Ok(sel.to_json())
        }

        // ------------------------------------------------------------------
        // Stateful RouteCandidateCompiler & traversal helpers
        // ------------------------------------------------------------------
        "compiler_create" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let normalized = payload
                .get("normalized")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let authority = CompiledAuthority::build(doc, normalized, &defaults, &extra)?;
            let located_connections: Vec<Value> = authority
                .connections
                .values()
                .filter(|c| py_truthy(c.get("location")))
                .cloned()
                .collect();
            let handle = state.alloc_handle();
            state.compilers.insert(handle, authority);
            Ok(json!({
                "handle": handle,
                "located_connections": located_connections,
            }))
        }
        "compiler_drop" => {
            let handle = payload.get("handle").and_then(Value::as_u64).unwrap_or(0);
            state.compilers.remove(&handle);
            Ok(Value::Bool(true))
        }
        "compiler_resolve_model_id" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing compiler handle"))?;
            let authority = state
                .compilers
                .get(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown compiler handle"))?;
            let model_id = str_arg(payload, "model_id");
            let mref = authority.resolve_model_id(&model_id)?;
            Ok(mref.public_json())
        }
        "compiler_resolve_compatible_model" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing compiler handle"))?;
            let authority = state
                .compilers
                .get(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown compiler handle"))?;
            let model_id = str_arg(payload, "model_id");
            let creator_id = str_arg(payload, "creator_id");
            let preferred_provider_id = str_arg(payload, "preferred_provider_id");
            let sel = authority.resolve_compatible_model(
                &model_id,
                &creator_id,
                &preferred_provider_id,
            )?;
            Ok(sel.to_json())
        }
        "compiler_compile" | "compile-candidates" => {
            let selection = parse_selection_arg(payload.get("selection").unwrap_or(&Value::Null))?;
            let opts = parse_compile_options(payload)?;
            let health_handle = payload.get("health_handle").and_then(Value::as_u64);
            let output =
                if let Some(handle) = payload.get("handle").and_then(Value::as_u64) {
                    let authority = state
                        .compilers
                        .get(&handle)
                        .ok_or_else(|| RoutingError::value_error("unknown compiler handle"))?;
                    let health = match health_handle {
                        Some(hh) => {
                            Some(state.health_tables.get_mut(&hh).ok_or_else(|| {
                                RoutingError::value_error("unknown health handle")
                            })?)
                        }
                        None => None,
                    };
                    compile_candidates(authority, &selection, &opts, health)?
                } else {
                    let doc = payload.get("document").unwrap_or(&Value::Null);
                    let normalized = payload
                        .get("normalized")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let defaults = state.get_or_parse_defaults(payload)?;
                    let extra = str_vec_arg(payload, "extra_thinking_formats");
                    let authority = CompiledAuthority::build(doc, normalized, &defaults, &extra)?;
                    let health = match health_handle {
                        Some(hh) => {
                            Some(state.health_tables.get_mut(&hh).ok_or_else(|| {
                                RoutingError::value_error("unknown health handle")
                            })?)
                        }
                        None => None,
                    };
                    compile_candidates(&authority, &selection, &opts, health)?
                };
            let compact = payload
                .get("compact")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let candidates: Vec<Value> = output
                .candidates
                .iter()
                .map(|c| {
                    if compact {
                        c.to_compact_json()
                    } else {
                        c.to_json()
                    }
                })
                .collect();
            let mut rej_map = Map::new();
            for (k, v) in output.rejections {
                rej_map.insert(k, Value::Number(v.into()));
            }
            let checks: Vec<Value> = output
                .credential_checks
                .iter()
                .map(|c| c.to_json())
                .collect();
            Ok(json!({
                "candidates": candidates,
                "rejections": Value::Object(rej_map),
                "credential_checks": checks,
            }))
        }
        "compiler_traverse" => {
            let selection = parse_selection_arg(payload.get("selection").unwrap_or(&Value::Null))?;
            let opts = parse_compile_options(payload)?;
            let health_handle = payload.get("health_handle").and_then(Value::as_u64);
            let output =
                if let Some(handle) = payload.get("handle").and_then(Value::as_u64) {
                    let authority = state
                        .compilers
                        .get(&handle)
                        .ok_or_else(|| RoutingError::value_error("unknown compiler handle"))?;
                    let health = match health_handle {
                        Some(hh) => {
                            Some(state.health_tables.get_mut(&hh).ok_or_else(|| {
                                RoutingError::value_error("unknown health handle")
                            })?)
                        }
                        None => None,
                    };
                    traverse_candidates(authority, &selection, &opts, health)?
                } else {
                    let doc = payload.get("document").unwrap_or(&Value::Null);
                    let normalized = payload
                        .get("normalized")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let defaults = state.get_or_parse_defaults(payload)?;
                    let extra = str_vec_arg(payload, "extra_thinking_formats");
                    let authority = CompiledAuthority::build(doc, normalized, &defaults, &extra)?;
                    let health = match health_handle {
                        Some(hh) => {
                            Some(state.health_tables.get_mut(&hh).ok_or_else(|| {
                                RoutingError::value_error("unknown health handle")
                            })?)
                        }
                        None => None,
                    };
                    traverse_candidates(&authority, &selection, &opts, health)?
                };
            let candidates: Vec<Value> = output.candidates.iter().map(|c| c.to_json()).collect();
            let mut rej_map = Map::new();
            for (k, v) in output.rejections {
                rej_map.insert(k, Value::Number(v.into()));
            }
            let checks: Vec<Value> = output
                .credential_checks
                .iter()
                .map(|c| c.to_json())
                .collect();
            Ok(json!({
                "candidates": candidates,
                "rejections": Value::Object(rej_map),
                "credential_checks": checks,
            }))
        }
        "compiler_compile_fallbacks" | "compile-fallbacks" => {
            let failed_selection =
                parse_selection_arg(payload.get("failed_selection").unwrap_or(&Value::Null))?;
            let opts = parse_compile_options(payload)?;
            let original_provider_id = str_arg(payload, "original_provider_id");
            let mut excluded_models = Vec::new();
            if let Some(arr) = payload.get("excluded_models").and_then(Value::as_array) {
                for item in arr {
                    excluded_models.push(ModelRef::from_value(Some(item), "excluded_models")?);
                }
            }
            let health_handle = payload.get("health_handle").and_then(Value::as_u64);
            let candidates =
                if let Some(handle) = payload.get("handle").and_then(Value::as_u64) {
                    let authority = state
                        .compilers
                        .get(&handle)
                        .ok_or_else(|| RoutingError::value_error("unknown compiler handle"))?;
                    let health = match health_handle {
                        Some(hh) => {
                            Some(state.health_tables.get_mut(&hh).ok_or_else(|| {
                                RoutingError::value_error("unknown health handle")
                            })?)
                        }
                        None => None,
                    };
                    compile_fallbacks(
                        authority,
                        &failed_selection,
                        &opts,
                        health,
                        &original_provider_id,
                        &excluded_models,
                    )?
                } else {
                    let doc = payload.get("document").unwrap_or(&Value::Null);
                    let normalized = payload
                        .get("normalized")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let defaults = state.get_or_parse_defaults(payload)?;
                    let extra = str_vec_arg(payload, "extra_thinking_formats");
                    let authority = CompiledAuthority::build(doc, normalized, &defaults, &extra)?;
                    let health = match health_handle {
                        Some(hh) => {
                            Some(state.health_tables.get_mut(&hh).ok_or_else(|| {
                                RoutingError::value_error("unknown health handle")
                            })?)
                        }
                        None => None,
                    };
                    compile_fallbacks(
                        &authority,
                        &failed_selection,
                        &opts,
                        health,
                        &original_provider_id,
                        &excluded_models,
                    )?
                };
            let compact = payload
                .get("compact")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Array(
                candidates
                    .iter()
                    .map(|c| {
                        if compact {
                            c.to_compact_json()
                        } else {
                            c.to_json()
                        }
                    })
                    .collect(),
            ))
        }
        "account_quota_rank" => {
            let snapshot = payload.get("snapshot").filter(|v| !v.is_null());
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let (exhausted, rank) = account_quota_rank_val(snapshot, now)?;
            Ok(json!([exhausted, rank]))
        }
        "pricing_allowed" => {
            let offering = payload.get("offering").unwrap_or(&Value::Null);
            let max_input = opt_f64_arg(payload, "max_input_price");
            let max_output = opt_f64_arg(payload, "max_output_price");
            let price_currency = payload
                .get("price_currency")
                .and_then(Value::as_str)
                .unwrap_or("USD");
            Ok(Value::Bool(pricing_allowed_val(
                offering,
                max_input,
                max_output,
                price_currency,
            )?))
        }
        "eligible_accounts" => {
            let rows = array_arg(payload, "rows");
            let fps = str_vec_arg(payload, "fingerprints");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let res = eligible_accounts_val(&rows, &fps, now)?;
            Ok(Value::Array(
                res.into_iter().map(|(id, def)| json!([id, def])).collect(),
            ))
        }
        "credential_authorization" => {
            let credential = payload.get("credential").unwrap_or(&Value::Null);
            let connection_id = str_arg(payload, "connection_id");
            let model_ref_owned: Option<(String, String)> = payload
                .get("model_ref")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    if arr.len() == 2 {
                        Some((py_str(&arr[0]), py_str(&arr[1])))
                    } else {
                        None
                    }
                });
            let model_ref = model_ref_owned
                .as_ref()
                .map(|(c, m)| (c.as_str(), m.as_str()));
            let wire_model_id = str_arg(payload, "wire_model_id");
            let revoked = parse_revoked_grants_arg(payload.get("revoked_grants"));
            let (err, accounts) = credential_authorization_val(
                credential,
                &connection_id,
                model_ref,
                &wire_model_id,
                &revoked,
            )?;
            Ok(json!([err, accounts]))
        }

        // ------------------------------------------------------------------
        // Stateful HealthTable & failure classification
        // ------------------------------------------------------------------
        "classify_failure" => {
            let status_code = payload.get("status_code").and_then(as_exact_i64);
            let kind = str_arg(payload, "kind");
            Ok(Value::String(
                classify_failure(status_code, &kind).to_owned(),
            ))
        }
        "target_for_failure" => {
            let target = target_for_failure(
                &str_arg(payload, "provider_id"),
                &str_arg(payload, "deployment_id"),
                &str_arg(payload, "connection_id"),
                &str_arg(payload, "credential_id"),
                &str_arg(payload, "subscription_account_id"),
                payload.get("status_code").and_then(as_exact_i64),
                &str_arg(payload, "kind"),
            );
            Ok(health_target_to_json(&target))
        }
        "health_create" => {
            let max_entries = payload
                .get("max_entries")
                .and_then(as_exact_i64)
                .unwrap_or(4096);
            let ttl_seconds = opt_f64_arg(payload, "ttl_seconds").unwrap_or(3600.0);
            let table = HealthTable::new(max_entries, ttl_seconds);
            let actual_max = table.max_entries;
            let actual_ttl = table.ttl_seconds;
            let handle = state.alloc_handle();
            state.health_tables.insert(handle, table);
            Ok(json!({
                "handle": handle,
                "max_entries": actual_max,
                "ttl_seconds": actual_ttl,
            }))
        }
        "health_drop" => {
            let handle = payload.get("handle").and_then(Value::as_u64).unwrap_or(0);
            state.health_tables.remove(&handle);
            Ok(Value::Bool(true))
        }
        "health_record_failure" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get_mut(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            let target = parse_health_target(payload.get("target").unwrap_or(&Value::Null))?;
            let reason = str_arg(payload, "reason");
            let cooldown = opt_f64_arg(payload, "cooldown_seconds");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            table.record_failure(target, &reason, cooldown, now);
            Ok(Value::Bool(true))
        }
        "health_clear_failure" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get_mut(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            let target = parse_health_target(payload.get("target").unwrap_or(&Value::Null))?;
            let reason_prefix = str_arg(payload, "reason_prefix");
            Ok(Value::Bool(table.clear_failure(&target, &reason_prefix)))
        }
        "health_clear_target" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get_mut(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            let target = parse_health_target(payload.get("target").unwrap_or(&Value::Null))?;
            table.clear_target(&target);
            Ok(Value::Bool(true))
        }
        "health_record_success" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get_mut(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            table.record_success(
                &str_arg(payload, "provider_id"),
                &str_arg(payload, "deployment_id"),
                &str_arg(payload, "connection_id"),
                &str_arg(payload, "credential_id"),
                &str_arg(payload, "subscription_account_id"),
            );
            Ok(Value::Bool(true))
        }
        "health_target_unavailable" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            let target = parse_health_target(payload.get("target").unwrap_or(&Value::Null))?;
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            Ok(Value::Bool(table.target_unavailable(&target, now)))
        }
        "health_candidate_state" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get_mut(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let (unavailable, penalty, reasons) = table.candidate_state(
                &str_arg(payload, "provider_id"),
                &str_arg(payload, "deployment_id"),
                &str_arg(payload, "connection_id"),
                &str_arg(payload, "credential_id"),
                &str_arg(payload, "subscription_account_id"),
                now,
            );
            Ok(json!([unavailable, penalty, reasons]))
        }
        "health_snapshot" => {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| RoutingError::value_error("missing health handle"))?;
            let table = state
                .health_tables
                .get_mut(&handle)
                .ok_or_else(|| RoutingError::value_error("unknown health handle"))?;
            let limit = payload.get("limit").and_then(as_exact_i64).unwrap_or(200);
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            Ok(table.snapshot(limit, now))
        }

        // ------------------------------------------------------------------
        // Authorization diff
        // ------------------------------------------------------------------
        "authorization-diff" => {
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("derive_proposed_authorizations");
            dispatch_op(state, action, payload)
        }
        "derive_cell_state" => {
            let credential = payload.get("credential").unwrap_or(&Value::Null);
            let wire_model_id = str_arg(payload, "wire_model_id");
            let model_ref = payload.get("model_ref").unwrap_or(&Value::Null);
            let evidence = payload.get("evidence").filter(|v| !v.is_null());
            Ok(derive_cell_state(
                credential,
                &wire_model_id,
                model_ref,
                evidence,
            ))
        }
        "build_cell_states" => {
            let credentials = array_arg(payload, "credentials");
            let raw_deps = array_arg(payload, "deployments_by_model");
            let mut deps_by_model: Vec<(String, String, Vec<Value>)> = Vec::new();
            for item in raw_deps {
                if let Some(arr) = item.as_array() {
                    if arr.len() >= 3 {
                        let cid = py_str(&arr[0]);
                        let mid = py_str(&arr[1]);
                        let deps = arr[2].as_array().cloned().unwrap_or_default();
                        deps_by_model.push((cid, mid, deps));
                    }
                }
            }
            let evidence = map_arg(payload, "evidence_by_wire");
            Ok(Value::Array(build_cell_states(
                &credentials,
                &deps_by_model,
                &evidence,
            )))
        }
        "derive_proposed_authorizations" => {
            let cells = array_arg(payload, "cells");
            let current = map_arg(payload, "current_grants_by_credential");
            let proposals = derive_proposed_authorizations(&cells, &current);
            Ok(Value::Array(
                proposals
                    .into_iter()
                    .map(|p| {
                        json!({
                            "credential_id": p.credential_id,
                            "models": p.models,
                            "changed": p.changed,
                        })
                    })
                    .collect(),
            ))
        }
        "apply_proposed_authorizations" => {
            let credentials = array_arg(payload, "credentials");
            let mut proposals: BTreeMap<String, ProposedAuthorization> = BTreeMap::new();
            if let Some(pmap) = payload.get("proposals").and_then(as_plain_object) {
                for (cid, val) in pmap {
                    if let Some(pobj) = as_plain_object(val) {
                        proposals.insert(
                            cid.clone(),
                            ProposedAuthorization {
                                credential_id: pobj
                                    .get("credential_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or(cid)
                                    .to_owned(),
                                models: pobj
                                    .get("models")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default(),
                                changed: pobj
                                    .get("changed")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            },
                        );
                    }
                }
            }
            Ok(Value::Array(apply_proposed_authorizations(
                &credentials,
                &proposals,
            )))
        }

        // ------------------------------------------------------------------
        // Revocation history & Codex grant history
        // ------------------------------------------------------------------
        "preserve_seen_history" => {
            let previous = payload.get("previous").unwrap_or(&Value::Null);
            let mut candidate = payload.get("candidate").cloned().unwrap_or(Value::Null);
            preserve_seen_history(previous, &mut candidate);
            Ok(candidate)
        }
        "record_explicit_revocations" => {
            let previous = payload.get("previous").unwrap_or(&Value::Null);
            let mut candidate = payload.get("candidate").cloned().unwrap_or(Value::Null);
            record_explicit_revocations(previous, &mut candidate)?;
            Ok(candidate)
        }
        "establish_codex_baseline" => {
            let history = parse_history_json(payload.get("history").unwrap_or(&Value::Null))?;
            let observations =
                parse_observations_json(payload.get("observations").unwrap_or(&Value::Null))?;
            let next = establish_codex_baseline(&history, &observations)?;
            Ok(history_to_json(&next))
        }
        "plan_codex_grants" => {
            let history = parse_history_json(payload.get("history").unwrap_or(&Value::Null))?;
            let observations =
                parse_observations_json(payload.get("observations").unwrap_or(&Value::Null))?;
            let mut grants: BTreeSet<ModelIdentity> = BTreeSet::new();
            for item in array_arg(payload, "grants") {
                if let Some(arr) = item.as_array() {
                    if arr.len() == 2 {
                        grants.insert(ModelIdentity {
                            creator_id: py_str(&arr[0]),
                            model_id: py_str(&arr[1]),
                        });
                    }
                } else if let Some(obj) = as_plain_object(&item) {
                    grants.insert(ModelIdentity {
                        creator_id: py_text_or_empty(obj.get("creator_id")),
                        model_id: py_text_or_empty(obj.get("model_id")),
                    });
                }
            }
            let plan = plan_codex_grants(&history, &grants, &observations)?;
            Ok(json!({
                "history": history_to_json(&plan.history),
                "grants": plan.grants.into_iter().map(|g| json!([g.creator_id, g.model_id])).collect::<Vec<Value>>(),
            }))
        }

        // ------------------------------------------------------------------
        // Catalog identity & merge
        // ------------------------------------------------------------------
        "inherit_discovered_metadata" => {
            let rows = array_arg(payload, "rows");
            let models = array_arg(payload, "models");
            Ok(Value::Array(inherit_discovered_metadata(&rows, &models)?))
        }
        "reconcile_catalog_identities" => {
            let mut document = payload.get("document").cloned().unwrap_or(Value::Null);
            let access_id = opt_str_arg(payload, "access_id");
            let count = reconcile_catalog_identities(&mut document, access_id)?;
            Ok(json!({
                "count": count,
                "document": document,
            }))
        }
        "merge_missing_catalog_entities" => {
            let mut document = payload.get("document").cloned().unwrap_or(Value::Null);
            let incoming = payload.get("incoming").unwrap_or(&Value::Null);
            merge_missing_catalog_entities(&mut document, incoming)?;
            Ok(document)
        }

        // ------------------------------------------------------------------
        // Probe plan, identity & automation
        // ------------------------------------------------------------------
        "provider_bundle" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let pid = str_arg(payload, "provider_id");
            Ok(provider_bundle(doc, &pid).unwrap_or(Value::Null))
        }
        "manual_probe_bundle" => {
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let targets = payload.get("targets").unwrap_or(&Value::Null);
            manual_probe_bundle(bundle, targets)
        }
        "validate_probe_scope" => {
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let manual = payload
                .get("manual")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cred_indices: Option<Vec<i64>> = payload
                .get("credential_indices")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(as_exact_i64).collect::<Vec<i64>>());
            let model_ids: Option<Vec<String>> = payload
                .get("model_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            validate_probe_scope(
                bundle,
                manual,
                cred_indices.as_deref(),
                model_ids.as_deref(),
            )?;
            Ok(Value::Bool(true))
        }
        "reconcile_probe_identities" => {
            let mut document = payload.get("document").cloned().unwrap_or(Value::Null);
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let cells = array_arg(payload, "cells");
            let count = reconcile_probe_identities(&mut document, bundle, &cells)?;
            Ok(json!({
                "count": count,
                "document": document,
            }))
        }
        "apply_recommendations" => {
            let mut document = payload.get("document").cloned().unwrap_or(Value::Null);
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let snapshot = payload.get("snapshot").unwrap_or(&Value::Null);
            let count = apply_recommendations(&mut document, bundle, snapshot)?;
            Ok(json!({
                "count": count,
                "document": document,
            }))
        }

        // ------------------------------------------------------------------
        // Discovered / local / managed providers
        // ------------------------------------------------------------------
        "listed_model_count" => {
            let models = array_arg(payload, "models");
            Ok(json!(listed_model_count(&models)))
        }
        "retain_discovered_models" => {
            let models = array_arg(payload, "models");
            let official = array_arg(payload, "official_directory");
            let keep = str_vec_arg(payload, "keep_model_ids");
            Ok(Value::Array(retain_discovered_models(
                &models, &official, &keep,
            )))
        }
        "discovered_provider_id" => {
            let brand = str_arg(payload, "brand");
            let base_url = str_arg(payload, "base_url");
            Ok(Value::String(discovered_provider_id(&brand, &base_url)))
        }
        "build_discovered_provider_bundle" => {
            let provider_id = payload.get("provider_id").unwrap_or(&Value::Null);
            let display_name = payload.get("display_name").unwrap_or(&Value::Null);
            let brand = payload.get("brand").unwrap_or(&Value::Null);
            let base_url = payload.get("base_url").unwrap_or(&Value::Null);
            let models = payload.get("models").unwrap_or(&Value::Null);
            let protocol = payload.get("protocol").unwrap_or(&Value::Null);
            let official = array_arg(payload, "official_directory");
            let keep = str_vec_arg(payload, "keep_model_ids");
            build_discovered_provider_bundle(
                provider_id,
                display_name,
                brand,
                base_url,
                models,
                protocol,
                &official,
                &keep,
            )
        }
        "build_local_provider_bundle" => {
            let provider_id = payload.get("provider_id").unwrap_or(&Value::Null);
            let display_name = payload.get("display_name").unwrap_or(&Value::Null);
            let base_url = payload.get("base_url").unwrap_or(&Value::Null);
            let models = payload.get("models").unwrap_or(&Value::Null);
            build_local_provider_bundle(provider_id, display_name, base_url, models)
        }
        "connection_urls" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            Ok(Value::Object(connection_urls(doc)))
        }
        "remove_provider_resources" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let pid = str_arg(payload, "provider_id");
            let (updated, removed_secrets) = remove_provider_resources(doc, &pid);
            Ok(json!({
                "document": updated,
                "removed_secret_references": removed_secrets,
            }))
        }
        "remove_provider_resources_in_place" => {
            let mut doc = payload.get("document").cloned().unwrap_or(Value::Null);
            let pid = str_arg(payload, "provider_id");
            let removed_secrets = remove_provider_resources_in_place(&mut doc, &pid);
            Ok(json!({
                "document": doc,
                "removed_secret_references": removed_secrets,
            }))
        }
        "preserve_user_configuration" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let pid = str_arg(payload, "provider_id");
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            Ok(preserve_user_configuration(doc, &pid, bundle))
        }
        "unreferenced_secret_references" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let refs = str_vec_arg(payload, "references");
            Ok(json!(unreferenced_secret_references(doc, &refs)))
        }

        // ------------------------------------------------------------------
        // Migration & metadata migration
        // ------------------------------------------------------------------
        "creator_row" => Ok(creator_row(&str_arg(payload, "creator_id"))),
        "model_lifecycle" => Ok(Value::String(
            model_lifecycle(&str_arg(payload, "model_id")).to_owned(),
        )),
        "normalize_protocol" => {
            let val = payload.get("value");
            let base_url = str_arg(payload, "base_url");
            Ok(Value::String(normalize_protocol(val, &base_url)))
        }
        "parse_pricing" => Ok(parse_pricing(payload.get("value")).unwrap_or(Value::Null)),
        "quality_rank" => {
            let row = map_arg(payload, "row");
            Ok(json!(quality_rank_of(&row)))
        }
        "plan_legacy_migration" | "plan-migration" => {
            let server_config = payload.get("server_config").unwrap_or(&Value::Null);
            let byo = array_arg(payload, "byo_providers");
            let official = array_arg(payload, "official_directory");
            let price_names = state.get_price_names(payload);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            plan_legacy_migration(
                server_config,
                &byo,
                &official,
                &price_names,
                &defaults,
                &extra,
            )
        }
        "validate_migration_plan" | "validate-migration-plan" => {
            let document = payload.get("document").unwrap_or(&Value::Null);
            let has_blocking = payload
                .get("has_blocking_issues")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let planned = str_vec_arg(payload, "planned_secret_references");
            let existing = str_vec_arg(payload, "existing_secret_references");
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            validate_migration_plan(
                document,
                has_blocking,
                &planned,
                &existing,
                &defaults,
                &extra,
                now,
            )
        }
        "reconcile_offering_metadata" => {
            let mut doc = payload.get("document").cloned().unwrap_or(Value::Null);
            let templates = array_arg(payload, "provider_templates");
            let receipt = payload.get("legacy_receipt").filter(|v| !v.is_null());
            let historical = map_arg(payload, "historical_contexts");
            let price_names = state.get_price_names(payload);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let repairs = reconcile_offering_metadata(
                &mut doc,
                &templates,
                receipt,
                &historical,
                &price_names,
                &defaults,
                &extra,
            )?;
            Ok(json!({
                "document": doc,
                "repairs": repairs,
            }))
        }
        "cutover_generated_model_contexts" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let receipt = payload.get("receipt").filter(|v| !v.is_null());
            let price_names = state.get_price_names(payload);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let pairs =
                cutover_generated_model_contexts(doc, receipt, &price_names, &defaults, &extra)?;
            Ok(Value::Array(
                pairs.into_iter().map(|(c, m)| json!([c, m])).collect(),
            ))
        }
        "reconcile_generated_model_context" => {
            let mut doc = payload.get("document").cloned().unwrap_or(Value::Null);
            let mut generated: BTreeSet<(String, String)> = BTreeSet::new();
            for item in array_arg(payload, "generated") {
                if let Some(arr) = item.as_array() {
                    if arr.len() == 2 {
                        generated.insert((py_str(&arr[0]), py_str(&arr[1])));
                    }
                }
            }
            let official = array_arg(payload, "official_directory");
            let repairs = reconcile_generated_model_context(&mut doc, &generated, &official)?;
            Ok(json!({
                "document": doc,
                "repairs": repairs,
            }))
        }

        // ------------------------------------------------------------------
        // Template supply convergence
        // ------------------------------------------------------------------
        "template-supply" => {
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("ts_find_template");
            dispatch_op(state, action, payload)
        }
        "ts_find_template" => {
            let doc = map_arg(payload, "document");
            let access = map_arg(payload, "access");
            let templates = array_arg(payload, "templates");
            Ok(find_template(&doc, &access, &templates)
                .cloned()
                .unwrap_or(Value::Null))
        }
        "ts_probe_plan" => {
            let doc = map_arg(payload, "document");
            let access = map_arg(payload, "access");
            let template = map_arg(payload, "template");
            let (url, proto, faces, default_face_headers) = probe_plan(&doc, &access, &template);
            Ok(json!({
                "url": url,
                "protocol": proto,
                "faces": Value::Object(faces),
                "default_face_headers": Value::Object(default_face_headers),
            }))
        }
        "ts_probe_transport_key" => {
            let wire = str_arg(payload, "wire");
            let url = str_arg(payload, "url");
            let protocol = str_arg(payload, "protocol");
            let headers = map_arg(payload, "headers");
            let key = probe_transport_key(&wire, &url, &protocol, &headers);
            Ok(wire_face_key_to_json(&key))
        }
        "ts_missing_probe_recipes" => {
            let doc = map_arg(payload, "document");
            let access = map_arg(payload, "access");
            let template = map_arg(payload, "template");
            let dual_face_hosts = str_set_arg(payload, "dual_face_hosts");
            Ok(Value::Array(missing_probe_recipes(
                &doc,
                &access,
                &template,
                &dual_face_hosts,
            )))
        }
        "ts_recipe_probe_entry" => {
            let recipe = map_arg(payload, "recipe");
            Ok(recipe_probe_entry(&recipe))
        }
        "ts_probe_cell_connection_headers" => {
            let item = array_arg(payload, "item");
            let default_url = str_arg(payload, "default_url");
            let default_headers = payload
                .get("default_face_headers")
                .and_then(as_plain_object);
            Ok(Value::Object(probe_cell_connection_headers(
                &item,
                &default_url,
                default_headers,
            )))
        }
        "ts_backfill_request_faces" => {
            let mut working = payload.get("working").cloned().unwrap_or(Value::Null);
            let access = map_arg(payload, "access");
            let template = map_arg(payload, "template");
            let mut stats = map_arg(payload, "stats");
            let dual_face_hosts = str_set_arg(payload, "dual_face_hosts");
            let changed = backfill_request_faces(
                &mut working,
                &access,
                &template,
                &mut stats,
                &dual_face_hosts,
            )?;
            Ok(json!({
                "changed": changed,
                "working": working,
                "stats": Value::Object(stats),
            }))
        }
        "ts_transplant" => {
            let mut working = payload.get("working").cloned().unwrap_or(Value::Null);
            let access = map_arg(payload, "access");
            let bundle = map_arg(payload, "bundle");
            let mut stats = map_arg(payload, "stats");
            let grantable = str_set_arg(payload, "grantable_credentials");
            let mut cell_verdicts: BTreeMap<(String, WireFaceKey), String> = BTreeMap::new();
            for entry in array_arg(payload, "cell_verdicts") {
                if let Some(arr) = entry.as_array() {
                    if arr.len() >= 3 {
                        let cid = py_str(&arr[0]);
                        if let Some(fk) = parse_wire_face_key(&arr[1]) {
                            let verdict = py_str(&arr[2]);
                            cell_verdicts.insert((cid, fk), verdict);
                        }
                    }
                }
            }
            let (changed, unroutable) = transplant_bundle(
                &mut working,
                &access,
                &bundle,
                &cell_verdicts,
                &mut stats,
                &grantable,
            );
            Ok(json!({
                "changed": changed,
                "working": working,
                "stats": Value::Object(stats),
                "unroutable": unroutable.into_iter().map(|(a, i)| json!([a, i])).collect::<Vec<Value>>(),
            }))
        }
        "ts_supersede_renamed_supply" => {
            let mut working = payload.get("working").cloned().unwrap_or(Value::Null);
            let access = map_arg(payload, "access");
            let template = map_arg(payload, "template");
            let mut stats = map_arg(payload, "stats");
            let admitted = payload.get("admitted").unwrap_or(&Value::Null);
            let dual_face_hosts = str_set_arg(payload, "dual_face_hosts");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let changed = supersede_renamed_supply(
                &mut working,
                &access,
                &template,
                &mut stats,
                admitted,
                &dual_face_hosts,
                now,
            )?;
            Ok(json!({
                "changed": changed,
                "working": working,
                "stats": Value::Object(stats),
            }))
        }

        "register_media_facts" => {
            let entries = array_arg(payload, "media_facts");
            let parsed = parse_media_facts_array(&entries);
            let encoded = serde_json::to_string(&entries).unwrap_or_default();
            let digest = sha256_hex(encoded.as_bytes());
            state.media_facts_cache.insert(digest.clone(), parsed);
            Ok(json!({ "digest": digest }))
        }
        "public_projection" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let release_dates = map_arg(payload, "release_dates");
            let official_pricing_rows = map_arg(payload, "official_pricing_rows");
            let media_facts = state.get_media_facts(payload);
            public_projection_document(
                doc,
                &defaults,
                &extra,
                &release_dates,
                &official_pricing_rows,
                &media_facts,
            )
        }
        "reasoning_choices" => {
            let profile = payload.get("profile").unwrap_or(&Value::Null);
            let dialects = str_set_arg(payload, "registered_dialects");
            let (support, disable, depths) = reasoning_choices(profile, &dialects);
            Ok(json!([support, disable, depths]))
        }
        "reasoning_controls" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let dialects = str_set_arg(payload, "registered_dialects");
            let track = payload
                .get("track_resolved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let (rows, resolved) =
                reasoning_controls(doc, &defaults, &extra, &dialects, track, now)?;
            Ok(json!({ "rows": rows, "resolved_deployments": resolved }))
        }
        "registration_missing_fields" => {
            let model = payload.get("model").unwrap_or(&Value::Null);
            let defaults = state.get_or_parse_defaults(payload)?;
            let pricing_ids = str_set_arg(payload, "pricing_model_ids");
            let media_facts = state.get_media_facts(payload);
            let dialects = str_set_arg(payload, "registered_dialects");
            let missing = registration_missing_fields(
                model,
                &defaults,
                &pricing_ids,
                &media_facts,
                &dialects,
            );
            Ok(Value::Array(
                missing.into_iter().map(Value::String).collect(),
            ))
        }
        "prepare_registration_document" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let prev = payload.get("previous").unwrap_or(&Value::Null);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let release_dates = map_arg(payload, "release_dates");
            let official_pricing_rows = map_arg(payload, "official_pricing_rows");
            let pricing_ids = str_set_arg(payload, "pricing_model_ids");
            let media_facts = state.get_media_facts(payload);
            let dialects = str_set_arg(payload, "registered_dialects");
            prepare_registration_document(
                doc,
                prev,
                &defaults,
                &extra,
                &release_dates,
                &official_pricing_rows,
                &pricing_ids,
                &media_facts,
                &dialects,
            )
        }
        "defer_incomplete_discovered_models" => {
            let mut incoming = payload.get("incoming").cloned().unwrap_or(Value::Null);
            let existing = array_arg(payload, "existing_models");
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let release_dates = map_arg(payload, "release_dates");
            let official_pricing_rows = map_arg(payload, "official_pricing_rows");
            let pricing_ids = str_set_arg(payload, "pricing_model_ids");
            let media_facts = state.get_media_facts(payload);
            let dialects = str_set_arg(payload, "registered_dialects");
            defer_incomplete_discovered_models(
                &mut incoming,
                &existing,
                &defaults,
                &extra,
                &release_dates,
                &official_pricing_rows,
                &pricing_ids,
                &media_facts,
                &dialects,
            )?;
            Ok(incoming)
        }

        "probe_plan_prepare" => {
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let manual = payload
                .get("manual")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let indices: Vec<i64> = payload
                .get("selected_credential_indices")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(as_exact_i64).collect())
                .unwrap_or_default();
            let model_ids: Option<Vec<String>> = payload
                .get("selected_model_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            probe_plan_prepare(bundle, manual, &indices, model_ids.as_deref())
        }
        "probe_plan_build" => {
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let manual = payload
                .get("manual")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let decoded = map_arg(payload, "decoded_by_index");
            probe_plan_build(bundle, manual, &decoded)
        }
        "daily_probe_bundles" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            Ok(Value::Array(daily_probe_bundles(doc)))
        }
        "carried_parse_bundle" => {
            let raw = str_arg(payload, "raw_text");
            carried_parse_bundle(&raw)
        }
        "carried_prepare_import" => {
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            carried_prepare_import(bundle, &defaults, &extra)
        }
        "bootstrap_parse_pending_provider" => {
            let raw = str_arg(payload, "raw_text");
            bootstrap_parse_pending_provider(&raw)
        }
        "bootstrap_plan_pending_provider" => {
            let pending = payload.get("pending").unwrap_or(&Value::Null);
            let models = array_arg(payload, "filtered_models");
            let raw_secret = str_arg(payload, "raw_secret");
            bootstrap_plan_pending_provider(pending, &models, &raw_secret)
        }
        "bootstrap_merge_missing_legacy_plan" => {
            let current_doc = payload.get("current_document").unwrap_or(&Value::Null);
            let plan_doc = payload.get("plan_document").unwrap_or(&Value::Null);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            bootstrap_merge_missing_legacy_plan(current_doc, plan_doc, &defaults, &extra)
        }
        "bootstrap_filter_missing_legacy" => {
            let current_doc = payload.get("current_document").unwrap_or(&Value::Null);
            let server_config = payload.get("server_config").unwrap_or(&Value::Null);
            let private_rows = array_arg(payload, "private_rows");
            Ok(bootstrap_filter_missing_legacy(
                current_doc,
                server_config,
                &private_rows,
            ))
        }
        "bootstrap_plan_credential_secret_repair" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let resolved = map_arg(payload, "resolved_secrets");
            Ok(bootstrap_plan_credential_secret_repair(doc, &resolved))
        }

        "route_binding_sha256" => {
            let meta = map_arg(payload, "metadata");
            Ok(Value::String(route_binding_sha256(&meta)))
        }
        "native_route_prepare" => {
            let candidates = array_arg(payload, "candidates");
            let owner_user_id = payload
                .get("owner_user_id")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            let tenant_id = str_arg(payload, "tenant_id");
            let revision = payload.get("revision").and_then(as_exact_i64).unwrap_or(0);
            let resolver_present = payload
                .get("resolver_present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let expected = payload
                .get("expected_route_identity")
                .filter(|v| !v.is_null());
            native_route_prepare(
                &candidates,
                owner_user_id,
                &tenant_id,
                revision,
                resolver_present,
                expected,
            )
        }
        "native_route_finalize" => {
            let candidate = payload.get("candidate").unwrap_or(&Value::Null);
            let base_url = str_arg(payload, "base_url");
            let headers = map_arg(payload, "headers");
            let metadata = map_arg(payload, "metadata");
            let secret = opt_str_arg(payload, "secret_plaintext");
            let owner_user_id = payload
                .get("owner_user_id")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            let tenant_id = str_arg(payload, "tenant_id");
            let revision = payload.get("revision").and_then(as_exact_i64).unwrap_or(0);
            let local_cidrs = str_vec_arg(payload, "local_cidrs");
            let responses_replay = payload
                .get("responses_reasoning_replay")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let preserve_parts = payload
                .get("chat_preserve_text_parts")
                .and_then(Value::as_bool);
            native_route_finalize(
                candidate,
                &base_url,
                &headers,
                &metadata,
                secret,
                owner_user_id,
                &tenant_id,
                revision,
                &local_cidrs,
                responses_replay,
                preserve_parts,
            )
        }
        "native_route_validate_template" => {
            let template = payload.get("template").unwrap_or(&Value::Null);
            let wire_model = str_arg(payload, "wire_model");
            let cap = payload
                .get("max_output_tokens")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            native_route_validate_template(template, &wire_model, cap)
        }
        "native_route_strip_wire_tools" => {
            let tools = payload.get("wire_tools").unwrap_or(&Value::Null);
            native_route_strip_wire_tools(tools)
        }
        "compiler_capability_routes" => {
            let handle = payload.get("handle").and_then(Value::as_u64).unwrap_or(0);
            let authority = state
                .compilers
                .get(&handle)
                .ok_or_else(|| RoutingError::value_error("invalid compiler handle"))?
                .clone();
            let capability = str_arg(payload, "capability");
            let req_protocols = str_vec_arg(payload, "required_protocols");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            Ok(Value::Array(capability_routes_for_authority(
                &authority,
                &capability,
                &req_protocols,
                now,
            )?))
        }
        "compiler_capability_route_groups" => {
            let handle = payload.get("handle").and_then(Value::as_u64).unwrap_or(0);
            let authority = state
                .compilers
                .get(&handle)
                .ok_or_else(|| RoutingError::value_error("invalid compiler handle"))?
                .clone();
            let reqs = map_arg(payload, "requirements");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let mut out = Map::new();
            for (cap, protos_val) in reqs {
                let protos: Vec<String> = protos_val
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let rows = capability_routes_for_authority(&authority, &cap, &protos, now)?;
                out.insert(cap, Value::Array(rows));
            }
            Ok(Value::Object(out))
        }
        "dispatch_classify_empty_primary" => {
            let rejections = map_arg(payload, "rejections");
            Err(dispatch_classify_empty_primary(&rejections))
        }

        "validate_secret_put" => {
            let plaintext = payload.get("plaintext").unwrap_or(&Value::Null);
            let secret_ref = opt_str_arg(payload, "secret_reference");
            let sub = payload
                .get("subscription_account")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (value, key_hint) = validate_secret_put(plaintext, secret_ref, sub)?;
            Ok(json!({ "value": value, "key_hint": key_hint }))
        }
        "validate_local_provider_id" => {
            let field = opt_str_arg(payload, "field").unwrap_or("provider_id");
            let id = validate_local_provider_id(payload.get("value"), field)?;
            Ok(Value::String(id))
        }
        "managed_provider_url_claimed" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let pid = str_arg(payload, "provider_id");
            let bundle = payload.get("bundle").unwrap_or(&Value::Null);
            Ok(Value::Bool(managed_provider_url_claimed(doc, &pid, bundle)))
        }
        "prepare_managed_provider_replacement" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let pid = str_arg(payload, "provider_id");
            let refreshed = payload.get("refreshed").unwrap_or(&Value::Null);
            let rev = payload.get("revision").and_then(as_exact_i64).unwrap_or(0);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            prepare_managed_provider_replacement(doc, &pid, refreshed, rev, &defaults, &extra)
        }
        "prepare_managed_provider_deletion" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let pid = str_arg(payload, "provider_id");
            let rev = payload.get("revision").and_then(as_exact_i64).unwrap_or(0);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            prepare_managed_provider_deletion(doc, &pid, rev, &defaults, &extra)
        }
        "converge_media_kinds" => {
            let mut doc = payload.get("document").cloned().unwrap_or(Value::Null);
            let media_facts = state.get_media_facts(payload);
            let converged = converge_media_kinds(&mut doc, &media_facts)?;
            Ok(json!({ "document": doc, "converged": converged }))
        }
        "wc_adopt_declared_name" => {
            let mut model = map_arg(payload, "model");
            let tmpl = payload.get("template_row").and_then(as_plain_object);
            let price_names = state.get_price_names(payload);
            let changed = adopt_declared_name(&mut model, tmpl, &price_names);
            Ok(json!({ "changed": changed, "model": Value::Object(model) }))
        }
        "wc_retired_model_keys" => {
            let templates = array_arg(payload, "templates");
            let keys: Vec<Value> = retired_model_keys(&templates)
                .into_iter()
                .map(Value::String)
                .collect();
            Ok(Value::Array(keys))
        }
        "wc_assemble_catalog" => {
            let directory = array_arg(payload, "directory");
            let media_directory = array_arg(payload, "media_directory");
            let bundles = array_arg(payload, "compiled_bundles");
            Ok(assemble_world_catalog(
                &directory,
                &media_directory,
                &bundles,
            ))
        }
        "wc_prepare_sync" => {
            let current = payload.get("current").unwrap_or(&Value::Null);
            let creators = array_arg(payload, "creators");
            let models = array_arg(payload, "models");
            let templates = array_arg(payload, "templates");
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let release_dates = map_arg(payload, "release_dates");
            let official_pricing_rows = map_arg(payload, "official_pricing_rows");
            let pricing_ids = str_set_arg(payload, "pricing_model_ids");
            let media_facts = state.get_media_facts(payload);
            let dialects = str_set_arg(payload, "registered_dialects");
            wc_prepare_sync(
                current,
                &creators,
                &models,
                &templates,
                &defaults,
                &extra,
                &release_dates,
                &official_pricing_rows,
                &pricing_ids,
                &media_facts,
                &dialects,
            )
        }
        "wc_apply_sync_pass" => {
            let working = payload.get("working").cloned().unwrap_or(Value::Null);
            let creators = array_arg(payload, "creators");
            let models = array_arg(payload, "models");
            let templates = array_arg(payload, "templates");
            let retired = str_set_arg(payload, "retired_keys");
            let legacy_receipt = payload.get("legacy_receipt").filter(|v| !v.is_null());
            let historical = map_arg(payload, "historical_contexts");
            let mut generated: BTreeSet<(String, String)> = BTreeSet::new();
            for item in array_arg(payload, "generated_contexts") {
                if let Some(arr) = item.as_array() {
                    if arr.len() == 2 {
                        generated.insert((py_str(&arr[0]), py_str(&arr[1])));
                    }
                }
            }
            let official = array_arg(payload, "official_directory");
            let cutover_id = str_arg(payload, "cutover_receipt_id");
            let repair_pending = payload
                .get("context_repair_pending")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let price_names = state.get_price_names(payload);
            let media_facts = state.get_media_facts(payload);
            wc_apply_sync_pass(
                working,
                &creators,
                &models,
                &templates,
                &retired,
                legacy_receipt,
                &historical,
                &generated,
                &official,
                &cutover_id,
                repair_pending,
                &defaults,
                &extra,
                &price_names,
                &media_facts,
            )
        }
        "ts_apply_convergence_pass" => {
            let previous = payload.get("previous").unwrap_or(&Value::Null);
            let mut matched: Vec<(String, Map<String, Value>)> = Vec::new();
            for item in array_arg(payload, "matched") {
                if let Some(arr) = item.as_array() {
                    if arr.len() >= 2 {
                        if let Some(tmpl) = as_plain_object(&arr[1]) {
                            matched.push((py_str(&arr[0]), tmpl.clone()));
                        }
                    }
                }
            }
            let mut plans: Vec<ConvergencePlan> = Vec::new();
            for item in array_arg(payload, "plans") {
                if let Some(arr) = item.as_array() {
                    if arr.len() >= 3 {
                        if let Some(bundle) = as_plain_object(&arr[1]) {
                            let mut cv: BTreeMap<(String, WireFaceKey), String> = BTreeMap::new();
                            if let Some(entries) = arr[2].as_array() {
                                for entry in entries {
                                    if let Some(ea) = entry.as_array() {
                                        if ea.len() >= 3 {
                                            if let Some(fk) = parse_wire_face_key(&ea[1]) {
                                                cv.insert((py_str(&ea[0]), fk), py_str(&ea[2]));
                                            }
                                        }
                                    }
                                }
                            }
                            plans.push((py_str(&arr[0]), bundle.clone(), cv));
                        }
                    }
                }
            }
            let mut planned_creds: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map_arg(payload, "planned_credentials") {
                planned_creds.insert(k, v);
            }
            let dual_face_hosts = str_set_arg(payload, "dual_face_hosts");
            let now = opt_f64_arg(payload, "now").unwrap_or(0.0);
            let defaults = state.get_or_parse_defaults(payload)?;
            let extra = str_vec_arg(payload, "extra_thinking_formats");
            let release_dates = map_arg(payload, "release_dates");
            let official_pricing_rows = map_arg(payload, "official_pricing_rows");
            let pricing_ids = str_set_arg(payload, "pricing_model_ids");
            let media_facts = state.get_media_facts(payload);
            let dialects = str_set_arg(payload, "registered_dialects");
            apply_convergence_pass(
                previous,
                &matched,
                &plans,
                &planned_creds,
                &dual_face_hosts,
                now,
                &defaults,
                &extra,
                &release_dates,
                &official_pricing_rows,
                &pricing_ids,
                &media_facts,
                &dialects,
            )
        }

        other => Err(RoutingError::value_error(format!(
            "unknown model-routing operation: {other}"
        ))),
    }
}
