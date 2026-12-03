//! Unified stateful JSON-lines RPC dispatcher for `tofu-llm-dispatch-cli`
//! and in-process Rust callers.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::cache_settle::{
    self, CacheSettleStore, CodexWaitRequest, GenericWaitRequest, PlanBeforeSendInput,
};
use crate::catalog_sync;
use crate::config;
use crate::contention::{self, ContentionConfig, ContentionStore, GateEntry, GateKey, GateState};
use crate::context_policy::{
    self, PinnedProfileInput, ResolveNativeLocalityInput, ResolveNativeProfileInput,
    TaskLocalInferenceInput, ValidateNativeScopeInput, VerifyIssuedGroupInput,
    VerifyLegacyCompactionInput,
};
use crate::conv_affinity::{self, AffinityKey, ConvAffinityStore};
use crate::discovery;
use crate::dispatch_loop::{
    self, BodyAdaptationPlanInput, DispatchMetadataInput, EmptyPickPlanInput, ExhaustionPlanInput,
    LoopTopPlanInput, RaceErrorActionInput, SaturationPlanInput, StreamOnlySlotInput,
};
use crate::dispatch_policy::{self, QuotaWaitingSlotInput, StreamSettlementInput};
use crate::dispatcher::{
    self, BenchmarkSlotInput, BuildSlotSpecInput, CandidateSlotView, LoadedModelSlotInput,
    QuotaHoldSlotInput, QuotaWaitRepickSlotInput, ResourceSlotInput, SelectSlotRequest,
    SlotInfoInput, SummarizeSlotInput,
};
use crate::ephemeral::{self, EphemeralGroupHandleInput, EphemeralSlotSpecInput};
use crate::failure_policy::{self, BillingStopEvidenceInput, FailurePlanRequest};
use crate::model_policy;
use crate::outage::{
    self, CredentialSlotInfo, OutageHoldStepInput, RouteAttemptTraceState, RouteSlotRef,
    MAX_ROUTE_SNAPSHOT_BYTES_DEFAULT,
};
use crate::provider_face;
use crate::quota_recovery::{
    QuotaRecoveryStore, QuotaSlotIdentity, ReconcileStopInput, WaitingCandidateInput,
};
use crate::quota_watch::{self, LaneRefInput, QuotaWatchEngine};
use crate::retry_i18n::{self, RetryPhaseEventBudget};
use crate::retry_state::{
    self, AccountSlotRef, BadRequestSlotRef, EffectiveExclusionsInput, PermissionSlotRef,
    StepResetInput,
};
use crate::slot::{
    self, SlotErrorInput, SlotNormalizeInitInput, SlotScoreInput, SlotSuccessInput,
    SlotTruncationInput,
};
use crate::slot_pool::{SlotPoolEntryInput, SlotPoolIndex};
use crate::url;

#[derive(Clone, Debug)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
}

impl RpcError {
    pub fn value_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".to_owned(),
            message: msg.into(),
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

#[derive(Default)]
pub struct RpcState {
    next_handle: u64,
    pub conv_affinity: ConvAffinityStore,
    pub cache_settle: CacheSettleStore,
    pub quota_watches: HashMap<u64, QuotaWatchEngine>,
    pub retry_budgets: HashMap<u64, RetryPhaseEventBudget>,
    pub route_traces: HashMap<u64, RouteAttemptTraceState>,
    pub contention_stores: HashMap<u64, ContentionStore>,
    pub quota_recoveries: HashMap<u64, QuotaRecoveryStore>,
    pub slot_pools: HashMap<u64, SlotPoolIndex>,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_handle(&mut self) -> u64 {
        self.next_handle += 1;
        self.next_handle
    }
}

fn str_field<'a>(p: &'a Value, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_field<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p.get(key).and_then(Value::as_str)
}

fn f64_field(p: &Value, key: &str, default: f64) -> f64 {
    p.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn opt_f64_field(p: &Value, key: &str) -> Option<f64> {
    p.get(key).and_then(Value::as_f64)
}

fn i64_field(p: &Value, key: &str, default: i64) -> i64 {
    p.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn bool_field(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn string_vec(p: &Value, key: &str) -> Vec<String> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn string_set(p: &Value, key: &str) -> BTreeSet<String> {
    string_vec(p, key).into_iter().collect()
}

fn pair_vec(p: &Value, key: &str) -> Vec<(String, String)> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let a = item.as_array()?;
                    if a.len() == 2 {
                        Some((a[0].as_str()?.to_owned(), a[1].as_str()?.to_owned()))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn cidrs_field(p: &Value, key: &str) -> Vec<url::Cidr> {
    url::parse_cidr_slice(&string_vec(p, key))
}

fn parse_typed<T: serde::de::DeserializeOwned>(v: &Value, label: &str) -> Result<T, RpcError> {
    serde_json::from_value(v.clone())
        .map_err(|e| RpcError::value_error(format!("invalid {label}: {e}")))
}

fn u64_vec(p: &Value, key: &str) -> Vec<u64> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

fn f64_map(p: &Value, key: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    if let Some(obj) = p.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(f) = v.as_f64() {
                out.insert(k.clone(), f);
            }
        }
    }
    out
}

fn parse_gate_key(v: &Value) -> Result<GateKey, RpcError> {
    let arr = v
        .as_array()
        .ok_or_else(|| RpcError::value_error("gate must be a 3-element array"))?;
    if arr.len() != 3 {
        return Err(RpcError::value_error("gate must have 3 elements"));
    }
    Ok((
        arr[0].as_str().unwrap_or("").to_owned(),
        arr[1].as_str().unwrap_or("").to_owned(),
        arr[2].as_str().unwrap_or("").to_owned(),
    ))
}

fn parse_contention_config(payload: &Value) -> Result<ContentionConfig, RpcError> {
    let mut cfg: ContentionConfig = match payload.get("config") {
        Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
        _ => ContentionConfig::default(),
    };
    if let Some(mg) = payload.get("max_gates").and_then(Value::as_i64) {
        cfg.max_gates = mg.max(1) as usize;
    }
    Ok(cfg)
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-llm-dispatch",
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "pure-rust",
            "capabilities": [
                "url", "config", "discovery", "model_policy", "provider_face",
                "retry_i18n", "outage", "cache_settle", "conv_affinity",
                "quota_watch", "slot", "slot_pool", "contention", "dispatcher",
                "catalog_sync", "dispatch_policy", "dispatch_loop",
                "failure_policy", "quota_recovery", "context_policy",
                "ephemeral", "retry_state"
            ],
        })),

        // ── URL & locality ──
        "url_hostname" => Ok(json!(url::hostname(str_field(payload, "url")))),
        "url_normalize_base" => Ok(json!(url::normalize_base_url(str_field(payload, "url")))),
        "url_parse_cidrs_csv" => {
            let (valid, invalid) = url::parse_cidrs_csv(str_field(payload, "raw"));
            let canonical: Vec<String> = valid.iter().map(ToString::to_string).collect();
            Ok(json!({"cidrs": canonical, "invalid": invalid}))
        }
        "url_is_local_endpoint" => Ok(json!(url::is_local_endpoint(
            str_field(payload, "url"),
            &cidrs_field(payload, "cidrs")
        ))),
        "url_is_raw_ip_host" => Ok(json!(url::is_raw_ip_host(str_field(payload, "url")))),
        "url_should_bypass_proxy" => Ok(json!(url::should_bypass_proxy(
            str_field(payload, "url"),
            &cidrs_field(payload, "cidrs")
        ))),
        "url_is_local_inference" => Ok(json!(url::is_local_inference(
            str_field(payload, "protocol"),
            str_field(payload, "credential_kind"),
            str_field(payload, "brand"),
            str_field(payload, "base_url"),
            &cidrs_field(payload, "cidrs")
        ))),
        "url_network_endpoint" => {
            let ep = url::network_endpoint(str_field(payload, "url"));
            Ok(match ep {
                Some((h, p)) => json!([h, p]),
                None => Value::Null,
            })
        }
        "url_port_key" => Ok(json!(url::port_key(
            str_field(payload, "host"),
            i64_field(payload, "port", 0).clamp(0, 65535) as u16
        ))),
        "url_parse_host_port" => {
            let (h, p) = url::parse_host_port(
                str_field(payload, "raw"),
                i64_field(payload, "default_port", 80).clamp(0, 65535) as u16,
            );
            Ok(json!([h, p]))
        }
        "url_normalise_ephemeral_syntax" => {
            url::normalise_ephemeral_base_url_syntax(str_field(payload, "url"))
                .map(|s| json!(s))
                .map_err(RpcError::value_error)
        }
        "url_plan_models" => {
            let planned = url::plan_models_url(
                str_field(payload, "base_url"),
                str_field(payload, "models_path"),
                str_field(payload, "protocol"),
            );
            Ok(match planned {
                Some((models_url, effective_base)) => json!({
                    "ok": true,
                    "models_url": models_url,
                    "effective_base": effective_base,
                }),
                None => json!({
                    "ok": false,
                    "effective_base": url::normalize_base_url(str_field(payload, "base_url")),
                }),
            })
        }
        "url_bare_origin_v1_fallback" => {
            let fb = url::bare_origin_v1_fallback(
                str_field(payload, "effective_base"),
                str_field(payload, "models_path"),
            );
            Ok(match fb {
                Some((alt_base, alt_url)) => json!([alt_base, alt_url]),
                None => Value::Null,
            })
        }
        "url_origin" => Ok(json!(url::origin_of(str_field(payload, "base_url")))),

        // ── Config & Pricing ──
        "config_default_slots" => Ok(Value::Object(config::default_slot_configs_map())),
        "config_model_alias_groups" => {
            let groups: Vec<Vec<&str>> = config::MODEL_ALIAS_GROUPS
                .iter()
                .map(|g| g.to_vec())
                .collect();
            Ok(json!(groups))
        }
        "config_pricing_tiers" => {
            let rows: Vec<Value> = config::PRICING_TIERS
                .iter()
                .map(|(t, i, o)| json!([t, i, o]))
                .collect();
            Ok(Value::Array(rows))
        }
        "config_tier_matches" => {
            let in_max = f64_field(payload, "in_max", 0.0);
            let out_max = f64_field(payload, "out_max", 0.0);
            let inp = opt_f64_field(payload, "input_price");
            let out = opt_f64_field(payload, "output_price");
            let fallback = opt_f64_field(payload, "fallback_cost_per_1k");
            Ok(json!(config::tier_matches(
                in_max, out_max, inp, out, fallback
            )))
        }
        "config_compute_pricing_tiers" => {
            let inp = opt_f64_field(payload, "input_price");
            let out = opt_f64_field(payload, "output_price");
            let fallback = opt_f64_field(payload, "fallback_cost_per_1k");
            Ok(json!(config::compute_pricing_tiers(
                inp,
                out,
                fallback,
                &config::PRICING_TIERS
            )))
        }
        "config_row_price_usd" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let top_key = str_field(payload, "top_key");
            let nested_key = str_field(payload, "nested_key");
            let rate = f64_field(payload, "usd_cny_rate", config::DEFAULT_USD_CNY_RATE);
            Ok(json!(config::row_price_usd(row, top_key, nested_key, rate)))
        }
        "config_reevaluate_pricing_tags" => {
            let mut models = payload
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut catalog_prices: BTreeMap<String, (Option<f64>, Option<f64>)> = BTreeMap::new();
            if let Some(cp) = payload.get("catalog_prices").and_then(Value::as_object) {
                for (k, v) in cp {
                    let inp = v.get("input").and_then(Value::as_f64);
                    let out = v.get("output").and_then(Value::as_f64);
                    catalog_prices.insert(k.clone(), (inp, out));
                }
            }
            let strip_unpriced = bool_field(payload, "strip_unpriced", true);
            let rate = f64_field(payload, "usd_cny_rate", config::DEFAULT_USD_CNY_RATE);
            let non_chat = if payload.get("non_chat_caps").is_some() {
                string_set(payload, "non_chat_caps")
            } else {
                config::default_non_chat_caps()
            };
            let mut summary = config::reevaluate_pricing_tags(
                &mut models,
                &catalog_prices,
                strip_unpriced,
                rate,
                &non_chat,
            );
            let log_prefix = str_field(payload, "log_prefix");
            if !log_prefix.is_empty() {
                let added: BTreeMap<String, i64> = summary
                    .get("added")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let removed: BTreeMap<String, i64> = summary
                    .get("removed")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let changed = summary.get("changed").and_then(Value::as_i64).unwrap_or(0);
                let total = summary.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
                let ls = config::format_pricing_log_summary(
                    &added, &removed, changed, total, log_prefix,
                );
                if let Some(obj) = summary.as_object_mut() {
                    obj.insert("log_summary".into(), json!(ls));
                }
            }
            let log_summary = summary.get("log_summary").cloned().unwrap_or(Value::Null);
            Ok(json!({
                "models": models,
                "summary": summary,
                "log_summary": log_summary,
            }))
        }

        // ── Discovery ──
        "discovery_detect_brand" => {
            let (brand, display) = discovery::detect_brand(
                str_field(payload, "base_url"),
                &cidrs_field(payload, "cidrs"),
            );
            Ok(json!([brand, display]))
        }
        "discovery_is_chat_template_kwargs_engine" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(discovery::is_chat_template_kwargs_engine(models)))
        }
        "discovery_detect_thinking_format" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(discovery::detect_thinking_format(
                models,
                str_field(payload, "brand")
            )))
        }
        "discovery_task_capability" => Ok(json!(discovery::task_capability(str_field(
            payload, "model_id"
        )))),
        "discovery_infer_capabilities" => {
            let meta = payload.get("model_meta").filter(|v| !v.is_null());
            let tiers = string_vec(payload, "pricing_tiers");
            Ok(json!(discovery::infer_capabilities(
                str_field(payload, "model_id"),
                meta,
                &tiers
            )))
        }
        "discovery_infer_rpm" => {
            let caps = string_vec(payload, "capabilities");
            Ok(json!(discovery::infer_rpm(
                str_field(payload, "model_id"),
                &caps
            )))
        }
        "discovery_infer_cost" => {
            let caps = string_vec(payload, "capabilities");
            Ok(json!(discovery::infer_cost(
                str_field(payload, "model_id"),
                &caps,
                opt_f64_field(payload, "pricing_input"),
                opt_f64_field(payload, "pricing_output")
            )))
        }
        "discovery_supported_endpoint_faces" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            Ok(json!(discovery::supported_endpoint_faces(val)))
        }
        "discovery_catalog_profile_metadata" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(discovery::build_catalog_profile_metadata(row))
        }
        "discovery_build_headers" => {
            let extra = payload.get("extra_headers").and_then(Value::as_object);
            Ok(Value::Object(discovery::build_discovery_headers(
                str_field(payload, "protocol"),
                str_field(payload, "api_key"),
                extra,
            )))
        }
        "discovery_parse_model_rows" => {
            let raw_models = payload
                .get("raw_models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut entries = Vec::new();
            for row in raw_models {
                if let Some(parsed) = discovery::parse_discovered_model_base(row) {
                    entries.push(json!({"entry": parsed, "raw": row}));
                }
            }
            Ok(Value::Array(entries))
        }
        "discovery_match_openrouter_pricing" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let or_models = payload
                .get("or_models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (out, updated) = discovery::match_openrouter_pricing(models, or_models);
            Ok(json!({"models": out, "updated": updated}))
        }
        "discovery_summarize_probe" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(discovery::summarize_probe_models(models))
        }

        // ── Model Policy ──
        "model_entry_clean" => Ok(json!(model_policy::clean_ids(payload.get("values")))),
        "model_entry_has_explicit_pool" => {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            Ok(json!(model_policy::has_explicit_pool(entry)))
        }
        "model_entry_resolve_request_ids" => {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            let cell = payload.get("cell").filter(|v| !v.is_null());
            Ok(json!(model_policy::resolve_request_ids(entry, cell)))
        }
        "model_entry_routing_group" => {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            let grp: Vec<String> = model_policy::routing_group(entry).into_iter().collect();
            Ok(json!(grp))
        }
        "openai_is_official_provider" => {
            let prov = payload.get("provider").unwrap_or(&Value::Null);
            Ok(json!(model_policy::is_official_openai_provider(prov)))
        }
        "openai_normalize_official_provider" => {
            let prov = payload.get("provider").unwrap_or(&Value::Null);
            Ok(model_policy::normalize_official_openai_provider(prov))
        }
        "compaction_native_mode" => Ok(json!(model_policy::native_compaction_mode_for_route(
            str_field(payload, "protocol"),
            str_field(payload, "model"),
            str_field(payload, "responses_profile"),
            str_field(payload, "base_url"),
            str_field(payload, "oauth"),
            bool_field(payload, "is_official_gpt56", false),
        ))),
        "measured_speed_evidence" => {
            let mut samples = Vec::new();
            if let Some(arr) = payload.get("samples").and_then(Value::as_array) {
                for item in arr {
                    if let Some(a) = item.as_array() {
                        if a.len() == 2 {
                            if let (Some(id), Some(tp)) = (a[0].as_str(), a[1].as_f64()) {
                                samples.push((id.to_owned(), tp));
                            }
                        }
                    }
                }
            }
            Ok(model_policy::measured_speed_evidence(&samples))
        }

        // ── Provider Face ──
        "face_provider_faces" => {
            let prov = payload.get("provider").unwrap_or(&Value::Null);
            Ok(Value::Object(provider_face::provider_faces(prov)))
        }
        "face_anthropic_face" => {
            let faces = payload
                .get("faces")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(json!(provider_face::anthropic_face(&faces)))
        }
        "face_discover_dual_hosts" => {
            let templates = payload
                .get("templates")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(provider_face::discover_dual_face_hosts(templates)))
        }
        "face_resolve" => {
            let prov = payload.get("provider").unwrap_or(&Value::Null);
            let entry = payload.get("model_entry").unwrap_or(&Value::Null);
            let hosts = string_set(payload, "dual_face_hosts");
            let wire_id = str_field(payload, "wire_id");
            let is_claude = bool_field(payload, "is_claude_entry", false);
            Ok(provider_face::resolve_face(
                prov, entry, &hosts, wire_id, is_claude,
            ))
        }
        "face_account_namespace_map" => {
            let providers = payload
                .get("providers")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(provider_face::account_namespace_map(providers)))
        }
        "face_merge_duplicate_accounts" => {
            let providers = payload
                .get("providers")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (changed, merged, dropped) =
                provider_face::merge_duplicate_account_faces(providers);
            Ok(json!({
                "changed": changed,
                "providers": merged,
                "dropped": dropped,
            }))
        }

        // ── Retry i18n & Budget ──
        "retry_cooldown_wait_label" => {
            let causes = string_set(payload, "causes");
            let (reason, status) = retry_i18n::cooldown_wait_label(&causes);
            Ok(json!([reason, status]))
        }
        "retry_phase_fields" => Ok(retry_i18n::retry_phase_fields(
            str_field(payload, "model"),
            i64_field(payload, "attempt", 0),
            str_field(payload, "reason"),
            i64_field(payload, "status_code", 0),
            str_field(payload, "legacy_detail"),
        )),
        "retry_budget_create" => {
            let max_sig = i64_field(
                payload,
                "max_signatures",
                RetryPhaseEventBudget::DEFAULT_MAX_SIGNATURES as i64,
            )
            .max(1) as usize;
            let max_ev = i64_field(
                payload,
                "max_events_per_signature",
                RetryPhaseEventBudget::DEFAULT_MAX_EVENTS_PER_SIGNATURE as i64,
            )
            .max(1) as usize;
            let handle = state.alloc_handle();
            state
                .retry_budgets
                .insert(handle, RetryPhaseEventBudget::new(max_sig, max_ev));
            Ok(json!({"handle": handle}))
        }
        "retry_budget_drop" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            state.retry_budgets.remove(&handle);
            Ok(json!(true))
        }
        "retry_budget_should_emit" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let sig = str_field(payload, "signature");
            let b = state
                .retry_budgets
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown retry_budget handle"))?;
            Ok(json!(b.should_emit(sig)))
        }
        "retry_budget_should_emit_wait" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let sig = str_field(payload, "signature");
            let b = state
                .retry_budgets
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown retry_budget handle"))?;
            Ok(json!(b.should_emit_wait(sig)))
        }
        "retry_budget_complete_wait" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let sig = str_field(payload, "signature");
            let b = state
                .retry_budgets
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown retry_budget handle"))?;
            Ok(json!(b.complete_wait(sig)))
        }
        "retry_budget_step" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let sig = str_field(payload, "signature");
            let advance = i64_field(payload, "advance", 0).max(0) as usize;
            let wait_mode = bool_field(payload, "wait_mode", false);
            let b = state
                .retry_budgets
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown retry_budget handle"))?;
            Ok(b.step_emit(sig, advance, wait_mode))
        }

        // ── Outage & Route Trace & Hygiene ──
        "route_trace_create" => {
            let handle = state.alloc_handle();
            state
                .route_traces
                .insert(handle, RouteAttemptTraceState::new());
            Ok(json!({"handle": handle}))
        }
        "route_trace_drop" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            state.route_traces.remove(&handle);
            Ok(json!(true))
        }
        "route_trace_note_cause" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cause = str_field(payload, "cause");
            let t = state
                .route_traces
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown route_trace handle"))?;
            t.note_cause(cause);
            Ok(json!(t.pending_cause))
        }
        "route_trace_start" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let now_epoch = f64_field(payload, "now", 0.0);
            let max_bytes = i64_field(
                payload,
                "max_bytes",
                MAX_ROUTE_SNAPSHOT_BYTES_DEFAULT as i64,
            )
            .max(1) as usize;
            let template = payload.get("template").filter(|v| !v.is_null());
            let t = state
                .route_traces
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown route_trace handle"))?;
            Ok(t.start(template, now_epoch, max_bytes))
        }
        "route_trace_snapshot" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let t = state
                .route_traces
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown route_trace handle"))?;
            Ok(json!({
                "snapshot": t.snapshot,
                "pending_cause": t.pending_cause,
            }))
        }
        "outage_backoff_delay" => {
            let count = i64_field(payload, "count", 0).max(0) as usize;
            Ok(json!(outage::backoff_delay(count)))
        }
        "outage_route_unavailable_reason" => Ok(json!(outage::route_unavailable_reason(
            str_field(payload, "gateway_message"),
            str_field(payload, "error_str"),
        ))),
        "outage_matching_route_pairs" => {
            let slot: RouteSlotRef =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let pool: Vec<RouteSlotRef> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            Ok(json!(outage::matching_route_pairs(&slot, &pool)))
        }
        "outage_matching_endpoint_pairs" => {
            let slot: RouteSlotRef =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let pool: Vec<RouteSlotRef> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            let default_base = str_field(payload, "default_base_url");
            let (ep, pairs) = outage::matching_endpoint_pairs(&slot, &pool, default_base);
            Ok(json!({
                "endpoint": ep.map(|(h, p)| json!([h, p])),
                "pairs": pairs,
            }))
        }
        "outage_credential_shares_source" => {
            let slot: CredentialSlotInfo =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let failed: CredentialSlotInfo =
                parse_typed(payload.get("failed").unwrap_or(&Value::Null), "failed")?;
            Ok(json!(outage::shares_credential_source(&slot, &failed)))
        }
        "outage_credential_impact" => {
            let failed: CredentialSlotInfo =
                parse_typed(payload.get("failed").unwrap_or(&Value::Null), "failed")?;
            let pool: Vec<CredentialSlotInfo> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            let owner = payload.get("owner").and_then(Value::as_i64);
            Ok(outage::compute_credential_outage_impact(
                &failed, &pool, owner,
            ))
        }
        "hygiene_advance_credential_anomaly" => {
            let (next, exhausted, limit) = outage::advance_credential_delivery_anomaly(
                bool_field(payload, "is_anomaly", false),
                i64_field(payload, "attempts", 0),
            );
            Ok(json!({"attempts": next, "exhausted": exhausted, "limit": limit}))
        }
        "hygiene_classify_unusable_stream" => Ok(json!(outage::is_unusable_stream_state(
            str_field(payload, "stream_state"),
            bool_field(payload, "missing_done", false),
        ))),
        "budget_provider_hold_seconds" => Ok(json!(outage::provider_hold_seconds(
            opt_f64_field(payload, "error_retry_after"),
            opt_f64_field(payload, "signal_retry_after"),
            payload.get("signal_remaining").and_then(Value::as_i64),
            opt_f64_field(payload, "signal_reset_s"),
        ))),

        // ── Cache Settle ──
        "cache_settle_estimate_prefix_tokens" => Ok(json!(cache_settle::estimate_prefix_tokens(
            payload.get("body_or_messages").unwrap_or(&Value::Null)
        ))),
        "cache_settle_is_cold_write" => Ok(json!(cache_settle::is_cold_write(
            i64_field(payload, "cache_write", 0),
            i64_field(payload, "cache_read", 0),
        ))),
        "cache_settle_generic_write_pending" => {
            Ok(json!(cache_settle::generic_cache_write_pending(
                i64_field(payload, "cache_write", 0),
                i64_field(payload, "cache_read", 0),
                bool_field(payload, "has_raw_creation_key", false),
                payload.get("raw_creation").and_then(Value::as_i64),
                bool_field(payload, "raw_creation_invalid", false),
                i64_field(payload, "uncached_input", 0),
                i64_field(payload, "total_input", 0),
                i64_field(payload, "warm_write_tokens", 4096),
            )))
        }
        "cache_settle_codex_write_pending" => Ok(json!(cache_settle::codex_cache_write_pending(
            i64_field(payload, "input_tokens", 0),
            i64_field(payload, "cache_read", 0),
            i64_field(payload, "codex_warm_write_tokens", 8192),
        ))),
        "cache_settle_compute_generic_wait" => {
            let req: GenericWaitRequest = parse_typed(payload, "GenericWaitRequest")?;
            let (wait_s, elapsed, window_s) = cache_settle::compute_generic_wait(&req);
            Ok(json!([wait_s, elapsed, window_s]))
        }
        "cache_settle_compute_codex_wait" => {
            let req: CodexWaitRequest = parse_typed(payload, "CodexWaitRequest")?;
            let (wait_s, reason) = cache_settle::compute_codex_wait(&req);
            Ok(json!([wait_s, reason]))
        }
        "cache_settle_observe_codex" => {
            let prev = payload.get("previous").and_then(Value::as_object);
            let input_tokens = payload.get("input_tokens").and_then(Value::as_i64);
            let cache_read = payload.get("cache_read").and_then(Value::as_i64);
            let wire_bytes = payload.get("wire_bytes").filter(|v| !v.is_null());
            let wire_region = payload.get("wire_region").filter(|v| !v.is_null());
            let wire_routing = payload.get("wire_routing").filter(|v| !v.is_null());
            let now = f64_field(payload, "now", 0.0);
            let (result, health) = cache_settle::observe_codex_cache(
                prev,
                input_tokens,
                cache_read,
                wire_bytes,
                wire_region,
                wire_routing,
                now,
            );
            Ok(json!({"result": result, "health": health}))
        }
        "cache_settle_keys_to_prune" => {
            let mut entries = BTreeMap::new();
            if let Some(obj) = payload.get("entries").and_then(Value::as_object) {
                for (k, v) in obj {
                    entries.insert(k.clone(), v.as_f64().unwrap_or(0.0));
                }
            }
            let now = f64_field(payload, "now", 0.0);
            let ttl_s = f64_field(payload, "ttl_s", cache_settle::ENTRY_TTL_S);
            let max_entries =
                i64_field(payload, "max_entries", cache_settle::MAX_ENTRIES as i64).max(0) as usize;
            Ok(json!(cache_settle::keys_to_prune(
                &entries,
                now,
                ttl_s,
                max_entries
            )))
        }

        // ── Conv Affinity (stateful) ──
        "conv_affinity_hash_key" => Ok(json!(conv_affinity::hash_key(opt_str_field(
            payload, "key_name"
        )))),
        "conv_affinity_pick_decision" => Ok(conv_affinity::build_pick_decision(
            opt_str_field(payload, "preferred_key"),
            opt_str_field(payload, "chosen_key"),
            bool_field(payload, "fell_back", false),
            opt_f64_field(payload, "cooldown_remaining_s"),
        )),
        "conv_affinity_get_preferred" => Ok(json!(state.conv_affinity.get_preferred_key(
            str_field(payload, "conv_id"),
            str_field(payload, "route_key"),
            f64_field(payload, "now", 0.0),
            f64_field(payload, "ttl_s", 1800.0),
        ))),
        "conv_affinity_record" => {
            state.conv_affinity.record_conv_key(
                str_field(payload, "conv_id"),
                str_field(payload, "key_name"),
                str_field(payload, "route_key"),
                f64_field(payload, "now", 0.0),
                f64_field(payload, "ttl_s", 1800.0),
            );
            Ok(json!(true))
        }
        "conv_affinity_clear_scope" => {
            state
                .conv_affinity
                .clear_scope(str_field(payload, "scope_id"));
            Ok(json!(true))
        }
        "conv_affinity_clear" => {
            state.conv_affinity.clear();
            Ok(json!(true))
        }
        "conv_affinity_len" => Ok(json!(state.conv_affinity.len())),
        "conv_affinity_items" => Ok(Value::Array(state.conv_affinity.items_json())),
        "conv_affinity_get_raw" => {
            let key = AffinityKey::from_json_key(payload.get("key").unwrap_or(&Value::Null));
            Ok(match key.and_then(|k| state.conv_affinity.get_raw(&k)) {
                Some((v, ts)) => json!([v, ts]),
                None => Value::Null,
            })
        }
        "conv_affinity_set_raw" => {
            let key = AffinityKey::from_json_key(payload.get("key").unwrap_or(&Value::Null))
                .ok_or_else(|| RpcError::value_error("invalid affinity key"))?;
            state.conv_affinity.set_raw(
                key,
                str_field(payload, "key_name").to_owned(),
                f64_field(payload, "ts", 0.0),
            );
            Ok(json!(true))
        }
        "conv_affinity_del_raw" => {
            let key = AffinityKey::from_json_key(payload.get("key").unwrap_or(&Value::Null))
                .ok_or_else(|| RpcError::value_error("invalid affinity key"))?;
            let existed = state.conv_affinity.remove_raw(&key).is_some();
            Ok(json!(existed))
        }

        // ── Quota Watch (stateful) ──
        "quota_watch_minute_limit" => Ok(json!(quota_watch::minute_limit(str_field(
            payload, "message"
        )))),
        "quota_watch_extract_tail" => Ok(json!(quota_watch::extract_masked_appid_tail(str_field(
            payload, "message"
        )))),
        "quota_watch_create" => {
            let handle = state.alloc_handle();
            let has_scheduler = bool_field(payload, "has_scheduler", false);
            state
                .quota_watches
                .insert(handle, QuotaWatchEngine::new(has_scheduler));
            Ok(json!({"handle": handle}))
        }
        "quota_watch_drop" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            state.quota_watches.remove(&handle);
            Ok(json!(true))
        }
        "quota_watch_observe" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let lane_ref: LaneRefInput =
                parse_typed(payload.get("lane_ref").unwrap_or(&Value::Null), "lane_ref")?;
            let now = f64_field(payload, "now", 0.0);
            let owner = payload.get("owner").and_then(Value::as_i64);
            let limit = opt_str_field(payload, "limit").map(ToOwned::to_owned);
            let queue_wait_ms = f64_field(payload, "queue_wait_ms", 0.0);
            let ttft_ms = opt_f64_field(payload, "ttft_ms");
            let retry_after_s = opt_f64_field(payload, "retry_after_s");
            let reporter = str_field(payload, "reporter");
            let window_s = f64_field(payload, "window_s", quota_watch::WINDOW_S);
            let watch = state
                .quota_watches
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_watch handle"))?;
            let out = watch.observe(
                &lane_ref,
                now,
                owner,
                limit,
                queue_wait_ms,
                ttft_ms,
                retry_after_s,
                reporter,
                window_s,
            );
            Ok(json!({
                "transitions": out.transitions,
                "arm_timers": out.arm_timers,
            }))
        }
        "quota_watch_open_appids" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let now = f64_field(payload, "now", 0.0);
            let reporter = str_field(payload, "reporter");
            let watch = state
                .quota_watches
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_watch handle"))?;
            let (appids, out) = watch.open_appids(now, reporter);
            Ok(json!({
                "appids": appids,
                "transitions": out.transitions,
                "arm_timers": out.arm_timers,
            }))
        }
        "quota_watch_settle" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let now = f64_field(payload, "now", 0.0);
            let reporter = str_field(payload, "reporter");
            let watch = state
                .quota_watches
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_watch handle"))?;
            let out = watch.settle(now, reporter);
            Ok(json!({
                "transitions": out.transitions,
                "arm_timers": out.arm_timers,
            }))
        }
        "quota_watch_on_timer" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let at = f64_field(payload, "at", 0.0);
            let now = f64_field(payload, "now", 0.0);
            let reporter = str_field(payload, "reporter");
            let watch = state
                .quota_watches
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_watch handle"))?;
            let out = watch.on_timer(at, now, reporter);
            Ok(json!({
                "transitions": out.transitions,
                "arm_timers": out.arm_timers,
            }))
        }
        "quota_watch_snapshot" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let now = f64_field(payload, "now", 0.0);
            let reporter = str_field(payload, "reporter");
            let window_s = f64_field(payload, "window_s", quota_watch::WINDOW_S);
            let watch = state
                .quota_watches
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_watch handle"))?;
            let (rows, out) = watch.snapshot(now, reporter, window_s);
            Ok(json!({
                "rows": rows,
                "transitions": out.transitions,
                "arm_timers": out.arm_timers,
            }))
        }

        // ── Slot ──
        "slot_key_stats_namespace" => Ok(json!(slot::key_stats_namespace(
            i64_field(payload, "routing_owner_user_id", 0),
            str_field(payload, "provider_id"),
        ))),
        "slot_score" => {
            let inp: SlotScoreInput = parse_typed(payload, "SlotScoreInput")?;
            let s = slot::compute_slot_score(&inp);
            Ok(if s.is_infinite() {
                Value::Null
            } else {
                json!(s)
            })
        }
        "slot_record_success" => {
            let inp: SlotSuccessInput = parse_typed(payload, "SlotSuccessInput")?;
            Ok(slot::apply_slot_success(&inp))
        }
        "slot_record_truncation" => {
            let inp: SlotTruncationInput = parse_typed(payload, "SlotTruncationInput")?;
            Ok(slot::apply_slot_truncation(&inp))
        }
        "slot_record_error" => {
            let inp: SlotErrorInput = parse_typed(payload, "SlotErrorInput")?;
            Ok(slot::apply_slot_error(&inp))
        }

        // ── Contention ──
        "contention_probe_spacing_s" => {
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            Ok(json!(contention::probe_spacing_s_with_config(
                i64_field(payload, "strikes", 1),
                &cfg,
            )))
        }
        "contention_expire" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            let now = f64_field(payload, "now", 0.0);
            let (map, opened) =
                contention::expire_gates(contention::entries_to_map(&entries), now, &cfg);
            Ok(json!({
                "opened_gates": opened,
                "entries": contention::map_to_entries(&map),
            }))
        }
        "contention_rejecting_past_window" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            let now = f64_field(payload, "now", 0.0);
            let (map, opened) =
                contention::expire_gates(contention::entries_to_map(&entries), now, &cfg);
            let past = contention::rejecting_past_window(
                &map,
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                now,
                &cfg,
            );
            Ok(json!({
                "past_window": past,
                "opened_gates": opened,
                "entries": contention::map_to_entries(&map),
            }))
        }
        "contention_note" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let mut cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            if let Some(mg) = payload.get("max_gates").and_then(Value::as_i64) {
                cfg.max_gates = mg.max(1) as usize;
            }
            Ok(contention::note_shared_contention(
                &entries,
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                bool_field(payload, "per_credential", false),
                opt_f64_field(payload, "retry_after_s"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_reserve_probe" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            Ok(contention::reserve_probe(
                &entries,
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_reserve_probe_now" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            Ok(contention::reserve_probe_now(
                &entries,
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_note_success" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            Ok(contention::note_shared_success(
                &entries,
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "admitted_at", 0.0),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_info" => {
            let entries: Vec<GateEntry> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let cfg: ContentionConfig = match payload.get("config") {
                Some(v) if !v.is_null() => parse_typed(v, "ContentionConfig")?,
                _ => ContentionConfig::default(),
            };
            Ok(contention::shared_contention_info(
                &entries,
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }

        // ── Dispatcher ──
        "dispatcher_build_logical_index" => {
            let mut groups: Vec<(String, Vec<String>)> = Vec::new();
            if let Some(arr) = payload.get("entry_groups").and_then(Value::as_array) {
                for item in arr {
                    if let Some(a) = item.as_array() {
                        if a.len() == 2 {
                            let mid = a[0].as_str().unwrap_or("").to_owned();
                            let names = a[1]
                                .as_array()
                                .map(|na| {
                                    na.iter()
                                        .filter_map(Value::as_str)
                                        .map(ToOwned::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            groups.push((mid, names));
                        }
                    }
                }
            }
            Ok(dispatcher::build_logical_index(&groups))
        }
        "dispatcher_route_logical" => {
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(json!(dispatcher::route_logical(
                str_field(payload, "model"),
                &index,
                &direct
            )))
        }
        "dispatcher_plan_benchmark" => {
            let slots: Vec<BenchmarkSlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            let data = payload.get("data").unwrap_or(&Value::Null);
            Ok(dispatcher::plan_benchmark_updates(&slots, data))
        }
        "dispatcher_is_chat_compatible" => Ok(json!(config::is_chat_compatible(&string_vec(
            payload,
            "capabilities"
        )))),
        "dispatcher_select_slot" => {
            let req: SelectSlotRequest = parse_typed(payload, "SelectSlotRequest")?;
            if let Some(handle) = payload.get("contention_handle").and_then(Value::as_u64) {
                let store = state
                    .contention_stores
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
                Ok(dispatcher::select_slot_with_store(&req, store))
            } else {
                Ok(dispatcher::select_slot(&req))
            }
        }
        "dispatcher_pick_top_n" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(json!(dispatcher::pick_top_n(
                &scope,
                i64_field(payload, "n", 2).max(0) as usize,
                str_field(payload, "capability"),
                opt_str_field(payload, "prefer_model"),
                &string_vec(payload, "exclude_models"),
                &index,
                &direct,
            )))
        }
        "dispatcher_has_capable_slots" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(json!(dispatcher::has_capable_slots(
                &scope,
                str_field(payload, "capability"),
                opt_str_field(payload, "prefer_model"),
                &string_vec(payload, "exclude_models"),
                &string_vec(payload, "exclude_keys"),
                &pair_vec(payload, "exclude_pairs"),
                &index,
                &direct,
            )))
        }
        "dispatcher_responses_state_binding" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(json!(dispatcher::responses_state_binding(
                &scope,
                &string_vec(payload, "origin_deployments"),
                opt_str_field(payload, "prefer_model"),
                &index,
                &direct,
            )))
        }
        "dispatcher_cooling_cause_summary" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let causes = dispatcher::cooling_cause_summary(
                &scope,
                str_field(payload, "capability"),
                &string_vec(payload, "exclude_models"),
                &string_vec(payload, "exclude_keys"),
                &pair_vec(payload, "exclude_pairs"),
                f64_field(payload, "now", 0.0),
            );
            let dominant = dispatcher::dominant_cooldown_cause(&causes);
            Ok(json!({"causes": causes, "dominant": dominant}))
        }
        "dispatcher_dominant_cause" => {
            let causes = string_vec(payload, "causes");
            Ok(json!(dispatcher::dominant_cooldown_cause(&causes)))
        }
        "dispatcher_provider_hold" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(dispatcher::provider_hold(
                &scope,
                str_field(payload, "capability"),
                opt_str_field(payload, "prefer_model"),
                &string_vec(payload, "exclude_models"),
                &string_vec(payload, "exclude_keys"),
                &pair_vec(payload, "exclude_pairs"),
                &index,
                &direct,
                f64_field(payload, "now", 0.0),
            ))
        }
        "dispatcher_sticky_cooldown_remaining" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(dispatcher::sticky_cooldown_remaining(
                &scope,
                str_field(payload, "sticky_affinity"),
                opt_str_field(payload, "prefer_model"),
                &string_vec(payload, "exclude_keys"),
                &pair_vec(payload, "exclude_pairs"),
                &index,
                &direct,
                f64_field(payload, "now", 0.0),
            ))
        }

        // ── Catalog Sync / Local Auto-Discovery / Local Health ──
        "catalog_stable_id" => Ok(json!(catalog_sync::stable_csync_id(
            str_field(payload, "kind"),
            &string_vec(payload, "parts")
        ))),
        "catalog_sanitize_capabilities" => Ok(json!(catalog_sync::sanitize_capabilities(
            payload.get("raw").unwrap_or(&Value::Null)
        ))),
        "catalog_normalized_state" => Ok(catalog_sync::normalized_catalog_sync_state(
            payload.get("value").unwrap_or(&Value::Null),
        )),
        "catalog_eligible_targets" => Ok(Value::Array(catalog_sync::eligible_catalog_targets(
            payload.get("document").unwrap_or(&Value::Null),
            &cidrs_field(payload, "cidrs"),
        ))),
        "catalog_known_model_ids" => {
            let ids: Vec<String> = catalog_sync::known_model_ids(
                payload.get("document").unwrap_or(&Value::Null),
                str_field(payload, "access_id"),
            )
            .into_iter()
            .collect();
            Ok(json!(ids))
        }
        "catalog_reconcile_deleted" => Ok(catalog_sync::reconcile_deleted_synced_models(
            payload.get("document").unwrap_or(&Value::Null),
            payload.get("state").unwrap_or(&Value::Null),
        )),
        "catalog_withdraw_ineligible" => Ok(catalog_sync::apply_withdraw_ineligible_synced(
            payload.get("working").unwrap_or(&Value::Null),
            str_field(payload, "access_id"),
            &string_set(payload, "model_ids"),
        )),
        "autodiscover_candidates" => Ok(Value::Array(catalog_sync::local_candidates(str_field(
            payload,
            "ollama_host",
        )))),
        "autodiscover_covered_port_keys" => Ok(json!(catalog_sync::covered_port_keys(
            &string_vec(payload, "urls")
        ))),
        "autodiscover_normalized_state" => Ok(catalog_sync::normalized_autodiscover_state(
            payload.get("value").unwrap_or(&Value::Null),
        )),
        "autodiscover_reconcile_deleted" => Ok(catalog_sync::reconcile_deleted_auto_providers(
            &string_set(payload, "provider_ids"),
            &string_set(payload, "covered"),
            payload.get("state").unwrap_or(&Value::Null),
        )),
        "health_local_targets" => Ok(Value::Array(catalog_sync::local_health_targets(
            payload.get("document").unwrap_or(&Value::Null),
            &cidrs_field(payload, "cidrs"),
        ))),

        // ── Dispatch Policy & Retry State ──
        "policy_provider_reported_network_failure" => {
            Ok(json!(dispatch_policy::provider_reported_network_failure(
                payload.get("msg").unwrap_or(&Value::Null),
                str_field(payload, "finish"),
            )))
        }
        "policy_group_by_capability" => {
            let slots = payload
                .get("slots_info")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(dispatch_policy::group_by_capability(slots))
        }
        "policy_sanitize_attempt_label" => Ok(json!(dispatch_policy::sanitize_attempt_label(
            str_field(payload, "value"),
            i64_field(payload, "limit", 160).max(0) as usize,
        ))),
        "policy_seed_ephemeral_defaults" => Ok(dispatch_policy::seed_ephemeral_defaults(
            str_field(payload, "model_id"),
            payload.get("extra_configs").and_then(Value::as_object),
        )),
        "policy_check_warm_sticky_hold" => Ok(dispatch_policy::check_warm_sticky_hold(
            f64_field(payload, "remaining_s", 0.0),
            f64_field(payload, "budget_ms", 1500.0),
            f64_field(payload, "max_ms", 8000.0),
        )),
        "policy_stream_settlement" => {
            let inp: StreamSettlementInput = parse_typed(payload, "StreamSettlementInput")?;
            Ok(dispatch_policy::compute_stream_settlement(&inp))
        }
        "policy_quota_recovery_reject" => Ok(dispatch_policy::compute_quota_recovery_reject(
            f64_field(payload, "now", 0.0),
            f64_field(payload, "seconds", 0.0),
            bool_field(payload, "billing", false),
            bool_field(payload, "subscription", false),
            opt_f64_field(payload, "previous_retry_at"),
            payload
                .get("previous_step")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            bool_field(payload, "previous_provider_named", false),
        )),
        "policy_quota_recovery_waiting" => {
            let slots: Vec<QuotaWaitingSlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            Ok(dispatch_policy::compute_quota_recovery_waiting(
                &slots,
                f64_field(payload, "now", 0.0),
            ))
        }
        "retry_account_exclusion_keys" => {
            let slot: AccountSlotRef =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let pool: Vec<AccountSlotRef> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            Ok(json!(retry_state::account_exclusion_keys(&slot, &pool)))
        }
        "retry_bad_request_route_pairs" => {
            let slot: BadRequestSlotRef =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let pool: Vec<BadRequestSlotRef> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            let bound = pair_vec(payload, "state_bound_pairs");
            Ok(json!(retry_state::bad_request_route_pairs(
                &slot, &pool, &bound
            )))
        }
        "retry_evaluate_permission_pair" => {
            let pool: Vec<PermissionSlotRef> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            Ok(retry_state::evaluate_permission_pair(
                str_field(payload, "key_name"),
                str_field(payload, "model"),
                &pair_vec(payload, "existing_durable_pairs"),
                &pool,
                str_field(payload, "capability"),
            ))
        }
        "retry_unrepresentable_route_pairs" => {
            let slot: RouteSlotRef =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let pool: Vec<RouteSlotRef> =
                parse_typed(payload.get("pool").unwrap_or(&json!([])), "pool")?;
            Ok(json!(retry_state::unrepresentable_route_pairs(
                &slot, &pool
            )))
        }
        "retry_minute_limit_elapsed" => Ok(json!(retry_state::minute_limit_window_elapsed(
            f64_field(payload, "since", 0.0),
            f64_field(payload, "now", 0.0),
            f64_field(payload, "window_s", quota_watch::WINDOW_S),
        ))),

        // ── Failure Policy (`src/failure_policy.rs`) ──
        "policy_billing_stop_evidence" => {
            let inp: BillingStopEvidenceInput = parse_typed(payload, "BillingStopEvidenceInput")?;
            Ok(failure_policy::billing_stop_evidence(&inp))
        }
        "policy_plan_failure" => {
            let req: FailurePlanRequest = parse_typed(payload, "FailurePlanRequest")?;
            Ok(failure_policy::plan_failure(&req))
        }

        // ── Dispatch Loop & Budget (`src/dispatch_loop.rs`) ──
        "policy_plan_loop_top" => {
            let inp: LoopTopPlanInput = parse_typed(payload, "LoopTopPlanInput")?;
            Ok(dispatch_loop::policy_plan_loop_top(&inp))
        }
        "policy_plan_empty_pick" => {
            let inp: EmptyPickPlanInput = parse_typed(payload, "EmptyPickPlanInput")?;
            Ok(dispatch_loop::policy_plan_empty_pick(&inp))
        }
        "policy_filter_stream_only_models" => {
            let initial = string_vec(payload, "initial_exclude_models");
            let slots: Vec<StreamOnlySlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            Ok(dispatch_loop::policy_filter_stream_only_models(
                &initial, &slots,
            ))
        }
        "policy_build_dispatch_metadata" => {
            let inp: DispatchMetadataInput = parse_typed(payload, "DispatchMetadataInput")?;
            Ok(dispatch_loop::policy_build_dispatch_metadata(&inp))
        }
        "policy_plan_body_adaptation" => {
            let inp: BodyAdaptationPlanInput = parse_typed(payload, "BodyAdaptationPlanInput")?;
            Ok(dispatch_loop::policy_plan_body_adaptation(&inp))
        }
        "policy_race_error_action" => {
            let inp: RaceErrorActionInput = parse_typed(payload, "RaceErrorActionInput")?;
            Ok(dispatch_loop::policy_race_error_action(&inp))
        }
        "budget_plan_exhaustion" => {
            let inp: ExhaustionPlanInput = parse_typed(payload, "ExhaustionPlanInput")?;
            Ok(dispatch_loop::budget_plan_exhaustion(&inp))
        }
        "budget_plan_saturation" => {
            let inp: SaturationPlanInput = parse_typed(payload, "SaturationPlanInput")?;
            Ok(dispatch_loop::budget_plan_saturation(&inp))
        }

        // ── Quota Recovery Store (stateful, `src/quota_recovery.rs`) ──
        "quota_recovery_create" => {
            let handle = state.alloc_handle();
            state
                .quota_recoveries
                .insert(handle, QuotaRecoveryStore::new());
            Ok(json!({"handle": handle}))
        }
        "quota_recovery_drop" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            state.quota_recoveries.remove(&handle);
            Ok(json!(true))
        }
        "quota_recovery_blocks" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let qr = state
                .quota_recoveries
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(json!(qr.blocks(&slot)))
        }
        "quota_recovery_reject" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let billing = bool_field(payload, "billing", false);
            let account_wide = bool_field(payload, "account_wide", false);
            let subscription = bool_field(payload, "subscription", false);
            let seconds = f64_field(payload, "seconds", 0.0);
            let now = f64_field(payload, "now", 0.0);
            let ttl = f64_field(payload, "health_cache_ttl_s", 300.0);
            let receipt = opt_str_field(payload, "receipt").map(ToOwned::to_owned);
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.reject(
                &slot,
                billing,
                account_wide,
                subscription,
                seconds,
                now,
                ttl,
                receipt,
            ))
        }
        "quota_recovery_recorded" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let receipt = str_field(payload, "receipt");
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.recorded(&slot, receipt))
        }
        "quota_recovery_reconcile" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let stops: Vec<ReconcileStopInput> =
                parse_typed(payload.get("stops").unwrap_or(&json!([])), "stops")?;
            let now = f64_field(payload, "now", 0.0);
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.reconcile(&slot, &stops, now))
        }
        "quota_recovery_check_reserve" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let stops: Vec<ReconcileStopInput> =
                parse_typed(payload.get("stops").unwrap_or(&json!([])), "stops")?;
            let now = f64_field(payload, "now", 0.0);
            let cooldown_until = f64_field(payload, "cooldown_until", 0.0);
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.check_reserve(&slot, &stops, now, cooldown_until))
        }
        "quota_recovery_commit_probe" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let hold_ids = u64_vec(payload, "hold_ids");
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.commit_probe(&slot, &hold_ids))
        }
        "quota_recovery_still_owns" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot: QuotaSlotIdentity =
                parse_typed(payload.get("slot").unwrap_or(&Value::Null), "slot")?;
            let hold_ids = u64_vec(payload, "hold_ids");
            let qr = state
                .quota_recoveries
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(json!(qr.still_owns(&slot, &hold_ids)))
        }
        "quota_recovery_waiting" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let candidates: Vec<WaitingCandidateInput> = parse_typed(
                payload.get("candidates").unwrap_or(&json!([])),
                "candidates",
            )?;
            let now = f64_field(payload, "now", 0.0);
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.waiting(&candidates, now))
        }
        "quota_recovery_settle" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let hold_ids = u64_vec(payload, "hold_ids");
            let served = bool_field(payload, "served", false);
            let now = f64_field(payload, "now", 0.0);
            let qr = state
                .quota_recoveries
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_recovery handle"))?;
            Ok(qr.settle(&hold_ids, served, now))
        }

        // ── Slot Pool Index (stateful, `src/slot_pool.rs`) ──
        "slot_pool_create" => {
            let handle = state.alloc_handle();
            state.slot_pools.insert(handle, SlotPoolIndex::new());
            Ok(json!({"handle": handle}))
        }
        "slot_pool_drop" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            state.slot_pools.remove(&handle);
            Ok(json!(true))
        }
        "slot_pool_replace" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let entries: Vec<SlotPoolEntryInput> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let pool = state
                .slot_pools
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            pool.replace(&entries);
            Ok(json!(true))
        }
        "slot_pool_publish" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let entries: Vec<SlotPoolEntryInput> =
                parse_typed(payload.get("entries").unwrap_or(&json!([])), "entries")?;
            let pool = state
                .slot_pools
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            pool.publish(&entries);
            Ok(json!(true))
        }
        "slot_pool_withdraw" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let slot_ids = u64_vec(payload, "slot_ids");
            let pool = state
                .slot_pools
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            Ok(json!(pool.withdraw(&slot_ids)))
        }
        "slot_pool_scope" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let pin = opt_str_field(payload, "pin");
            let pool = state
                .slot_pools
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            Ok(json!(pool.scope(pin)))
        }
        "slot_pool_by_provider" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let pid = str_field(payload, "provider_id");
            let pool = state
                .slot_pools
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            Ok(json!(pool.by_provider(pid)))
        }
        "slot_pool_key_names" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let ns = str_field(payload, "namespace");
            let pool = state
                .slot_pools
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            Ok(json!(pool.key_names(ns)))
        }
        "slot_pool_ordered_ids" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let pool = state
                .slot_pools
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            Ok(json!(pool.ordered_ids()))
        }
        "slot_pool_len" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let pool = state
                .slot_pools
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown slot_pool handle"))?;
            Ok(json!(pool.len()))
        }

        // ── Context Policy (`src/context_policy.rs`) ──
        "context_validate_native_scope" => {
            let inp: ValidateNativeScopeInput = parse_typed(payload, "ValidateNativeScopeInput")?;
            context_policy::validate_native_scope(&inp).map_err(RpcError::value_error)
        }
        "context_resolve_native_profile" => {
            let inp: ResolveNativeProfileInput = parse_typed(payload, "ResolveNativeProfileInput")?;
            Ok(context_policy::resolve_native_profile(&inp))
        }
        "context_resolve_native_locality" => {
            let inp: ResolveNativeLocalityInput =
                parse_typed(payload, "ResolveNativeLocalityInput")?;
            let cidrs = cidrs_field(payload, "cidrs");
            Ok(context_policy::resolve_native_locality(&inp, &cidrs))
        }
        "context_verify_issued_group_evidence" => {
            let inp: VerifyIssuedGroupInput = parse_typed(payload, "VerifyIssuedGroupInput")?;
            Ok(context_policy::verify_issued_group_evidence(&inp))
        }
        "context_verify_legacy_compaction_evidence" => {
            let inp: VerifyLegacyCompactionInput =
                parse_typed(payload, "VerifyLegacyCompactionInput")?;
            Ok(context_policy::verify_legacy_compaction_evidence(&inp))
        }
        "context_pinned_profile" => {
            let inp: PinnedProfileInput = parse_typed(payload, "PinnedProfileInput")?;
            Ok(context_policy::pinned_context_profile(&inp))
        }
        "context_task_local_inference" => {
            let inp: TaskLocalInferenceInput = parse_typed(payload, "TaskLocalInferenceInput")?;
            let cidrs = cidrs_field(payload, "cidrs");
            Ok(context_policy::task_local_inference(&inp, &cidrs))
        }

        // ── Ephemeral Slots (`src/ephemeral.rs`) ──
        "ephemeral_plan_slot_spec" => {
            let inp: EphemeralSlotSpecInput = parse_typed(payload, "EphemeralSlotSpecInput")?;
            let cidrs = cidrs_field(payload, "cidrs");
            ephemeral::ephemeral_plan_slot_spec(&inp, &cidrs).map_err(RpcError::value_error)
        }
        "ephemeral_plan_probe_target" => {
            let cidrs = cidrs_field(payload, "cidrs");
            ephemeral::ephemeral_plan_probe_target(
                str_field(payload, "base_url"),
                &cidrs,
                bool_field(payload, "preflight_enabled", true),
                bool_field(payload, "benchmark_mode", false),
            )
            .map_err(RpcError::value_error)
        }
        "ephemeral_summarize_groups" => {
            let handles: Vec<EphemeralGroupHandleInput> =
                parse_typed(payload.get("handles").unwrap_or(&json!([])), "handles")?;
            Ok(ephemeral::ephemeral_summarize_groups(
                str_field(payload, "mode"),
                &handles,
                f64_field(payload, "now", 0.0),
            ))
        }

        // ── Stateful Contention Store & Planners (`src/contention.rs`) ──
        "contention_store_create" => {
            let handle = state.alloc_handle();
            state
                .contention_stores
                .insert(handle, ContentionStore::new());
            Ok(json!({"handle": handle}))
        }
        "contention_store_drop" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            state.contention_stores.remove(&handle);
            Ok(json!(true))
        }
        "contention_store_clear" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            let opened = store.clear();
            Ok(json!({"opened_gates": opened}))
        }
        "contention_store_get" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let gate = parse_gate_key(payload.get("gate").unwrap_or(&Value::Null))?;
            let store = state
                .contention_stores
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(match store.get(&gate) {
                Some(st) => json!(st),
                None => Value::Null,
            })
        }
        "contention_store_set" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let gate = parse_gate_key(payload.get("gate").unwrap_or(&Value::Null))?;
            let st: GateState = parse_typed(payload.get("state").unwrap_or(&Value::Null), "state")?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            store.set(gate, st);
            Ok(json!(true))
        }
        "contention_store_del" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let gate = parse_gate_key(payload.get("gate").unwrap_or(&Value::Null))?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(json!(store.del(&gate)))
        }
        "contention_store_len" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let store = state
                .contention_stores
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(json!(store.len()))
        }
        "contention_store_keys" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let store = state
                .contention_stores
                .get(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(json!(store.keys()))
        }
        "contention_store_expire" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let now = f64_field(payload, "now", 0.0);
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            let opened = store.expire(now, &cfg);
            Ok(json!({"opened_gates": opened}))
        }
        "contention_store_rejecting_past_window" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(store.rejecting_past_window(
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_store_note" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(store.note(
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                bool_field(payload, "per_credential", false),
                opt_f64_field(payload, "retry_after_s"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_store_reserve_probe" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(store.reserve_probe(
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_store_reserve_probe_now" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(store.reserve_probe_now(
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_store_note_success" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(store.note_success(
                str_field(payload, "provider"),
                str_field(payload, "credential"),
                str_field(payload, "model"),
                f64_field(payload, "admitted_at", 0.0),
                f64_field(payload, "now", 0.0),
                &cfg,
            ))
        }
        "contention_store_info" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let cfg = parse_contention_config(payload)?;
            let store = state
                .contention_stores
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown contention_store handle"))?;
            Ok(store.info(f64_field(payload, "now", 0.0), &cfg))
        }
        "contention_validate_decision" => contention::validate_decision(
            str_field(payload, "mode"),
            opt_f64_field(payload, "delay_s"),
            bool_field(payload, "admitted", false),
            opt_f64_field(payload, "wait_s"),
        )
        .map_err(RpcError::value_error),
        "contention_plan_provider_hold" => Ok(contention::plan_provider_hold(
            f64_field(payload, "now", 0.0),
            f64_field(payload, "state_provider_retry_at", 0.0),
            payload
                .get("state_provider_wait_cause")
                .and_then(Value::as_object),
            payload.get("dispatcher_hold"),
            bool_field(payload, "announce", true),
        )),
        "contention_plan_quota_wait_scope" => Ok(contention::plan_quota_wait_scope(
            f64_field(payload, "sleep_seconds", 0.0),
            opt_f64_field(payload, "reset_at"),
            f64_field(payload, "now", 0.0),
            str_field(payload, "model"),
            str_field(payload, "provider"),
            str_field(payload, "reason"),
            str_field(payload, "action"),
            bool_field(payload, "provider_named", false),
            payload.get("previous_announced").filter(|v| !v.is_null()),
        )),
        "contention_plan_paced_refusal" => Ok(contention::plan_paced_refusal(
            str_field(payload, "error_message"),
            bool_field(payload, "is_subscription_quota", false),
            bool_field(payload, "is_subscription_quota_text", false),
        )),

        // ── Extended Dispatcher Ops (`src/dispatcher.rs`) ──
        "dispatcher_route_admission" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(dispatcher::route_admission(
                &scope,
                str_field(payload, "prefer_model"),
                str_field(payload, "capability"),
                &index,
                &direct,
                f64_field(payload, "now", 0.0),
                bool_field(payload, "picked_available", false),
            ))
        }
        "dispatcher_pick_key_for_model" => {
            let scope: Vec<CandidateSlotView> =
                parse_typed(payload.get("scope").unwrap_or(&json!([])), "scope")?;
            Ok(json!(dispatcher::pick_key_for_model(
                &scope,
                str_field(payload, "model"),
            )))
        }
        "dispatcher_summarize_slots" => {
            let slots: Vec<SummarizeSlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            Ok(json!(dispatcher::summarize_slots(
                &slots,
                opt_str_field(payload, "capability"),
            )))
        }
        "dispatcher_format_slots_info" => {
            let slots: Vec<SlotInfoInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            Ok(Value::Array(dispatcher::format_slots_info(&slots)))
        }
        "dispatcher_resource_snapshot" => {
            let slots: Vec<ResourceSlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            let now_mono = f64_field(payload, "now_monotonic", 0.0);
            let pressure_from_store =
                match payload.get("contention_handle").and_then(Value::as_u64) {
                    Some(handle) => {
                        let store = state.contention_stores.get(&handle).ok_or_else(|| {
                            RpcError::value_error("unknown contention_store handle")
                        })?;
                        Some(store.has_recent_pressure(now_mono, 15.0))
                    }
                    None => None,
                };
            let strike_times: Vec<f64> = payload
                .get("last_strike_times")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            Ok(dispatcher::resource_snapshot(
                &slots,
                now_mono,
                pressure_from_store,
                &strike_times,
            ))
        }
        "dispatcher_filter_quota_holds" => {
            let slots: Vec<QuotaHoldSlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            Ok(dispatcher::filter_quota_holds(
                &slots,
                payload.get("owner_user_id").and_then(Value::as_i64),
                f64_field(payload, "now", 0.0),
            ))
        }
        "dispatcher_loaded_model_match" => {
            let scope_slots: Vec<LoadedModelSlotInput> = parse_typed(
                payload.get("scope_slots").unwrap_or(&json!([])),
                "scope_slots",
            )?;
            let index: BTreeMap<String, String> = parse_typed(
                payload.get("logical_index").unwrap_or(&json!({})),
                "logical_index",
            )?;
            let direct = string_set(payload, "direct_models");
            Ok(json!(dispatcher::loaded_model_match(
                bool_field(payload, "initialized", false),
                str_field(payload, "model"),
                &scope_slots,
                &index,
                &direct,
            )))
        }
        "dispatcher_build_slot_spec" => {
            let inp: BuildSlotSpecInput = parse_typed(payload, "BuildSlotSpecInput")?;
            Ok(dispatcher::build_slot_spec(&inp))
        }
        "dispatcher_quota_wait_repick" => {
            let slots: Vec<QuotaWaitRepickSlotInput> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            Ok(dispatcher::quota_wait_repick(
                &slots,
                f64_field(payload, "wait_seconds", 0.0),
                f64_field(payload, "now", 0.0),
            ))
        }

        // ── Stateful Cache Settle Store (`src/cache_settle.rs`) ──
        "cache_settle_plan_before_send" => {
            let inp: PlanBeforeSendInput = parse_typed(payload, "PlanBeforeSendInput")?;
            Ok(state.cache_settle.plan_before_send(&inp))
        }
        "cache_settle_record_end" => {
            if str_field(payload, "kind") == "codex_send" {
                state.cache_settle.record_codex_send(
                    str_field(payload, "conv_id"),
                    f64_field(payload, "now", 0.0),
                );
            } else {
                state.cache_settle.record_end(
                    str_field(payload, "conv_id"),
                    f64_field(payload, "now", 0.0),
                    bool_field(payload, "cold_write", false),
                    str_field(payload, "cache_profile"),
                    payload.get("pending_write").and_then(Value::as_bool),
                    bool_field(payload, "enabled", true),
                );
            }
            Ok(json!(true))
        }
        "cache_settle_observe_codex_store" => Ok(state.cache_settle.observe_codex_store(
            str_field(payload, "conv_id"),
            payload.get("input_tokens").and_then(Value::as_i64),
            payload.get("cache_read").and_then(Value::as_i64),
            payload.get("wire_bytes").filter(|v| !v.is_null()),
            payload.get("wire_region").filter(|v| !v.is_null()),
            payload.get("wire_routing").filter(|v| !v.is_null()),
            f64_field(payload, "now", 0.0),
        )),
        "cache_settle_reset" => {
            state.cache_settle.reset();
            Ok(json!(true))
        }
        "cache_settle_health_get" => Ok(
            match state.cache_settle.health_get(str_field(payload, "conv_id")) {
                Some(m) => Value::Object(m.clone()),
                None => Value::Null,
            },
        ),
        "cache_settle_health_set" => {
            let val = payload
                .get("value")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| {
                    RpcError::value_error("cache_settle_health_set requires object value")
                })?;
            state
                .cache_settle
                .health_set(str_field(payload, "conv_id").to_owned(), val);
            Ok(json!(true))
        }
        "cache_settle_health_del" => Ok(json!(state
            .cache_settle
            .health_del(str_field(payload, "conv_id")))),
        "cache_settle_health_keys" => Ok(json!(state.cache_settle.health_keys())),
        "cache_settle_health_clear" => {
            state.cache_settle.health_clear();
            Ok(json!(true))
        }

        // ── Extended Catalog Sync / Auto-Discover / Local Health (`src/catalog_sync.rs`) ──
        "catalog_build_synced_entries" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(catalog_sync::build_synced_entries(
                str_field(payload, "access_id"),
                str_field(payload, "connection_id"),
                &string_set(payload, "known_ids"),
                i64_field(payload, "priority_base", 0),
                rows,
            ))
        }
        "catalog_plan_display_name_adoptions" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(catalog_sync::plan_display_name_adoptions(
                str_field(payload, "access_id"),
                models,
                payload.get("working").unwrap_or(&Value::Null),
            ))
        }
        "catalog_partition_listed_models" => {
            let raw = payload
                .get("raw_models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(catalog_sync::partition_listed_models(
                raw,
                &string_set(payload, "eligible_ids"),
                i64_field(payload, "max_catalog_models", 200).max(0) as usize,
            ))
        }
        "catalog_select_new_models" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let max_add = payload
                .get("max_additions")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            Ok(catalog_sync::select_new_models(
                models,
                &string_set(payload, "known_ids"),
                &string_set(payload, "dismissed_ids"),
                max_add,
            ))
        }
        "catalog_apply_state_update" => Ok(catalog_sync::apply_state_update(
            payload.get("state").unwrap_or(&Value::Null),
            str_field(payload, "access_id"),
            &string_vec(payload, "withdrawn_ids"),
            &string_vec(payload, "added_ids"),
            bool_field(payload, "clear_dismissed_on_add", false),
        )),
        "catalog_plan_import_targets" => Ok(catalog_sync::plan_import_targets(
            payload.get("document").unwrap_or(&Value::Null),
            str_field(payload, "provider_id"),
            &cidrs_field(payload, "cidrs"),
        )),
        "catalog_poll_step" => Ok(catalog_sync::catalog_poll_step(
            bool_field(payload, "disabled", false),
            bool_field(payload, "runtime_enabled", true),
            f64_field(payload, "clock_now", 0.0),
            opt_f64_field(payload, "next_sync_at"),
            bool_field(payload, "force_sync", false),
            f64_field(payload, "boot_delay", 600.0),
            f64_field(payload, "sync_interval", 21600.0),
        )),
        "autodiscover_plan_poll" => Ok(catalog_sync::autodiscover_plan_poll(
            bool_field(payload, "disabled", false),
            bool_field(payload, "runtime_enabled", true),
            f64_field(payload, "clock_now", 0.0),
            opt_f64_field(payload, "next_sweep_at"),
            bool_field(payload, "force_full_probe", false),
            f64_field(payload, "boot_delay", 5.0),
            f64_field(payload, "sweep_interval", 120.0),
        )),
        "autodiscover_record_poll_result" => Ok(catalog_sync::autodiscover_record_poll_result(
            bool_field(payload, "authority_loaded", false),
            bool_field(payload, "generation_matches", true),
            f64_field(payload, "clock_now", 0.0),
            opt_f64_field(payload, "next_sweep_at"),
            &string_set(payload, "open_keys"),
            &string_set(payload, "probed_keys"),
            &string_set(payload, "added_keys"),
            &string_set(payload, "empty_keys"),
            &string_set(payload, "previous_empty"),
            &f64_map(payload, "probe_due_at"),
            &f64_map(payload, "next_probe_delay"),
            f64_field(payload, "sweep_interval", 120.0),
            f64_field(payload, "max_probe_interval", 900.0),
        )),
        "autodiscover_plan_candidates" => {
            Ok(Value::Array(catalog_sync::autodiscover_plan_candidates(
                str_field(payload, "ollama_host"),
                &string_set(payload, "covered"),
                &string_set(payload, "dismissed"),
                bool_field(payload, "force_full", false),
                &string_set(payload, "previous_open"),
                &f64_map(payload, "probe_due_at"),
                f64_field(payload, "clock_now", 0.0),
            )))
        }
        "health_local_ephemeral_endpoints" => {
            let slots = payload
                .get("slots")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(
                catalog_sync::health_local_ephemeral_endpoints(
                    slots,
                    &cidrs_field(payload, "cidrs"),
                ),
            ))
        }
        "health_local_parse_models_response" => {
            Ok(catalog_sync::health_local_parse_models_response(
                bool_field(payload, "status_ok", false),
                i64_field(payload, "status_code", 0),
                payload.get("body_json").filter(|v| !v.is_null()),
                opt_str_field(payload, "json_error"),
                str_field(payload, "effective_url"),
            ))
        }
        "health_local_evaluate_check" => Ok(catalog_sync::health_local_evaluate_check(
            str_field(payload, "provider_id"),
            str_field(payload, "endpoint"),
            i64_field(payload, "endpoints_count", 1).max(0) as usize,
            &string_set(payload, "configured_model_ids"),
            bool_field(payload, "check_ok", false),
            str_field(payload, "check_status"),
            str_field(payload, "effective_url"),
            &string_set(payload, "served_models"),
            i64_field(payload, "previous_streak", 0),
            i64_field(payload, "resync_every", 10),
        )),

        // ── Extended Retry State (`src/retry_state.rs`) ──
        "retry_state_step_reset" => {
            let inp: StepResetInput = parse_typed(payload, "StepResetInput")?;
            Ok(retry_state::step_reset(&inp))
        }
        "retry_state_effective_exclusions" => {
            let inp: EffectiveExclusionsInput = parse_typed(payload, "EffectiveExclusionsInput")?;
            Ok(retry_state::effective_exclusions(&inp))
        }
        "retry_state_note_429" => Ok(retry_state::note_429(
            i64_field(payload, "count_429", 0),
            bool_field(payload, "is_gateway", false),
            bool_field(payload, "quota_hold", false),
            opt_f64_field(payload, "gateway_streak_start"),
            opt_f64_field(payload, "saturation_start"),
            f64_field(payload, "now_monotonic", 0.0),
        )),
        "retry_state_note_generic" => Ok(retry_state::note_generic(
            str_field(payload, "key_name"),
            str_field(payload, "model"),
            bool_field(payload, "is_timeout", false),
            bool_field(payload, "strict_model", false),
            bool_field(payload, "is_chat", false),
            i64_field(payload, "hard_attempts", 0),
        )),
        "retry_state_wait_status" => Ok(retry_state::wait_status(
            f64_field(payload, "started_at", 0.0),
            f64_field(payload, "now_monotonic", 0.0),
            str_field(payload, "cooldown_cause"),
            f64_field(payload, "provider_wait_until", 0.0),
            f64_field(payload, "provider_retry_at", 0.0),
            str_field(payload, "provider_wait_action"),
        )),
        "retry_state_relax_avoid" => Ok(retry_state::relax_avoid(
            &pair_vec(payload, "initial_avoid"),
            &pair_vec(payload, "exclude_pairs"),
        )),

        // ── Extended Slot (`src/slot.rs`) ──
        "slot_normalize_init" => {
            let inp: SlotNormalizeInitInput = parse_typed(payload, "SlotNormalizeInitInput")?;
            slot::normalize_init(&inp).map_err(RpcError::value_error)
        }
        "slot_metrics_snapshot" => {
            let rpm_window: Vec<f64> = payload
                .get("rpm_window")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            let window_5h: Vec<f64> = payload
                .get("window_5h")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            Ok(slot::metrics_snapshot(
                f64_field(payload, "now", 0.0),
                &rpm_window,
                &window_5h,
                f64_field(payload, "rpm_limit", 60.0),
                i64_field(payload, "total_requests", 0),
                i64_field(payload, "total_errors", 0),
            ))
        }

        // ── Extended Outage & Hygiene (`src/outage.rs`) ──
        "outage_credential_health_targets" => {
            let slots: Vec<CredentialSlotInfo> =
                parse_typed(payload.get("slots").unwrap_or(&json!([])), "slots")?;
            let owner = payload.get("owner").and_then(Value::as_i64);
            Ok(Value::Array(outage::credential_health_targets(
                &slots, owner,
            )))
        }
        "outage_hold_step" => {
            let inp: OutageHoldStepInput = parse_typed(payload, "OutageHoldStepInput")?;
            Ok(outage::outage_hold_step(&inp))
        }
        "hygiene_plan_premature_close" => Ok(outage::hygiene_plan_premature_close(
            bool_field(payload, "has_usage_dict", true),
            str_field(payload, "stream_state"),
            str_field(payload, "usage_stream_state"),
            bool_field(payload, "missing_done", false),
            payload.get("elapsed_ms").unwrap_or(&json!(0)),
            payload.get("chunks_received").unwrap_or(&json!(0)),
            str_field(payload, "trace_id"),
        )),

        // ── Extended Discovery (`src/discovery.rs`) ──
        "discovery_parse_http_page" => Ok(discovery::parse_http_page(
            str_field(payload, "models_url"),
            bool_field(payload, "status_ok", false),
            i64_field(payload, "status_code", 0),
            str_field(payload, "text_preview"),
            payload.get("body_json").filter(|v| !v.is_null()),
            opt_str_field(payload, "json_error"),
            bool_field(payload, "quiet_not_found", false),
        )),
        "discovery_plan_next_page" => Ok(discovery::plan_next_page(
            str_field(payload, "protocol"),
            str_field(payload, "models_url"),
            bool_field(payload, "has_more", false),
            payload.get("last_id").unwrap_or(&Value::Null),
            &string_vec(payload, "seen_cursors"),
            i64_field(payload, "accumulated_count", 0).max(0) as usize,
            i64_field(payload, "page_index", 0).max(0) as usize,
        )),
        "discovery_finalize_models" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(discovery::finalize_models(
                models,
                &string_vec(payload, "kind_order"),
                &string_vec(payload, "model_kinds"),
            ))
        }
        "discovery_balance_plan" => Ok(discovery::balance_plan(
            str_field(payload, "base_url"),
            str_field(payload, "api_key"),
        )),
        "discovery_build_probe_result" => {
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(discovery::build_probe_result(
                str_field(payload, "base_url"),
                str_field(payload, "effective_base"),
                str_field(payload, "brand"),
                str_field(payload, "name"),
                bool_field(payload, "is_local", false),
                bool_field(payload, "force_local", false),
                models,
                str_field(payload, "balance_url"),
            ))
        }

        // ── Extended Small Modules ──
        "policy_attempt_start" => Ok(dispatch_policy::policy_attempt_start(
            i64_field(payload, "ordinal", 0),
            str_field(payload, "span_id"),
            str_field(payload, "model"),
            str_field(payload, "provider_id"),
            str_field(payload, "routing_provider_id"),
            str_field(payload, "key_hint"),
        )),
        "policy_attempt_complete" => {
            let fields = payload
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(dispatch_policy::policy_attempt_complete(
                &fields,
                i64_field(payload, "duration_ms", 0),
                bool_field(payload, "has_error", false),
                str_field(payload, "error_type_name"),
                str_field(payload, "envelope_kind"),
                payload.get("status_code").and_then(Value::as_i64),
                bool_field(payload, "is_verified_complete", false),
                str_field(payload, "finish_reason"),
                str_field(payload, "stream_state"),
            ))
        }
        "model_policy_validate_dialect_key" => Ok(model_policy::validate_dialect_key(
            payload.get("key").unwrap_or(&Value::Null),
            &string_vec(payload, "existing_keys"),
            bool_field(payload, "replace", false),
        )),
        "retry_i18n_constants" => Ok(retry_i18n::constants_json()),
        "quota_watch_observe_event" => {
            let handle = i64_field(payload, "handle", 0) as u64;
            let watch = state
                .quota_watches
                .get_mut(&handle)
                .ok_or_else(|| RpcError::value_error("unknown quota_watch handle"))?;
            Ok(watch.observe_event(
                str_field(payload, "event_kind"),
                str_field(payload, "provider_id"),
                str_field(payload, "credential"),
                str_field(payload, "api_key_or_tail"),
                str_field(payload, "model"),
                str_field(payload, "message"),
                payload.get("owner").and_then(Value::as_i64),
                f64_field(payload, "queue_wait_ms", 0.0),
                opt_f64_field(payload, "ttft_ms"),
                opt_f64_field(payload, "retry_after_s"),
                f64_field(payload, "now", 0.0),
                str_field(payload, "reporter"),
                f64_field(payload, "window_s", quota_watch::WINDOW_S),
            ))
        }

        _ => Err(RpcError::value_error(format!("unknown operation: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_version_and_core_ops_roundtrip() {
        let mut st = RpcState::new();
        let ver = dispatch_op(&mut st, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], json!("tofu-llm-dispatch"));

        let norm = dispatch_op(
            &mut st,
            "url_normalize_base",
            &json!({"url": "http://10.0.0.5:8080/v1/chat/completions"}),
        )
        .unwrap();
        assert_eq!(norm, json!("http://10.0.0.5:8080/v1"));

        let b = dispatch_op(&mut st, "retry_budget_create", &json!({})).unwrap();
        let h = b["handle"].as_u64().unwrap();
        assert_eq!(
            dispatch_op(
                &mut st,
                "retry_budget_should_emit",
                &json!({"handle": h, "signature": "a"})
            )
            .unwrap(),
            json!(true)
        );
        dispatch_op(&mut st, "retry_budget_drop", &json!({"handle": h})).unwrap();
    }

    #[test]
    fn rpc_stateful_contention_store_and_dispatcher_select_with_handle() {
        let mut st = RpcState::new();
        let h = dispatch_op(&mut st, "contention_store_create", &json!({})).unwrap()["handle"]
            .as_u64()
            .unwrap();
        assert_eq!(
            dispatch_op(&mut st, "contention_store_len", &json!({"handle": h})).unwrap(),
            json!(0)
        );
        let noted = dispatch_op(
            &mut st,
            "contention_store_note",
            &json!({
                "handle": h,
                "provider": "p1",
                "credential": "c1",
                "model": "m1",
                "per_credential": true,
                "now": 100.0
            }),
        )
        .unwrap();
        assert_eq!(noted["strikes"], json!(1));
        assert_eq!(
            dispatch_op(&mut st, "contention_store_len", &json!({"handle": h})).unwrap(),
            json!(1)
        );
        let keys = dispatch_op(&mut st, "contention_store_keys", &json!({"handle": h})).unwrap();
        assert_eq!(keys, json!([["p1", "c1", "m1"]]));

        let got = dispatch_op(
            &mut st,
            "contention_store_get",
            &json!({"handle": h, "gate": ["p1", "c1", "m1"]}),
        )
        .unwrap();
        assert_eq!(got["strikes"], json!(1));

        // dispatcher_select_slot using contention_handle prefers non-contended slot
        let sel = dispatch_op(
            &mut st,
            "dispatcher_select_slot",
            &json!({
                "contention_handle": h,
                "capability": "text",
                "selection_now": 100.1,
                "scope": [
                    {
                        "index": 0, "key_name": "c1", "model": "m1", "logical_model": "m1",
                        "provider_id": "p1", "quota_lane": ["p1", "c1", "m1"],
                        "affinity_key": "c1", "capabilities": ["text"],
                        "is_available": true, "quota_blocked": false, "key_admitted": true,
                        "score": 100.0
                    },
                    {
                        "index": 1, "key_name": "c2", "model": "m1", "logical_model": "m1",
                        "provider_id": "p1", "quota_lane": ["p1", "c2", "m1"],
                        "affinity_key": "c2", "capabilities": ["text"],
                        "is_available": true, "quota_blocked": false, "key_admitted": true,
                        "score": 500.0
                    }
                ]
            }),
        )
        .unwrap();
        assert_eq!(sel["chosen_index"], json!(1));

        // resource_snapshot reads recent pressure from contention_handle
        let snap = dispatch_op(
            &mut st,
            "dispatcher_resource_snapshot",
            &json!({
                "contention_handle": h,
                "now_monotonic": 105.0,
                "slots": [{"inflight": 2, "total_requests": 10, "total_errors": 1}]
            }),
        )
        .unwrap();
        assert_eq!(snap["pressure"], json!(true));
        assert_eq!(snap["used"], json!(2));
        assert_eq!(snap["completed"], json!(8));

        // reserve_probe, reserve_probe_now, note_success, info, set, del, clear, drop
        let rp = dispatch_op(
            &mut st,
            "contention_store_reserve_probe",
            &json!({"handle": h, "provider": "p1", "credential": "c1", "model": "m1", "now": 100.1}),
        )
        .unwrap();
        assert_eq!(rp["admitted"], json!(true));

        let rpn = dispatch_op(
            &mut st,
            "contention_store_reserve_probe_now",
            &json!({"handle": h, "provider": "p1", "credential": "c1", "model": "m1", "now": 100.2}),
        )
        .unwrap();
        assert_eq!(rpn["admitted"], json!(false));

        let info = dispatch_op(
            &mut st,
            "contention_store_info",
            &json!({"handle": h, "now": 100.2}),
        )
        .unwrap();
        assert_eq!(info["rows"].as_array().unwrap().len(), 1);

        let succ = dispatch_op(
            &mut st,
            "contention_store_note_success",
            &json!({
                "handle": h, "provider": "p1", "credential": "c1", "model": "m1",
                "admitted_at": 100.5, "now": 101.0
            }),
        )
        .unwrap();
        assert_eq!(succ["any_opened"], json!(true));

        dispatch_op(
            &mut st,
            "contention_store_set",
            &json!({
                "handle": h,
                "gate": ["p1", "", "m2"],
                "state": {"strikes": 3, "last_strike_at": 50.0, "next_probe_at": 55.0}
            }),
        )
        .unwrap();
        assert_eq!(
            dispatch_op(
                &mut st,
                "contention_store_del",
                &json!({"handle": h, "gate": ["p1", "", "m2"]})
            )
            .unwrap(),
            json!(true)
        );
        dispatch_op(&mut st, "contention_store_clear", &json!({"handle": h})).unwrap();
        dispatch_op(&mut st, "contention_store_drop", &json!({"handle": h})).unwrap();
    }

    #[test]
    fn rpc_quota_recovery_and_slot_pool_handles() {
        let mut st = RpcState::new();
        let qh = dispatch_op(&mut st, "quota_recovery_create", &json!({})).unwrap()["handle"]
            .as_u64()
            .unwrap();
        let slot = json!({
            "owner_user_id": 1, "tenant_id": "t",
            "key_stats_provider_id": "u1:p1", "key_stats_key_name": "k1",
            "model": "gpt-5"
        });
        assert_eq!(
            dispatch_op(
                &mut st,
                "quota_recovery_blocks",
                &json!({"handle": qh, "slot": slot})
            )
            .unwrap(),
            json!(false)
        );
        let rej = dispatch_op(
            &mut st,
            "quota_recovery_reject",
            &json!({
                "handle": qh, "slot": slot, "billing": true, "account_wide": false,
                "subscription": false, "seconds": 30.0, "now": 1000.0, "receipt": "r1"
            }),
        )
        .unwrap();
        assert_eq!(rej["evidence"]["receipt"], json!("r1"));
        dispatch_op(
            &mut st,
            "quota_recovery_recorded",
            &json!({"handle": qh, "slot": slot, "receipt": "r1"}),
        )
        .unwrap();
        let stops = json!([{"model": "gpt-5", "receipt": "r1", "retry_at": 1030.0, "step": 0, "provider_named": true}]);
        let chk = dispatch_op(
            &mut st,
            "quota_recovery_check_reserve",
            &json!({"handle": qh, "slot": slot, "stops": stops, "now": 1035.0, "cooldown_until": 0.0}),
        )
        .unwrap();
        assert_eq!(chk["eligible"], json!(true));
        let hids = chk["hold_ids"].clone();
        let com = dispatch_op(
            &mut st,
            "quota_recovery_commit_probe",
            &json!({"handle": qh, "slot": slot, "hold_ids": hids}),
        )
        .unwrap();
        assert_eq!(com["committed"], json!(true));
        assert_eq!(
            dispatch_op(
                &mut st,
                "quota_recovery_still_owns",
                &json!({"handle": qh, "slot": slot, "hold_ids": hids})
            )
            .unwrap(),
            json!(true)
        );
        dispatch_op(
            &mut st,
            "quota_recovery_settle",
            &json!({"handle": qh, "hold_ids": hids, "served": true, "now": 1036.0}),
        )
        .unwrap();
        dispatch_op(&mut st, "quota_recovery_drop", &json!({"handle": qh})).unwrap();

        let ph = dispatch_op(&mut st, "slot_pool_create", &json!({})).unwrap()["handle"]
            .as_u64()
            .unwrap();
        dispatch_op(
            &mut st,
            "slot_pool_replace",
            &json!({
                "handle": ph,
                "entries": [
                    {"slot_id": 100, "provider_id": "p1", "request_scoped": false, "key_stats_namespace": "ns", "key_stats_key_name": "k1"}
                ]
            }),
        )
        .unwrap();
        dispatch_op(
            &mut st,
            "slot_pool_publish",
            &json!({
                "handle": ph,
                "entries": [
                    {"slot_id": 200, "provider_id": "req:1", "request_scoped": true, "key_stats_namespace": "ns", "key_stats_key_name": "k2"}
                ]
            }),
        )
        .unwrap();
        assert_eq!(
            dispatch_op(&mut st, "slot_pool_len", &json!({"handle": ph})).unwrap(),
            json!(2)
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "slot_pool_scope",
                &json!({"handle": ph, "pin": null})
            )
            .unwrap(),
            json!([100])
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "slot_pool_by_provider",
                &json!({"handle": ph, "provider_id": "req:1"})
            )
            .unwrap(),
            json!([200])
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "slot_pool_key_names",
                &json!({"handle": ph, "namespace": "ns"})
            )
            .unwrap(),
            json!(["k1", "k2"])
        );
        assert_eq!(
            dispatch_op(&mut st, "slot_pool_ordered_ids", &json!({"handle": ph})).unwrap(),
            json!([100, 200])
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "slot_pool_withdraw",
                &json!({"handle": ph, "slot_ids": [200]})
            )
            .unwrap(),
            json!([200])
        );
        dispatch_op(&mut st, "slot_pool_drop", &json!({"handle": ph})).unwrap();
    }

    #[test]
    fn rpc_cache_settle_store_and_planners_roundtrip() {
        let mut st = RpcState::new();
        dispatch_op(&mut st, "cache_settle_reset", &json!({})).unwrap();
        dispatch_op(
            &mut st,
            "cache_settle_record_end",
            &json!({"conv_id": "c1", "now": 100.0, "cold_write": false, "cache_profile": "", "enabled": true}),
        )
        .unwrap();
        let plan = dispatch_op(
            &mut st,
            "cache_settle_plan_before_send",
            &json!({"enabled": true, "conv_id": "c1", "est_tokens": 50000, "now": 100.5, "window_ms": 1500.0}),
        )
        .unwrap();
        assert!((plan["wait_s"].as_f64().unwrap() - 1.0).abs() < 1e-6);

        let obs = dispatch_op(
            &mut st,
            "cache_settle_observe_codex_store",
            &json!({"conv_id": "c1", "input_tokens": 4000, "cache_read": 0, "now": 101.0}),
        )
        .unwrap();
        assert_eq!(obs["result"]["status"], json!("cold"));
        assert_eq!(
            dispatch_op(&mut st, "cache_settle_health_keys", &json!({})).unwrap(),
            json!(["c1"])
        );
        dispatch_op(
            &mut st,
            "cache_settle_health_set",
            &json!({"conv_id": "c2", "value": {"call": 5}}),
        )
        .unwrap();
        assert_eq!(
            dispatch_op(
                &mut st,
                "cache_settle_health_get",
                &json!({"conv_id": "c2"})
            )
            .unwrap()["call"],
            json!(5)
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "cache_settle_health_del",
                &json!({"conv_id": "c2"})
            )
            .unwrap(),
            json!(true)
        );
        dispatch_op(&mut st, "cache_settle_health_clear", &json!({})).unwrap();
        assert_eq!(
            dispatch_op(&mut st, "cache_settle_health_keys", &json!({})).unwrap(),
            json!([])
        );
    }

    #[test]
    fn rpc_catalog_discovery_slot_retry_outage_small_ops() {
        let mut st = RpcState::new();

        // failure_policy + dispatch_loop + budget
        let fp = dispatch_op(
            &mut st,
            "policy_plan_failure",
            &json!({"slot": {"key_name": "k1", "model": "m1"}, "error": {"kind": "aborted"}}),
        )
        .unwrap();
        assert_eq!(fp["outcome"], json!("raise_error"));

        let meta = dispatch_op(
            &mut st,
            "policy_build_dispatch_metadata",
            &json!({"mode": "race", "key_name": "k1", "model": "m1", "api_key": "sk-1234", "latency_ema": 250.6}),
        )
        .unwrap();
        assert_eq!(meta["key_tail"], json!("1234"));
        assert_eq!(meta["latency_ms"], json!(251));

        // slot_normalize_init & slot_metrics_snapshot
        let sinit = dispatch_op(
            &mut st,
            "slot_normalize_init",
            &json!({"protocol": "openai_responses", "model": "gpt-5", "context_window": 128000, "thinking_format": "", "rpm_limit": 60.0}),
        )
        .unwrap();
        assert_eq!(sinit["protocol"], json!("responses"));
        assert_eq!(sinit["logical_model"], json!("gpt-5"));

        let smet = dispatch_op(
            &mut st,
            "slot_metrics_snapshot",
            &json!({"now": 200.0, "rpm_window": [100.0, 180.0, 195.0], "window_5h": [180.0], "rpm_limit": 10.0, "total_requests": 4, "total_errors": 1}),
        )
        .unwrap();
        assert_eq!(smet["current_rpm_usage"], json!(2.0));
        assert_eq!(smet["success_rate"], json!(0.75));

        // retry_state & outage & hygiene
        let rs = dispatch_op(
            &mut st,
            "retry_state_note_generic",
            &json!({"key_name": "k1", "model": "m1", "is_timeout": false, "strict_model": false, "is_chat": true, "hard_attempts": 1}),
        )
        .unwrap();
        assert_eq!(rs["add_model_durable"], json!("m1"));
        assert_eq!(rs["hard_attempts"], json!(2));

        let hyg = dispatch_op(
            &mut st,
            "hygiene_plan_premature_close",
            &json!({"stream_state": "premature_close", "elapsed_ms": 500, "chunks_received": 3}),
        )
        .unwrap();
        assert_eq!(hyg["cool"], json!(true));

        // discovery + catalog_sync + autodiscover + health_local
        let page = dispatch_op(
            &mut st,
            "discovery_plan_next_page",
            &json!({"protocol": "anthropic", "models_url": "https://api.anthropic.com/v1/models", "has_more": true, "last_id": "m_1", "seen_cursors": [], "accumulated_count": 10, "page_index": 0}),
        )
        .unwrap();
        assert_eq!(page["action"], json!("fetch"));
        assert_eq!(
            page["page_url"],
            json!("https://api.anthropic.com/v1/models?after_id=m_1")
        );

        let bal = dispatch_op(
            &mut st,
            "discovery_balance_plan",
            &json!({"base_url": "https://api.example.com/v1", "api_key": "sk-test"}),
        )
        .unwrap();
        assert_eq!(bal["origin"], json!("https://api.example.com"));
        assert_eq!(bal["urls"].as_array().unwrap().len(), 5);

        let poll = dispatch_op(
            &mut st,
            "catalog_poll_step",
            &json!({"disabled": false, "runtime_enabled": true, "clock_now": 100.0, "force_sync": true}),
        )
        .unwrap();
        assert_eq!(poll["action"], json!("sweep"));

        let hl = dispatch_op(
            &mut st,
            "health_local_evaluate_check",
            &json!({
                "provider_id": "auto_ollama_11434", "endpoint": "http://127.0.0.1:11434/v1",
                "endpoints_count": 1, "configured_model_ids": ["llama3"],
                "check_ok": true, "effective_url": "http://127.0.0.1:11434/v1",
                "served_models": ["llama3", "qwen3"], "previous_streak": 0, "resync_every": 10
            }),
        )
        .unwrap();
        assert_eq!(hl["should_resync"], json!(true));
        assert_eq!(hl["added"], json!(["qwen3"]));

        // small modules: attempt_start/complete, dialect key, retry_i18n_constants, config log_summary, quota_watch_observe_event
        let astart = dispatch_op(
            &mut st,
            "policy_attempt_start",
            &json!({"ordinal": 0, "span_id": "provider:abc", "model": "gpt-5", "provider_id": "openai", "key_hint": "h1"}),
        )
        .unwrap();
        let acomp = dispatch_op(
            &mut st,
            "policy_attempt_complete",
            &json!({"fields": astart["fields"], "duration_ms": 120, "has_error": false, "is_verified_complete": true, "finish_reason": "stop", "stream_state": "provider_finished"}),
        )
        .unwrap();
        assert_eq!(acomp["status"], json!("succeeded"));

        let dk = dispatch_op(
            &mut st,
            "model_policy_validate_dialect_key",
            &json!({"key": "enable_thinking", "existing_keys": [], "replace": false}),
        )
        .unwrap();
        assert_eq!(dk["reason"], json!("builtin_collision"));

        let rc = dispatch_op(&mut st, "retry_i18n_constants", &json!({})).unwrap();
        assert_eq!(rc["gateway_retry_token"], json!("Upstream error"));

        let cfg = dispatch_op(
            &mut st,
            "config_reevaluate_pricing_tags",
            &json!({
                "models": [{"model_id": "m1", "capabilities": ["text"], "input_price": 0.1, "output_price": 0.2}],
                "log_prefix": "openrouter-enrich"
            }),
        )
        .unwrap();
        assert!(cfg["log_summary"]
            .as_str()
            .unwrap()
            .contains("[PricingTags] openrouter-enrich re-evaluated 1/1 models:"));

        let qwh = dispatch_op(
            &mut st,
            "quota_watch_create",
            &json!({"has_scheduler": false}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let qwo = dispatch_op(
            &mut st,
            "quota_watch_observe_event",
            &json!({
                "handle": qwh, "event_kind": "rejection", "provider_id": "p1",
                "credential": "c1", "api_key_or_tail": "", "model": "m1",
                "message": "App:**4861在模型:m1每分钟请求次数超过限制",
                "owner": 7, "queue_wait_ms": 200.0, "now": 1000.0, "reporter": "rep1"
            }),
        )
        .unwrap();
        assert_eq!(qwo["observed"], json!(true));
        assert_eq!(qwo["limit"], json!("rpm"));
        dispatch_op(&mut st, "quota_watch_drop", &json!({"handle": qwh})).unwrap();
    }
}
