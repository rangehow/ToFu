//! Pure-Rust candidate authorization, offering × deployment × credential × account
//! traversal, ranking, and model-fallback compilation — zero CPython dependency.
//!
//! Ported from `packages/tofu-model-routing/src` and `src/traversal_py.rs`.

use indexmap::IndexMap;
use std::cell::LazyCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::auto_discovery::{
    is_auto_admitted_offering, is_chat_picker_excluded, is_unverified_offering,
};
use crate::candidate::{self, AccountRow, QuotaSnapshot, QuotaWindow};
use crate::capability_rank::{
    annotate_pool_dominance, build_capability_entry, compare_capability, AaCapabilitySnapshot,
    CapabilityEntry, CapabilityGoal,
};
use crate::domain::{ModelRef, NativeModelSelection};
use crate::error::RoutingError;
use crate::health::HealthTable;
use crate::json_util::{
    as_exact_i64, as_plain_object, json_f64, py_as_float, py_float_or_zero, py_int_or,
    py_text_or_empty, py_truthy,
};
use crate::registration::model_registration_callable;
use crate::selection::CompiledAuthority;
use crate::subscriptions;

/// Capabilities whose installed operation binding is OpenAI non-chat (`OPENAI_OPERATION_PROTOCOLS`),
/// stripped from scoped Codex OAuth candidates (`RouteCandidate.dispatch_capabilities`).
const OPENAI_OPERATION_CAPABILITIES: &[&str] = &[
    "image_gen",
    "video_gen",
    "audio_gen",
    "embedding",
    "transcription",
    "tts",
];

pub fn is_openai_operation_capability(cap: &str) -> bool {
    OPENAI_OPERATION_CAPABILITIES.contains(&cap)
}

/// Extract a `QuotaSnapshot` from JSON and compute `(exhausted, rank)`.
pub fn account_quota_rank_val(
    snapshot: Option<&Value>,
    now: f64,
) -> Result<(bool, u8), RoutingError> {
    let Some(snap_obj) = snapshot.and_then(as_plain_object) else {
        return Ok((false, 0));
    };
    if snap_obj.is_empty() {
        return Ok((false, 0));
    }
    let captured_at = py_float_or_zero(snap_obj.get("captured_at"))?;
    let mut windows = Vec::new();
    let parse_window = |w: &Map<String, Value>| -> Result<QuotaWindow, RoutingError> {
        let resets_at = match w.get("resets_at") {
            None | Some(Value::Null) => None,
            Some(v) => Some(py_as_float(v)?),
        };
        let window_minutes = match w.get("window_minutes") {
            Some(v) if py_truthy(Some(v)) => Some(py_as_float(v)?),
            _ => None,
        };
        let used_percent = py_float_or_zero(w.get("used_percent"))?;
        Ok(QuotaWindow {
            resets_at,
            window_minutes,
            used_percent,
        })
    };
    for key in ["primary", "secondary"] {
        if let Some(w) = snap_obj.get(key).and_then(as_plain_object) {
            windows.push(parse_window(w)?);
        }
    }
    if let Some(listed) = snap_obj.get("windows").and_then(Value::as_array) {
        for item in listed {
            if let Some(w) = as_plain_object(item) {
                windows.push(parse_window(w)?);
            }
        }
    }
    let parsed = QuotaSnapshot {
        captured_at,
        windows,
    };
    Ok(candidate::account_quota_rank(Some(&parsed), now))
}

/// Pure-Rust pricing check over an Offering JSON object.
pub fn pricing_allowed_val(
    offering: &Value,
    max_input: Option<f64>,
    max_output: Option<f64>,
    price_currency: &str,
) -> Result<bool, RoutingError> {
    if max_input.is_none() && max_output.is_none() {
        return Ok(true);
    }
    let Some(pricing) = as_plain_object(offering)
        .and_then(|o| o.get("actual_pricing"))
        .and_then(as_plain_object)
    else {
        return Ok(false);
    };
    let currency = py_text_or_empty(pricing.get("currency"));
    let currency = if currency.is_empty() {
        "USD".to_owned()
    } else {
        currency
    };
    let input = py_float_or_zero(pricing.get("input"))?;
    let output = py_float_or_zero(pricing.get("output"))?;
    Ok(candidate::pricing_allowed(
        input,
        output,
        &currency,
        max_input,
        max_output,
        price_currency,
    ))
}

/// Pure-Rust eligible accounts helper over normalized `subscription_accounts` JSON rows.
pub fn eligible_accounts_val(
    rows: &[Value],
    fingerprints: &[String],
    now: f64,
) -> Result<Vec<(String, bool)>, RoutingError> {
    if fingerprints.is_empty() {
        return Ok(vec![(String::new(), false)]);
    }
    let accounts = parse_accounts(rows)?;
    Ok(candidate::eligible_accounts(
        &accounts,
        &fingerprints.iter().cloned().collect(),
        now,
    ))
}

fn parse_accounts(rows: &[Value]) -> Result<Vec<AccountRow>, RoutingError> {
    let mut extracted = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(obj) = as_plain_object(row) else {
            continue;
        };
        extracted.push(AccountRow {
            account_id: py_text_or_empty(obj.get("account_id")),
            is_default: py_truthy(obj.get("is_default")),
            provider: py_text_or_empty(obj.get("provider")),
            subject_fingerprint: py_text_or_empty(obj.get("subject_fingerprint")),
            expires_at: py_float_or_zero(obj.get("expires_at"))?,
        });
    }
    Ok(extracted)
}

fn contains_str(arr: Option<&Value>, needle: &str) -> bool {
    arr.and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|v| v.as_str() == Some(needle)))
}

/// Pure-Rust credential authorization check matching `_credential_authorization` exactly.
pub fn credential_authorization_val(
    credential: &Value,
    connection_id: &str,
    model_ref: Option<(&str, &str)>,
    wire_model_id: &str,
    revoked_grants: &BTreeMap<(String, String, String), Value>,
) -> Result<(Option<String>, Vec<String>), RoutingError> {
    credential_authorization_for_offering_val(
        credential,
        connection_id,
        model_ref,
        "",
        wire_model_id,
        revoked_grants,
    )
}

/// Credential authorization check supporting explicit `offering_ids` grants on
/// `pending_identity` Offerings as well as confirmed `(creator_id, model_id)` grants.
pub fn credential_authorization_for_offering_val(
    credential: &Value,
    connection_id: &str,
    model_ref: Option<(&str, &str)>,
    offering_id: &str,
    wire_model_id: &str,
    revoked_grants: &BTreeMap<(String, String, String), Value>,
) -> Result<(Option<String>, Vec<String>), RoutingError> {
    let cred_obj = as_plain_object(credential)
        .ok_or_else(|| RoutingError::value_error("credential must be an object"))?;
    let auth = cred_obj
        .get("authorization")
        .and_then(as_plain_object)
        .ok_or_else(|| RoutingError::value_error("missing authorization"))?;
    let conn_ids = auth
        .get("connection_ids")
        .ok_or_else(|| RoutingError::value_error("missing connection_ids"))?;
    if !contains_str(Some(conn_ids), connection_id) {
        return Ok((Some("credential_connection_denied".to_owned()), Vec::new()));
    }
    let account_grants = auth.get("codex_account_grants");
    let account_grants_truthy = py_truthy(account_grants);
    let Some((creator_id, model_id)) = model_ref else {
        if account_grants_truthy {
            return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
        }
        if let Some(offering_ids) = auth.get("offering_ids") {
            if !offering_id.is_empty() && !contains_str(Some(offering_ids), offering_id) {
                return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
            }
        }
        return Ok((None, Vec::new()));
    };
    let kind = py_text_or_empty(cred_obj.get("kind"));
    let models = auth
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| RoutingError::value_error("missing authorization.models"))?;
    let credential_id = py_text_or_empty(cred_obj.get("credential_id"));
    if let Some(revoked) =
        revoked_grants.get(&(credential_id, creator_id.to_owned(), model_id.to_owned()))
    {
        if let Some(robj) = as_plain_object(revoked) {
            if py_truthy(robj.get("model_revoked")) {
                return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
            }
            if contains_str(robj.get("excluded_wire_model_ids"), wire_model_id) {
                return Ok((Some("credential_wire_denied".to_owned()), Vec::new()));
            }
        }
    }
    // Check explicit non-revoked `authorization.models` grants first so live
    // catalog reconciliation / OAuth refreshes can authorize newly launched
    // Codex models (e.g. `gpt-6.3-astra`) on credentials that still carry a
    // historical narrow-only `codex_account_grants` map.
    let mut flat_allowed = false;
    for grant in models {
        if let Some(gobj) = as_plain_object(grant) {
            if py_text_or_empty(gobj.get("creator_id")) == creator_id
                && py_text_or_empty(gobj.get("model_id")) == model_id
            {
                if contains_str(gobj.get("excluded_wire_model_ids"), wire_model_id) {
                    return Ok((Some("credential_wire_denied".to_owned()), Vec::new()));
                }
                flat_allowed = true;
                break;
            }
        }
    }
    if account_grants_truthy && kind == "oauth" {
        let mut accounts = Vec::new();
        if let Some(acct_map) = account_grants.and_then(as_plain_object) {
            for (account, grants_val) in acct_map {
                if let Some(grants) = grants_val.as_array() {
                    let matched = grants.iter().any(|g| {
                        as_plain_object(g).is_some_and(|gobj| {
                            py_text_or_empty(gobj.get("creator_id")) == creator_id
                                && py_text_or_empty(gobj.get("model_id")) == model_id
                                && py_text_or_empty(gobj.get("wire_model_id")) == wire_model_id
                        })
                    });
                    if matched {
                        accounts.push(account.clone());
                    }
                }
            }
        }
        if !accounts.is_empty() {
            accounts.sort();
            return Ok((None, accounts));
        }
        if flat_allowed {
            return Ok((None, Vec::new()));
        }
        return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
    }
    if flat_allowed {
        return Ok((None, Vec::new()));
    }
    Ok((Some("credential_model_denied".to_owned()), Vec::new()))
}

/// Candidate score tuple matching Python's 15-element lexicographic comparison exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct CandidateScore {
    pub preferred_rank: u8,
    pub offering_priority: i64,
    pub health_penalty: f64,
    pub channel_tier: u8,
    pub cache_rank: u8,
    pub connection_priority: i64,
    pub deployment_priority: i64,
    pub latency: f64,
    pub price_score: f64,
    pub provider_id: String,
    pub deployment_id: String,
    pub credential_id: String,
    pub quota_rank: u8,
    pub account_default_rank: u8,
    pub account_id: String,
}

impl CandidateScore {
    pub fn cmp_score(&self, other: &Self) -> Ordering {
        self.preferred_rank
            .cmp(&other.preferred_rank)
            .then_with(|| self.offering_priority.cmp(&other.offering_priority))
            .then_with(|| self.health_penalty.total_cmp(&other.health_penalty))
            .then_with(|| self.channel_tier.cmp(&other.channel_tier))
            .then_with(|| self.cache_rank.cmp(&other.cache_rank))
            .then_with(|| self.connection_priority.cmp(&other.connection_priority))
            .then_with(|| self.deployment_priority.cmp(&other.deployment_priority))
            .then_with(|| self.latency.total_cmp(&other.latency))
            .then_with(|| self.price_score.total_cmp(&other.price_score))
            .then_with(|| self.provider_id.cmp(&other.provider_id))
            .then_with(|| self.deployment_id.cmp(&other.deployment_id))
            .then_with(|| self.credential_id.cmp(&other.credential_id))
            .then_with(|| self.quota_rank.cmp(&other.quota_rank))
            .then_with(|| self.account_default_rank.cmp(&other.account_default_rank))
            .then_with(|| self.account_id.cmp(&other.account_id))
    }

    pub fn to_json_array(&self) -> Value {
        Value::Array(vec![
            Value::Number(self.preferred_rank.into()),
            Value::Number(self.offering_priority.into()),
            json_f64(self.health_penalty),
            Value::Number(self.channel_tier.into()),
            Value::Number(self.cache_rank.into()),
            Value::Number(self.connection_priority.into()),
            Value::Number(self.deployment_priority.into()),
            json_f64(self.latency),
            json_f64(self.price_score),
            Value::String(self.provider_id.clone()),
            Value::String(self.deployment_id.clone()),
            Value::String(self.credential_id.clone()),
            Value::Number(self.quota_rank.into()),
            Value::Number(self.account_default_rank.into()),
            Value::String(self.account_id.clone()),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct CompiledCandidate {
    pub model: Option<Value>,
    pub provider: Value,
    pub provider_access: Value,
    pub offering: Value,
    pub deployment: Value,
    pub connection: Value,
    pub credential: Value,
    pub score: CandidateScore,
    pub selection_reasons: Vec<String>,
    pub codex_account_fingerprints: Vec<String>,
    pub subscription_account_id: String,
}

impl CompiledCandidate {
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "provider": self.provider,
            "provider_access": self.provider_access,
            "offering": self.offering,
            "deployment": self.deployment,
            "connection": self.connection,
            "credential": self.credential,
            "score": self.score.to_json_array(),
            "selection_reasons": self.selection_reasons,
            "codex_account_fingerprints": self.codex_account_fingerprints,
            "subscription_account_id": self.subscription_account_id,
        })
    }
    pub fn to_compact_json(&self) -> Value {
        let model_key = self.model.as_ref().and_then(|m| {
            let cid = m.get("creator_id").and_then(Value::as_str)?;
            let mid = m.get("model_id").and_then(Value::as_str)?;
            Some(json!([cid, mid]))
        });
        json!({
            "model_key": model_key,
            "provider_id": py_text_or_empty(self.provider.get("provider_id")),
            "provider_access_id": py_text_or_empty(self.provider_access.get("provider_access_id")),
            "offering_id": py_text_or_empty(self.offering.get("offering_id")),
            "deployment_id": py_text_or_empty(self.deployment.get("deployment_id")),
            "connection_id": py_text_or_empty(self.connection.get("connection_id")),
            "credential_id": py_text_or_empty(self.credential.get("credential_id")),
            "score": self.score.to_json_array(),
            "selection_reasons": self.selection_reasons,
            "codex_account_fingerprints": self.codex_account_fingerprints,
            "subscription_account_id": self.subscription_account_id,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    pub required_capabilities: Vec<String>,
    pub required_context: i64,
    pub required_protocols: Vec<String>,
    pub max_input_price: Option<f64>,
    pub max_output_price: Option<f64>,
    pub price_currency: String,
    pub cache_affinity_connection_id: String,
    pub excluded_deployment_ids: BTreeSet<String>,
    pub excluded_connection_ids: BTreeSet<String>,
    pub excluded_credential_ids: BTreeSet<String>,
    pub one_authorization_witness: bool,
    pub max_candidates: Option<usize>,
    pub account_quota: BTreeMap<String, Value>,
    pub now: f64,
    pub health_now: Option<f64>,
    pub track_credential_checks: bool,
}

#[derive(Clone, Debug)]
pub struct CredentialCheckRecord {
    pub credential: Value,
    pub credential_id: String,
    pub connection_id: String,
    pub model_ref: Option<(String, String)>,
    pub wire_model_id: String,
}

impl CredentialCheckRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "credential": self.credential,
            "credential_id": self.credential_id,
            "connection_id": self.connection_id,
            "model_ref": self.model_ref.as_ref().map(|(c, m)| json!([c, m])),
            "wire_model_id": self.wire_model_id,
        })
    }
}

#[derive(Clone, Debug)]
pub struct TraversalOutput {
    pub candidates: Vec<CompiledCandidate>,
    pub rejections: BTreeMap<String, i64>,
    pub credential_checks: Vec<CredentialCheckRecord>,
}

fn inc_rejection(rejections: &mut BTreeMap<String, i64>, reason: &str) {
    *rejections.entry(reason.to_owned()).or_insert(0) += 1;
}

fn extract_pricing_sum(pricing_val: Option<&Value>) -> Result<Option<f64>, RoutingError> {
    let Some(pricing) = pricing_val.and_then(as_plain_object) else {
        return Ok(None);
    };
    let has_input = pricing.get("input").is_some_and(|v| !v.is_null());
    let has_output = pricing.get("output").is_some_and(|v| !v.is_null());
    if !has_input && !has_output {
        return Ok(None);
    }
    let input = py_float_or_zero(pricing.get("input"))?;
    let output = py_float_or_zero(pricing.get("output"))?;
    if !input.is_finite() || !output.is_finite() || input < 0.0 || output < 0.0 {
        return Ok(None);
    }
    Ok(Some(input + output))
}

/// Resolve the effective comparable price (`input + output` per 1M tokens) for
/// one offering, normalizing paid subscription `$0` `actual_pricing` overrides
/// to positive `model.list_pricing` so flagship subscription routes (e.g.
/// `oauth_codex` `gpt-6.3-astra`) never masquerade as free under `ValueFirst`
/// (`prefer_cheap_fast`). Returns `0.0` when explicitly declared free
/// (`free_tier: true` / `service_tier: "free"`) or when no positive market list
/// price exists.
///
/// Missing/unknown pricing returns `f64::INFINITY` so unpriced models (such as
/// freshly discovered `-fast` variants lacking published rates) are NEVER
/// treated as `$0.0` free models cheaper than priced standard models.
pub fn effective_candidate_price(
    offering: &Map<String, Value>,
    model: Option<&Value>,
) -> Result<f64, RoutingError> {
    let actual = extract_pricing_sum(offering.get("actual_pricing"))?;
    if let Some(sum) = actual.filter(|&s| s > 0.0) {
        return Ok(sum);
    }
    if offering.get("free_tier").and_then(Value::as_bool) == Some(true)
        || offering.get("service_tier").and_then(Value::as_str) == Some("free")
    {
        return Ok(0.0);
    }
    let list = extract_pricing_sum(model.and_then(|m| m.get("list_pricing")))?;
    if let Some(sum) = list.filter(|&s| s > 0.0) {
        return Ok(sum);
    }
    if let Some(sum) = actual.or(list) {
        return Ok(sum);
    }
    Ok(f64::INFINITY)
}

/// Zero-clone check over raw Offering/Model maps for whether a candidate names
/// a speed-premium / accelerated variant (`-fast`, `-highspeed`, etc.) that is
/// NOT explicitly marked free or `"cheap"`.
pub fn is_speed_premium_offering_map(
    model_id: &str,
    offering: Option<&Map<String, Value>>,
    model: Option<&Map<String, Value>>,
) -> bool {
    if !crate::creator_identity::is_speed_premium_model_id(model_id) {
        return false;
    }
    if let Some(off_obj) = offering {
        if off_obj.get("free_tier").and_then(Value::as_bool) == Some(true)
            || off_obj.get("service_tier").and_then(Value::as_str) == Some("free")
        {
            return false;
        }
        if contains_str(off_obj.get("capabilities"), "cheap") {
            return false;
        }
    }
    if let Some(m_obj) = model {
        if contains_str(m_obj.get("capabilities"), "cheap") {
            return false;
        }
    }
    true
}

/// True when a candidate offering names a speed-premium / accelerated variant
/// (`-fast`, `-highspeed`, etc.) that is NOT explicitly marked free or `"cheap"`.
pub fn is_speed_premium_candidate(model_id: &str, offering: &Value, model: Option<&Value>) -> bool {
    is_speed_premium_offering_map(
        model_id,
        as_plain_object(offering),
        model.and_then(as_plain_object),
    )
}

fn candidate_model_id(cand: &CompiledCandidate) -> &str {
    cand.model
        .as_ref()
        .and_then(|m| m.get("model_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cand.offering
                .get("model")
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            cand.offering
                .get("pending_model_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            cand.deployment
                .get("wire_model_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

fn candidate_is_speed_premium(cand: &CompiledCandidate) -> bool {
    is_speed_premium_candidate(
        candidate_model_id(cand),
        &cand.offering,
        cand.model.as_ref(),
    )
}

/// Core traversal of offerings × deployments × credentials × accounts (unsorted).
pub fn traverse_candidates(
    authority: &CompiledAuthority,
    selection: &NativeModelSelection,
    opts: &CompileOptions,
    mut health: Option<&mut HealthTable>,
) -> Result<TraversalOutput, RoutingError> {
    let (target_offerings, target_model) = authority.resolve_targets(selection)?;
    let mut rejections = BTreeMap::new();
    let mut candidates = Vec::new();
    let mut credential_checks = Vec::new();

    // Precompute quota ranks per account_id once.
    let mut quota_ranks: BTreeMap<String, (bool, u8)> = BTreeMap::new();
    for (acct_id, snap) in &opts.account_quota {
        quota_ranks.insert(
            acct_id.clone(),
            account_quota_rank_val(Some(snap), opts.now)?,
        );
    }
    let subscription_account_rows = authority
        .document
        .get("subscription_accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // An unused account row must not reject an unrelated credential.
    let subscription_accounts = LazyCell::new(|| parse_accounts(subscription_account_rows));
    let target_model_row = target_model.as_ref().and_then(|r| authority.models.get(r));

    if target_offerings.is_empty() {
        inc_rejection(&mut rejections, "offering_missing");
    }

    let provider_scope = selection
        .provider_offering
        .as_ref()
        .map(|po| po.provider_id.as_str());
    let preferred_provider_id = selection.preferred_provider_id.as_str();
    let health_now = opts.health_now.unwrap_or(opts.now);

    for offering in &target_offerings {
        let Some(off_obj) = as_plain_object(offering) else {
            continue;
        };
        let offering_identity_pre = py_text_or_empty(off_obj.get("identity_state"));
        let bound_model = off_obj
            .get("model")
            .and_then(|m| ModelRef::from_value(Some(m), "model").ok())
            .and_then(|r| authority.models.get(&r));
        if let Some(bound_model) = bound_model {
            if !model_registration_callable(bound_model) {
                inc_rejection(&mut rejections, "model_disabled");
                continue;
            }
        } else if offering_identity_pre != "pending_identity" {
            inc_rejection(&mut rejections, "model_identity_pending");
            continue;
        }
        if !py_truthy(off_obj.get("enabled")) {
            inc_rejection(&mut rejections, "offering_disabled");
            continue;
        }
        if py_truthy(off_obj.get("stale")) {
            inc_rejection(&mut rejections, "offering_stale");
            continue;
        }
        let off_caps = off_obj.get("capabilities");
        if opts
            .required_capabilities
            .iter()
            .any(|cap| !contains_str(off_caps, cap))
        {
            inc_rejection(&mut rejections, "capabilities_missing");
            continue;
        }
        let off_ctx = off_obj
            .get("context_window")
            .and_then(as_exact_i64)
            .unwrap_or(0);
        if opts.required_context > off_ctx {
            inc_rejection(&mut rejections, "context_insufficient");
            continue;
        }
        if !pricing_allowed_val(
            offering,
            opts.max_input_price,
            opts.max_output_price,
            &opts.price_currency,
        )? {
            inc_rejection(&mut rejections, "pricing_policy_denied");
            continue;
        }
        let access_id = py_text_or_empty(off_obj.get("provider_access_id"));
        let Some(access) = authority.accesses.get(&access_id) else {
            continue;
        };
        let provider_id = py_text_or_empty(access.get("provider_id"));
        let Some(provider) = authority.providers.get(&provider_id) else {
            continue;
        };
        let offering_model_id = off_obj
            .get("model")
            .and_then(|m| m.get("model_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if crate::provider_capabilities::is_codex_chatgpt_account_provider(&provider_id)
            && !crate::provider_capabilities::codex_chatgpt_account_supports_model(
                if offering_model_id.is_empty() {
                    selection
                        .model
                        .as_ref()
                        .map(|m| m.model_id.as_str())
                        .unwrap_or("")
                } else {
                    offering_model_id
                },
            )
        {
            inc_rejection(&mut rejections, "capability_unsupported");
            continue;
        }
        let offering_identity = py_text_or_empty(off_obj.get("identity_state"));
        if provider_id == "oauth_codex" && offering_identity != "confirmed" {
            inc_rejection(&mut rejections, "model_identity_pending");
            continue;
        }
        if !py_truthy(access.get("enabled")) {
            inc_rejection(&mut rejections, "provider_access_disabled");
            continue;
        }
        if provider_scope.is_some_and(|scope| scope != provider_id) {
            continue;
        }
        let credentials = authority
            .credentials_by_access
            .get(&access_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if credentials.is_empty() {
            inc_rejection(&mut rejections, "credential_missing");
        }
        let offering_id = py_text_or_empty(off_obj.get("offering_id"));
        let deployments = authority
            .deployments_by_offering
            .get(&offering_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let channel_tier =
            subscriptions::channel_tier(&provider_id, &authority.plan_subscription_ids);
        let offering_priority = py_int_or(off_obj.get("priority"), 100);
        let price = LazyCell::new(|| -> Result<f64, RoutingError> {
            effective_candidate_price(off_obj, bound_model.or(target_model_row))
        });

        for deployment in deployments {
            let Some(dep_obj) = as_plain_object(deployment) else {
                continue;
            };
            let mut witness_yielded = false;
            let deployment_id = py_text_or_empty(dep_obj.get("deployment_id"));
            if opts.excluded_deployment_ids.contains(&deployment_id) {
                inc_rejection(&mut rejections, "deployment_excluded");
                continue;
            }
            let connection_id = py_text_or_empty(dep_obj.get("connection_id"));
            let Some(connection) = authority.connections.get(&connection_id) else {
                continue;
            };
            if !py_truthy(connection.get("enabled")) {
                inc_rejection(&mut rejections, "connection_disabled");
                continue;
            }
            if opts.excluded_connection_ids.contains(&connection_id) {
                inc_rejection(&mut rejections, "connection_excluded");
                continue;
            }
            let protocol = py_text_or_empty(connection.get("protocol"));
            if !opts.required_protocols.is_empty()
                && !opts.required_protocols.iter().any(|p| p == &protocol)
            {
                inc_rejection(&mut rejections, "protocol_mismatch");
                continue;
            }

            let wire_model_id = py_text_or_empty(dep_obj.get("wire_model_id"));

            let preferred_rank = subscriptions::preferred_provider_rank_for_protocol(
                &provider_id,
                preferred_provider_id,
                &protocol,
                &authority.plan_subscription_ids,
            );
            let cache_rank = u8::from(opts.cache_affinity_connection_id != connection_id);
            let connection_priority = py_int_or(connection.get("priority"), 100);
            let deployment_priority = py_int_or(dep_obj.get("priority"), 100);
            let latency = LazyCell::new(|| {
                let value = connection
                    .get("latency_ms")
                    .filter(|v| py_truthy(Some(v)))
                    .or_else(|| off_obj.get("latency_ms").filter(|v| py_truthy(Some(v))));
                py_float_or_zero(value)
            });

            for credential in credentials {
                if !py_truthy(credential.get("enabled")) {
                    inc_rejection(&mut rejections, "credential_disabled");
                    continue;
                }
                let credential_id = py_text_or_empty(credential.get("credential_id"));
                if opts.excluded_credential_ids.contains(&credential_id) {
                    inc_rejection(&mut rejections, "credential_excluded");
                    continue;
                }
                let model_ref_arg = if offering_identity == "confirmed" {
                    target_model
                        .as_ref()
                        .map(|r| (r.creator_id.as_str(), r.model_id.as_str()))
                } else {
                    None
                };
                if opts.track_credential_checks {
                    credential_checks.push(CredentialCheckRecord {
                        credential: credential.clone(),
                        credential_id: credential_id.clone(),
                        connection_id: connection_id.clone(),
                        model_ref: model_ref_arg.map(|(c, m)| (c.to_owned(), m.to_owned())),
                        wire_model_id: wire_model_id.clone(),
                    });
                }
                let (credential_rejection, account_fingerprints) =
                    credential_authorization_for_offering_val(
                        credential,
                        &connection_id,
                        model_ref_arg,
                        &offering_id,
                        &wire_model_id,
                        &authority.revoked_grants,
                    )?;
                if let Some(reason) = credential_rejection {
                    inc_rejection(&mut rejections, &reason);
                    continue;
                }
                if !account_fingerprints.is_empty()
                    && (protocol != "openai_responses" || py_truthy(connection.get("adapter")))
                {
                    inc_rejection(&mut rejections, "protocol_mismatch");
                    continue;
                }
                if !account_fingerprints.is_empty() && !opts.required_capabilities.is_empty() {
                    let dispatch_caps: BTreeSet<&str> = off_caps
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .filter(|c| !is_openai_operation_capability(c))
                                .collect()
                        })
                        .unwrap_or_default();
                    if opts
                        .required_capabilities
                        .iter()
                        .any(|req| !dispatch_caps.contains(req.as_str()))
                    {
                        inc_rejection(&mut rejections, "capabilities_missing");
                        continue;
                    }
                }
                let cred_kind = py_text_or_empty(credential.get("kind"));
                let accounts = if !account_fingerprints.is_empty() {
                    let rows = subscription_accounts.as_ref().map_err(Clone::clone)?;
                    let mut eligible = candidate::eligible_accounts(
                        rows,
                        &account_fingerprints.iter().cloned().collect(),
                        opts.now,
                    );
                    if eligible.is_empty() {
                        eligible.push((String::new(), false));
                    }
                    eligible
                } else if let Some(plan_acct) = authority
                    .accounts_by_credential
                    .get(&(provider_id.clone(), credential_id.clone()))
                {
                    vec![(
                        py_text_or_empty(plan_acct.get("account_id")),
                        py_truthy(plan_acct.get("is_default")),
                    )]
                } else if cred_kind == "oauth" && !subscription_account_rows.is_empty() {
                    let canonical_sub = subscriptions::canonical_subscription_id(&provider_id);
                    let mut oauth_rows: Vec<(String, bool)> = subscription_account_rows
                        .iter()
                        .filter_map(as_plain_object)
                        .filter(|row| {
                            let r_method = row.get("method").and_then(Value::as_str).unwrap_or("");
                            if matches!(r_method, "api_key" | "api_credit" | "local_cli") {
                                return false;
                            }
                            let r_prov = py_text_or_empty(row.get("provider"));
                            let prov_match = r_prov == provider_id
                                || (!canonical_sub.is_empty() && r_prov == canonical_sub);
                            if !prov_match {
                                return false;
                            }
                            let r_cred = py_text_or_empty(row.get("credential_id"));
                            r_cred.is_empty() || r_cred == credential_id
                        })
                        .filter_map(|row| {
                            let aid = py_text_or_empty(row.get("account_id"));
                            if aid.is_empty() {
                                return None;
                            }
                            let exp = row
                                .get("expires_at")
                                .and_then(Value::as_f64)
                                .filter(|f| f.is_finite())
                                .unwrap_or(0.0);
                            if exp > 0.0 && opts.now > 0.0 && exp <= opts.now {
                                return None;
                            }
                            Some((aid, py_truthy(row.get("is_default"))))
                        })
                        .collect();
                    if oauth_rows.is_empty() {
                        vec![(String::new(), false)]
                    } else {
                        oauth_rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                        oauth_rows
                    }
                } else {
                    vec![(String::new(), false)]
                };

                let logical_model_id = if !offering_model_id.is_empty() {
                    offering_model_id
                } else {
                    target_model
                        .as_ref()
                        .map(|m| m.model_id.as_str())
                        .unwrap_or("")
                };
                for (account_id, account_default) in accounts {
                    let scoped_account_id = account_id.clone();
                    let (unavailable, health_penalty, health_reasons) = match health.as_deref_mut()
                    {
                        Some(h) => h.candidate_state_with_model(
                            &provider_id,
                            logical_model_id,
                            &deployment_id,
                            &connection_id,
                            &credential_id,
                            &scoped_account_id,
                            health_now,
                        ),
                        None => (false, 0.0, Vec::new()),
                    };
                    if unavailable {
                        inc_rejection(&mut rejections, "health_unavailable");
                        continue;
                    }
                    let (quota_exhausted, quota_rank) =
                        quota_ranks.get(&account_id).copied().unwrap_or((false, 0));
                    if quota_exhausted {
                        inc_rejection(&mut rejections, "account_quota_exhausted");
                        continue;
                    }

                    // Preserve error order, including the health and quota skips above.
                    let price_score = (*price).clone()?;
                    let latency = (*latency).clone()?;

                    let score = CandidateScore {
                        preferred_rank,
                        offering_priority,
                        health_penalty,
                        channel_tier,
                        cache_rank,
                        connection_priority,
                        deployment_priority,
                        latency,
                        price_score,
                        provider_id: provider_id.clone(),
                        deployment_id: deployment_id.clone(),
                        credential_id: credential_id.clone(),
                        quota_rank,
                        account_default_rank: if account_default { 0 } else { 1 },
                        account_id: account_id.clone(),
                    };

                    let mut reasons = Vec::new();
                    reasons.push(
                        if preferred_rank == 0 && !preferred_provider_id.is_empty() {
                            "preferred_provider".to_owned()
                        } else if preferred_rank == 1 {
                            "subscription_credit_overflow".to_owned()
                        } else {
                            "eligible_provider".to_owned()
                        },
                    );
                    reasons.push(
                        if cache_rank == 0 && !opts.cache_affinity_connection_id.is_empty() {
                            "cache_affinity".to_owned()
                        } else {
                            "score_ranked".to_owned()
                        },
                    );
                    reasons.extend(health_reasons);
                    if protocol == "local_cli" {
                        reasons.push("local_cli_runtime".to_owned());
                    }
                    if channel_tier == 1 {
                        reasons.push("subscription_api_credit".to_owned());
                    }
                    if !account_id.is_empty() {
                        reasons.push(if account_default {
                            "default_account".to_owned()
                        } else {
                            "eligible_account".to_owned()
                        });
                        if quota_rank != 0 {
                            reasons.push("quota_nearly_spent".to_owned());
                        }
                    }

                    candidates.push(CompiledCandidate {
                        model: target_model_row.cloned(),
                        provider: provider.clone(),
                        provider_access: access.clone(),
                        offering: offering.clone(),
                        deployment: deployment.clone(),
                        connection: connection.clone(),
                        credential: credential.clone(),
                        score,
                        selection_reasons: reasons,
                        codex_account_fingerprints: account_fingerprints.clone(),
                        subscription_account_id: scoped_account_id,
                    });

                    if opts.one_authorization_witness {
                        witness_yielded = true;
                        break;
                    }
                }
                if witness_yielded {
                    break;
                }
            }
        }
    }

    Ok(TraversalOutput {
        candidates,
        rejections,
        credential_checks,
    })
}

/// Compile, sort, and optionally bound eligible route candidates.
pub fn compile_candidates(
    authority: &CompiledAuthority,
    selection: &NativeModelSelection,
    opts: &CompileOptions,
    health: Option<&mut HealthTable>,
) -> Result<TraversalOutput, RoutingError> {
    let mut output = traverse_candidates(authority, selection, opts, health)?;
    output
        .candidates
        .sort_by(|a, b| a.score.cmp_score(&b.score));
    if let Some(limit) = opts.max_candidates {
        output.candidates.truncate(limit);
    }
    Ok(output)
}

fn candidate_capability_entry(
    cand: &CompiledCandidate,
    aa: Option<&AaCapabilitySnapshot>,
    now_secs: f64,
) -> CapabilityEntry {
    let model_obj = cand.model.as_ref().and_then(as_plain_object);
    let offering_obj = as_plain_object(&cand.offering);
    let creator_id = model_obj
        .and_then(|m| m.get("creator_id"))
        .and_then(Value::as_str)
        .or_else(|| {
            offering_obj
                .and_then(|o| o.get("model"))
                .and_then(|m| m.get("creator_id"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let model_id = candidate_model_id(cand);
    let display_name = model_obj
        .and_then(|m| m.get("display_name"))
        .and_then(Value::as_str);
    let context_window = offering_obj
        .and_then(|o| o.get("context_window"))
        .and_then(as_exact_i64)
        .or_else(|| {
            model_obj
                .and_then(|m| m.get("context_window"))
                .and_then(as_exact_i64)
        })
        .unwrap_or(0);
    let weighted_price = (cand.score.price_score.is_finite() && cand.score.price_score >= 0.0)
        .then_some(cand.score.price_score);
    let is_unverified = is_unverified_offering(&cand.offering, cand.model.as_ref());
    let is_auto_admitted = is_auto_admitted_offering(&cand.offering);
    let is_speed_premium = candidate_is_speed_premium(cand);
    build_capability_entry(
        creator_id,
        model_id,
        display_name,
        offering_obj,
        model_obj,
        is_unverified,
        is_auto_admitted,
        is_speed_premium,
        false,
        cand.score.channel_tier,
        context_window,
        weighted_price,
        aa,
        now_secs,
    )
}

/// Compile quality-ranked model fallback candidates after one model fails.
pub fn compile_fallbacks(
    authority: &CompiledAuthority,
    failed_selection: &NativeModelSelection,
    opts: &CompileOptions,
    health: Option<&mut HealthTable>,
    original_provider_id: &str,
    excluded_models: &[ModelRef],
) -> Result<Vec<CompiledCandidate>, RoutingError> {
    compile_fallbacks_with_intelligence(
        authority,
        failed_selection,
        opts,
        health,
        original_provider_id,
        excluded_models,
        None,
    )
}

/// Intelligence-aware variant of [`compile_fallbacks`] powered by the unified
/// [`crate::capability_rank`] authority (AA intelligence, same-lineage version
/// supersession, objective Pareto dominance, and release recency).
pub fn compile_fallbacks_with_intelligence(
    authority: &CompiledAuthority,
    failed_selection: &NativeModelSelection,
    opts: &CompileOptions,
    mut health: Option<&mut HealthTable>,
    original_provider_id: &str,
    excluded_models: &[ModelRef],
    aa: Option<&AaCapabilitySnapshot>,
) -> Result<Vec<CompiledCandidate>, RoutingError> {
    let mut excluded: BTreeSet<ModelRef> = excluded_models.iter().cloned().collect();
    if let Some(ref mref) = failed_selection.model {
        let resolved = authority
            .resolve_model_ref(mref)
            .unwrap_or_else(|| mref.clone());
        excluded.insert(resolved);
    }
    let effective_preferred = if !original_provider_id.is_empty() {
        original_provider_id
    } else {
        failed_selection.preferred_provider_id.as_str()
    };
    let require_chat = opts
        .required_capabilities
        .iter()
        .any(|cap| cap == "text" || cap == "thinking" || cap == "cheap");

    let mut all_candidates = Vec::new();
    for (mref, model) in &authority.models {
        if excluded.contains(mref) {
            continue;
        }
        let m_caps = model.get("capabilities");
        if opts
            .required_capabilities
            .iter()
            .any(|cap| !contains_str(m_caps, cap))
        {
            continue;
        }
        if require_chat {
            let cap_strings: Vec<String> = m_caps
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if is_chat_picker_excluded(&mref.model_id, &cap_strings) {
                continue;
            }
        }
        let m_ctx = model
            .get("context_window")
            .and_then(as_exact_i64)
            .unwrap_or(0);
        if opts.required_context > m_ctx {
            continue;
        }
        let sel = NativeModelSelection {
            model: Some(mref.clone()),
            provider_offering: None,
            preferred_provider_id: effective_preferred.to_owned(),
        };
        let sub = traverse_candidates(authority, &sel, opts, health.as_deref_mut())?;
        all_candidates.extend(sub.candidates);
    }

    let has_verified = all_candidates
        .iter()
        .any(|c| !is_unverified_offering(&c.offering, c.model.as_ref()));
    if has_verified {
        all_candidates.retain(|c| !is_unverified_offering(&c.offering, c.model.as_ref()));
    }
    let has_non_auto_admitted = all_candidates
        .iter()
        .any(|c| !is_auto_admitted_offering(&c.offering));
    if has_non_auto_admitted {
        all_candidates.retain(|c| !is_auto_admitted_offering(&c.offering));
    }

    let mut entries: Vec<CapabilityEntry> = all_candidates
        .iter()
        .map(|cand| candidate_capability_entry(cand, aa, opts.now))
        .collect();
    annotate_pool_dominance(&mut entries, CapabilityGoal::QualityFirst);
    let any_aa = entries.iter().any(|e| e.aa_intelligence.is_some());

    let mut paired: Vec<(CompiledCandidate, CapabilityEntry)> =
        all_candidates.into_iter().zip(entries).collect();
    paired.sort_by(|(a, a_cap), (b, b_cap)| {
        let a_orig =
            if !original_provider_id.is_empty() && a.score.provider_id == original_provider_id {
                0u8
            } else {
                1u8
            };
        let b_orig =
            if !original_provider_id.is_empty() && b.score.provider_id == original_provider_id {
                0u8
            } else {
                1u8
            };
        a_orig
            .cmp(&b_orig)
            .then_with(|| compare_capability(a_cap, b_cap, CapabilityGoal::QualityFirst, any_aa))
            .then_with(|| a.score.latency.total_cmp(&b.score.latency))
            .then_with(|| a.score.cmp_score(&b.score))
    });
    let mut out: Vec<CompiledCandidate> = paired.into_iter().map(|(c, _)| c).collect();
    if let Some(limit) = opts.max_candidates {
        out.truncate(limit);
    }
    Ok(out)
}

/// Compile cross-provider healthy alternative models ranked deterministically by
/// quality, supply channel tier, release recency, observed latency, and
/// effective price — never biasing toward the failed/exhausted provider.
/// Returns deduplicated `CompiledCandidate`s ordered best-first for automatic
/// failover.
pub fn compile_cost_optimal_fallbacks(
    authority: &CompiledAuthority,
    failed_selection: &NativeModelSelection,
    opts: &CompileOptions,
    health: Option<&mut HealthTable>,
    excluded_models: &[ModelRef],
    prefer_cheap_fast: bool,
) -> Result<Vec<CompiledCandidate>, RoutingError> {
    compile_cost_optimal_fallbacks_with_intelligence(
        authority,
        failed_selection,
        opts,
        health,
        excluded_models,
        prefer_cheap_fast,
        None,
    )
}

/// Intelligence-aware variant of [`compile_cost_optimal_fallbacks`] backed by
/// [`crate::capability_rank`] so live AA intelligence, same-lineage version
/// supersession (`gemini-3.8-flash` > `gemini-3.5-flash`), and objective
/// Pareto dominance actively steer failover away from superseded/dominated
/// legacy models.
pub fn compile_cost_optimal_fallbacks_with_intelligence(
    authority: &CompiledAuthority,
    failed_selection: &NativeModelSelection,
    opts: &CompileOptions,
    mut health: Option<&mut HealthTable>,
    excluded_models: &[ModelRef],
    prefer_cheap_fast: bool,
    aa: Option<&AaCapabilitySnapshot>,
) -> Result<Vec<CompiledCandidate>, RoutingError> {
    let mut excluded: BTreeSet<ModelRef> = excluded_models.iter().cloned().collect();
    if let Some(ref mref) = failed_selection.model {
        let resolved = authority
            .resolve_model_ref(mref)
            .unwrap_or_else(|| mref.clone());
        excluded.insert(resolved);
    }

    let require_chat = opts
        .required_capabilities
        .iter()
        .any(|cap| cap == "text" || cap == "thinking" || cap == "cheap");
    let mut all_candidates = Vec::new();
    for (mref, model) in &authority.models {
        if excluded.contains(mref) {
            continue;
        }
        let m_caps = model.get("capabilities");
        if opts
            .required_capabilities
            .iter()
            .any(|cap| !contains_str(m_caps, cap))
        {
            continue;
        }
        if require_chat {
            let cap_strings: Vec<String> = m_caps
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if is_chat_picker_excluded(&mref.model_id, &cap_strings) {
                continue;
            }
        }
        let m_ctx = model
            .get("context_window")
            .and_then(as_exact_i64)
            .unwrap_or(0);
        if opts.required_context > m_ctx {
            continue;
        }
        let sel = NativeModelSelection {
            model: Some(mref.clone()),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let sub = traverse_candidates(authority, &sel, opts, health.as_deref_mut())?;
        all_candidates.extend(sub.candidates);
    }

    // Unsolicited automatic failover discipline: never jump onto unverified or
    // silently auto-admitted offerings while any verified / owner-enabled
    // fallback exists (brand-new users with ONLY auto-admitted offerings still
    // fall back gracefully instead of dead-ending).
    let has_verified = all_candidates
        .iter()
        .any(|c| !is_unverified_offering(&c.offering, c.model.as_ref()));
    if has_verified {
        all_candidates.retain(|c| !is_unverified_offering(&c.offering, c.model.as_ref()));
    }
    let has_non_auto_admitted = all_candidates
        .iter()
        .any(|c| !is_auto_admitted_offering(&c.offering));
    if has_non_auto_admitted {
        all_candidates.retain(|c| !is_auto_admitted_offering(&c.offering));
    }

    let goal = if prefer_cheap_fast {
        CapabilityGoal::ValueFirst
    } else {
        CapabilityGoal::QualityFirst
    };
    let mut entries: Vec<CapabilityEntry> = all_candidates
        .iter()
        .map(|cand| candidate_capability_entry(cand, aa, opts.now))
        .collect();
    annotate_pool_dominance(&mut entries, goal);
    let any_aa = entries.iter().any(|e| e.aa_intelligence.is_some());

    let mut keyed: Vec<(CompiledCandidate, CapabilityEntry)> =
        all_candidates.into_iter().zip(entries).collect();

    keyed.sort_by(|(a, a_cap), (b, b_cap)| {
        compare_capability(a_cap, b_cap, goal, any_aa)
            .then_with(|| a.score.latency.total_cmp(&b.score.latency))
            .then_with(|| a.score.cmp_score(&b.score))
    });

    let deprioritized = failed_selection.preferred_provider_id.trim();
    let mut diversified =
        diversify_fallback_candidates_with_capability(keyed, deprioritized, goal, any_aa);
    if let Some(limit) = opts.max_candidates {
        diversified.truncate(limit);
    }
    Ok(diversified)
}

/// Capability-aware provider diversification backed by [`crate::capability_rank`]:
/// keeps frontier AA-scored models strictly ahead of unscored/superseded/dominated
/// legacy models while interleaving distinct healthy providers round-robin and
/// moving `deprioritized_provider_id` to the tail.
pub fn diversify_fallback_candidates_with_intelligence(
    candidates: Vec<CompiledCandidate>,
    deprioritized_provider_id: &str,
    goal: CapabilityGoal,
    aa: Option<&AaCapabilitySnapshot>,
    now_secs: f64,
) -> Vec<CompiledCandidate> {
    if candidates.len() <= 1 {
        return candidates;
    }
    let mut entries: Vec<CapabilityEntry> = candidates
        .iter()
        .map(|cand| candidate_capability_entry(cand, aa, now_secs))
        .collect();
    annotate_pool_dominance(&mut entries, goal);
    let any_aa = entries.iter().any(|e| e.aa_intelligence.is_some());
    let paired: Vec<(CompiledCandidate, CapabilityEntry)> =
        candidates.into_iter().zip(entries).collect();
    diversify_fallback_candidates_with_capability(paired, deprioritized_provider_id, goal, any_aa)
}

fn diversify_fallback_candidates_with_capability(
    candidates: Vec<(CompiledCandidate, CapabilityEntry)>,
    deprioritized_provider_id: &str,
    goal: CapabilityGoal,
    any_aa_in_pool: bool,
) -> Vec<CompiledCandidate> {
    if candidates.len() <= 1 {
        return candidates.into_iter().map(|(c, _)| c).collect();
    }
    let deprioritized = deprioritized_provider_id.trim();

    type BucketKey = (bool, bool, bool, u8, u64, u8);
    type Slots = IndexMap<String, Vec<CompiledCandidate>>;
    type Providers = IndexMap<String, Slots>;

    let model_slot_key = |c: &CompiledCandidate| -> String {
        if let Some(m) = c.model.as_ref() {
            let cid = py_text_or_empty(m.get("creator_id"));
            let mid = py_text_or_empty(m.get("model_id"));
            if !mid.is_empty() {
                return format!("{cid}/{mid}");
            }
        }
        py_text_or_empty(c.offering.get("offering_id"))
    };

    let count = candidates.len();
    let mut other = IndexMap::<BucketKey, Providers>::new();
    let mut failed = IndexMap::<BucketKey, Providers>::new();
    for (candidate, cap) in candidates {
        let provider = &candidate.score.provider_id;
        let buckets = if !deprioritized.is_empty() && provider == deprioritized {
            &mut failed
        } else {
            &mut other
        };
        let bucket = cap.diversity_bucket_key(goal, any_aa_in_pool);
        buckets
            .entry(bucket)
            .or_default()
            .entry(provider.clone())
            .or_default()
            .entry(model_slot_key(&candidate))
            .or_insert_with(|| Vec::with_capacity(1))
            .push(candidate);
    }

    let mut out = Vec::with_capacity(count);
    for providers in other.into_values().chain(failed.into_values()) {
        let mut active: VecDeque<_> = providers.into_values().map(IndexMap::into_values).collect();
        while let Some(mut slots) = active.pop_front() {
            if let Some(group) = slots.next() {
                out.extend(group);
                if slots.len() > 0 {
                    active.push_back(slots);
                }
            }
        }
    }
    out
}

/// Deterministically reorder ranked fallback candidates to diversify across
/// distinct upstream providers (`provider_id`):
/// 1. Candidates on providers other than `deprioritized_provider_id` precede
///    candidates on `deprioritized_provider_id` (so a 429/quota exhaustion on
///    provider X jumps straight to another source instead of trying other models
///    on X first, while keeping X's models as a tail fallback for model-specific
///    failures when no other source remains).
/// 2. Within each ranking bucket (by `channel_tier` when `group_by_channel_tier`
///    is true, otherwise by `(quality_rank, channel_tier)` in the order buckets
///    first appear), distinct providers are interleaved round-robin in order of
///    each provider's best-ranked candidate while preserving each provider's own
///    internal rank order.
pub fn diversify_fallback_candidates(
    candidates: Vec<CompiledCandidate>,
    deprioritized_provider_id: &str,
    group_by_channel_tier: bool,
) -> Vec<CompiledCandidate> {
    if candidates.len() <= 1 {
        return candidates;
    }
    let deprioritized = deprioritized_provider_id.trim();

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum BucketKey {
        Tier(bool, u8),
        QualityAndTier(bool, u64, u8),
    }

    // Each index retains first appearance in the already ranked input.
    type Slots = IndexMap<String, Vec<CompiledCandidate>>;
    type Providers = IndexMap<String, Slots>;

    let bucket_of = |c: &CompiledCandidate| -> BucketKey {
        let speed_premium = candidate_is_speed_premium(c);
        if group_by_channel_tier {
            BucketKey::Tier(speed_premium, c.score.channel_tier)
        } else {
            let qual = c
                .model
                .as_ref()
                .and_then(|m| py_float_or_zero(m.get("quality_rank")).ok())
                .unwrap_or(0.0);
            let normalized = if qual == 0.0 { 0.0 } else { qual };
            BucketKey::QualityAndTier(speed_premium, normalized.to_bits(), c.score.channel_tier)
        }
    };

    let model_slot_key = |c: &CompiledCandidate| -> String {
        if let Some(m) = c.model.as_ref() {
            let cid = py_text_or_empty(m.get("creator_id"));
            let mid = py_text_or_empty(m.get("model_id"));
            if !mid.is_empty() {
                return format!("{cid}/{mid}");
            }
        }
        py_text_or_empty(c.offering.get("offering_id"))
    };

    let count = candidates.len();
    let mut other = IndexMap::<BucketKey, Providers>::new();
    let mut failed = IndexMap::<BucketKey, Providers>::new();
    for candidate in candidates {
        let provider = &candidate.score.provider_id;
        let buckets = if !deprioritized.is_empty() && provider == deprioritized {
            &mut failed
        } else {
            &mut other
        };
        buckets
            .entry(bucket_of(&candidate))
            .or_default()
            .entry(provider.clone())
            .or_default()
            .entry(model_slot_key(&candidate))
            .or_insert_with(|| Vec::with_capacity(1))
            .push(candidate);
    }

    let mut out = Vec::with_capacity(count);
    for providers in other.into_values().chain(failed.into_values()) {
        let mut active: VecDeque<_> = providers.into_values().map(IndexMap::into_values).collect();
        while let Some(mut slots) = active.pop_front() {
            if let Some(group) = slots.next() {
                out.extend(group);
                if slots.len() > 0 {
                    active.push_back(slots);
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "traversal_tests.rs"]
mod tests;
