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
/// one offering, falling back from `offering.actual_pricing` to official
/// `model.list_pricing`, and returning `0.0` ONLY when explicitly declared free
/// (`free_tier: true` / `service_tier: "free"`).
///
/// Missing/unknown pricing returns `f64::INFINITY` so unpriced models (such as
/// freshly discovered `-fast` variants lacking published rates) are NEVER
/// treated as `$0.0` free models cheaper than priced standard models.
pub fn effective_candidate_price(
    offering: &Map<String, Value>,
    model: Option<&Value>,
) -> Result<f64, RoutingError> {
    if let Some(sum) = extract_pricing_sum(offering.get("actual_pricing"))? {
        return Ok(sum);
    }
    if let Some(sum) = extract_pricing_sum(model.and_then(|m| m.get("list_pricing")))? {
        return Ok(sum);
    }
    if offering.get("free_tier").and_then(Value::as_bool) == Some(true)
        || offering.get("service_tier").and_then(Value::as_str) == Some("free")
    {
        return Ok(0.0);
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
                } else {
                    vec![(String::new(), false)]
                };

                for (account_id, account_default) in accounts {
                    let scoped_account_id = if account_fingerprints.is_empty() {
                        String::new()
                    } else {
                        account_id.clone()
                    };
                    let (unavailable, health_penalty, health_reasons) = match health.as_deref_mut()
                    {
                        Some(h) => h.candidate_state(
                            &provider_id,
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
mod tests {
    use super::*;
    use crate::domain::ProviderOfferingRef;
    use crate::health::HealthTarget;

    fn make_score() -> CandidateScore {
        CandidateScore {
            preferred_rank: 1,
            offering_priority: 10,
            health_penalty: 0.0,
            channel_tier: 1,
            cache_rank: 1,
            connection_priority: 10,
            deployment_priority: 10,
            latency: 100.0,
            price_score: 5.0,
            provider_id: "p2".into(),
            deployment_id: "d2".into(),
            credential_id: "k2".into(),
            quota_rank: 1,
            account_default_rank: 1,
            account_id: "a2".into(),
        }
    }

    #[test]
    fn account_quota_rank_and_pricing_filters_enforce_reset_and_budget_boundaries() {
        // Missing/empty snapshot is healthy rank 0.
        assert_eq!(account_quota_rank_val(None, 1000.0).unwrap(), (false, 0));
        assert_eq!(
            account_quota_rank_val(Some(&json!({})), 1000.0).unwrap(),
            (false, 0)
        );

        // Exhausted window (100% used) whose reset is in the future marks exhausted=true.
        let exhausted = json!({
            "captured_at": 900.0,
            "primary": {"used_percent": 100.0, "resets_at": 2000.0, "window_minutes": 300},
        });
        let (is_ex, rank_ex) = account_quota_rank_val(Some(&exhausted), 1000.0).unwrap();
        assert!(is_ex);
        assert!(rank_ex >= 1);

        // Once now >= resets_at, the expired window is no longer exhausted.
        assert_eq!(
            account_quota_rank_val(Some(&exhausted), 2000.0).unwrap(),
            (false, 0)
        );

        // Pricing filters: uncapped passes even without actual_pricing.
        assert!(pricing_allowed_val(&json!({}), None, None, "USD").unwrap());
        assert!(!pricing_allowed_val(&json!({}), Some(10.0), None, "USD").unwrap());

        let offering = json!({
            "actual_pricing": {"currency": "USD", "input": 3.0, "output": 15.0}
        });
        assert!(pricing_allowed_val(&offering, Some(3.0), Some(15.0), "USD").unwrap());
        assert!(!pricing_allowed_val(&offering, Some(2.99), None, "USD").unwrap());
        assert!(!pricing_allowed_val(&offering, None, Some(14.99), "USD").unwrap());
        assert!(!pricing_allowed_val(&offering, Some(100.0), None, "CNY").unwrap());
    }

    #[test]
    fn credential_authorization_enforces_connection_model_wire_pending_and_revoked_codex_grants() {
        let empty_rev = BTreeMap::new();
        let api_cred = json!({
            "credential_id": "k1",
            "kind": "api_key",
            "authorization": {
                "connection_ids": ["c1"],
                "models": [
                    {"creator_id": "openai", "model_id": "gpt-5", "excluded_wire_model_ids": ["gpt-5-blocked"]}
                ],
                "offering_ids": ["off-pending-ok"],
            }
        });

        assert_eq!(
            credential_authorization_val(
                &api_cred,
                "c-other",
                Some(("openai", "gpt-5")),
                "gpt-5",
                &empty_rev
            )
            .unwrap(),
            (Some("credential_connection_denied".to_owned()), Vec::new())
        );
        assert_eq!(
            credential_authorization_val(
                &api_cred,
                "c1",
                Some(("openai", "gpt-5")),
                "gpt-5",
                &empty_rev
            )
            .unwrap(),
            (None, Vec::new())
        );
        assert_eq!(
            credential_authorization_val(
                &api_cred,
                "c1",
                Some(("openai", "gpt-5")),
                "gpt-5-blocked",
                &empty_rev
            )
            .unwrap(),
            (Some("credential_wire_denied".to_owned()), Vec::new())
        );
        assert_eq!(
            credential_authorization_val(
                &api_cred,
                "c1",
                Some(("anthropic", "claude")),
                "claude",
                &empty_rev
            )
            .unwrap(),
            (Some("credential_model_denied".to_owned()), Vec::new())
        );

        // Pending offerings check offering_ids when present.
        assert_eq!(
            credential_authorization_for_offering_val(
                &api_cred,
                "c1",
                None,
                "off-pending-ok",
                "w",
                &empty_rev
            )
            .unwrap(),
            (None, Vec::new())
        );
        assert_eq!(
            credential_authorization_for_offering_val(
                &api_cred,
                "c1",
                None,
                "off-pending-denied",
                "w",
                &empty_rev
            )
            .unwrap(),
            (Some("credential_model_denied".to_owned()), Vec::new())
        );

        // Scoped Codex OAuth grants return sorted account fingerprints and enforce revocation_history.
        let oauth_cred = json!({
            "credential_id": "k-codex",
            "kind": "oauth",
            "authorization": {
                "connection_ids": ["c1"],
                "models": [],
                "codex_account_grants": {
                    "fp-z": [{"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-codex"}],
                    "fp-a": [{"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-codex"}],
                }
            }
        });
        assert_eq!(
            credential_authorization_val(
                &oauth_cred,
                "c1",
                Some(("openai", "gpt-5")),
                "gpt-5-codex",
                &empty_rev
            )
            .unwrap(),
            (None, vec!["fp-a".to_owned(), "fp-z".to_owned()])
        );
        // Pending offering denied when codex_account_grants is present.
        assert_eq!(
            credential_authorization_for_offering_val(
                &oauth_cred,
                "c1",
                None,
                "off-p",
                "w",
                &empty_rev
            )
            .unwrap(),
            (Some("credential_model_denied".to_owned()), Vec::new())
        );

        // Revoked wire blocks scoped OAuth grant.
        let mut rev_wire = BTreeMap::new();
        rev_wire.insert(
            (
                "k-codex".to_owned(),
                "openai".to_owned(),
                "gpt-5".to_owned(),
            ),
            json!({"model_revoked": false, "excluded_wire_model_ids": ["gpt-5-codex"]}),
        );
        assert_eq!(
            credential_authorization_val(
                &oauth_cred,
                "c1",
                Some(("openai", "gpt-5")),
                "gpt-5-codex",
                &rev_wire
            )
            .unwrap(),
            (Some("credential_wire_denied".to_owned()), Vec::new())
        );

        // Revoked model blocks scoped OAuth grant.
        let mut rev_model = BTreeMap::new();
        rev_model.insert(
            (
                "k-codex".to_owned(),
                "openai".to_owned(),
                "gpt-5".to_owned(),
            ),
            json!({"model_revoked": true, "excluded_wire_model_ids": []}),
        );
        assert_eq!(
            credential_authorization_val(
                &oauth_cred,
                "c1",
                Some(("openai", "gpt-5")),
                "gpt-5-codex",
                &rev_model
            )
            .unwrap(),
            (Some("credential_model_denied".to_owned()), Vec::new())
        );
    }

    #[test]
    fn candidate_score_comparator_breaks_ties_deterministically_across_all_15_fields() {
        let base = make_score();
        let mut better_variants: Vec<(&str, CandidateScore)> = Vec::new();

        macro_rules! push_better {
            ($label:expr, $field:ident, $val:expr) => {{
                let mut s = base.clone();
                s.$field = $val;
                better_variants.push(($label, s));
            }};
        }
        push_better!("preferred_rank", preferred_rank, 0);
        push_better!("offering_priority", offering_priority, 1);
        push_better!("health_penalty", health_penalty, -1.0);
        push_better!("channel_tier", channel_tier, 0);
        push_better!("cache_rank", cache_rank, 0);
        push_better!("connection_priority", connection_priority, 1);
        push_better!("deployment_priority", deployment_priority, 1);
        push_better!("latency", latency, 50.0);
        push_better!("price_score", price_score, 1.0);
        push_better!("provider_id", provider_id, "p1".into());
        push_better!("deployment_id", deployment_id, "d1".into());
        push_better!("credential_id", credential_id, "k1".into());
        push_better!("quota_rank", quota_rank, 0);
        push_better!("account_default_rank", account_default_rank, 0);
        push_better!("account_id", account_id, "a1".into());

        // Each single-field improvement sorts strictly Less than base.
        for (label, better) in &better_variants {
            assert_eq!(
                better.cmp_score(&base),
                Ordering::Less,
                "field {label} did not break tie"
            );
            assert_eq!(base.cmp_score(better), Ordering::Greater);
        }
        // Earlier fields strictly outrank later fields when opposing each other.
        for i in 0..better_variants.len() - 1 {
            let (hi_name, ref hi) = better_variants[i];
            let (lo_name, ref lo) = better_variants[i + 1];
            assert_eq!(
                hi.cmp_score(lo),
                Ordering::Less,
                "{hi_name} must outrank {lo_name}"
            );
        }
        assert_eq!(base.cmp_score(&base), Ordering::Equal);
    }

    fn traversal_authority() -> CompiledAuthority {
        CompiledAuthority::from_normalized(json!({
            "revision": 5,
            "contract_version": "tofu.model-routing/v2",
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "anthropic", "name": "Anthropic"},
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5", "capabilities": ["chat", "vision"], "context_window": 128000, "quality_rank": 90},
                {"creator_id": "anthropic", "model_id": "claude-4", "capabilities": ["chat"], "context_window": 200000, "quality_rank": 95},
            ],
            "providers": [
                {"provider_id": "openai", "name": "OpenAI", "scope": "public"},
                {"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"},
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oa", "provider_id": "openai", "enabled": true},
                {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true},
            ],
            "connections": [
                {"connection_id": "c-oa", "provider_access_id": "pa-oa", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "priority": 1, "enabled": true},
                {"connection_id": "c-or", "provider_access_id": "pa-or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai", "priority": 1, "enabled": true},
            ],
            "credentials": [
                {
                    "credential_id": "k-oa-1",
                    "provider_access_id": "pa-oa",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "mrs_oa1",
                    "authorization": {
                        "connection_ids": ["c-oa"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-5"}]
                    }
                },
                {
                    "credential_id": "k-oa-2",
                    "provider_access_id": "pa-oa",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "mrs_oa2",
                    "authorization": {
                        "connection_ids": ["c-oa"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-5"}]
                    }
                },
                {
                    "credential_id": "k-or-1",
                    "provider_access_id": "pa-or",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "mrs_or1",
                    "authorization": {
                        "connection_ids": ["c-or"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-5"},
                            {"creator_id": "anthropic", "model_id": "claude-4"}
                        ]
                    }
                },
            ],
            "offerings": [
                {
                    "offering_id": "off-oa-gpt5",
                    "provider_access_id": "pa-oa",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-5"},
                    "capabilities": ["chat", "vision"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 2,
                    "actual_pricing": {"currency": "USD", "input": 5.0, "output": 15.0}
                },
                {
                    "offering_id": "off-or-gpt5",
                    "provider_access_id": "pa-or",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-5"},
                    "capabilities": ["chat", "vision"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 1,
                    "actual_pricing": {"currency": "USD", "input": 2.0, "output": 8.0}
                },
                {
                    "offering_id": "off-or-claude",
                    "provider_access_id": "pa-or",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "anthropic", "model_id": "claude-4"},
                    "capabilities": ["chat"],
                    "context_window": 200000,
                    "enabled": true,
                    "stale": false,
                    "priority": 1,
                    "actual_pricing": {"currency": "USD", "input": 3.0, "output": 15.0}
                },
            ],
            "deployments": [
                {"deployment_id": "d-oa-gpt5", "offering_id": "off-oa-gpt5", "connection_id": "c-oa", "wire_model_id": "gpt-5", "priority": 1},
                {"deployment_id": "d-or-gpt5", "offering_id": "off-or-gpt5", "connection_id": "c-or", "wire_model_id": "openai/gpt-5", "priority": 1},
                {"deployment_id": "d-or-claude", "offering_id": "off-or-claude", "connection_id": "c-or", "wire_model_id": "anthropic/claude-4", "priority": 1},
            ],
            "revocation_history": [],
        }))
        .unwrap()
    }

    #[test]
    fn unused_account_and_connection_values_are_not_validated_during_traversal() {
        let mut auth = traversal_authority();
        auth.document["subscription_accounts"] = json!([{"expires_at": "invalid"}]);
        auth.connections.get_mut("c-oa").unwrap()["latency_ms"] = json!("invalid");
        let sel = NativeModelSelection {
            model: Some(ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-5".into(),
            }),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let mut opts = CompileOptions::default();
        opts.excluded_credential_ids
            .extend(["k-oa-1".to_owned(), "k-oa-2".to_owned()]);
        let result = traverse_candidates(&auth, &sel, &opts, None).unwrap();
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].score.provider_id, "openrouter");
        opts.excluded_credential_ids.clear();
        assert!(traverse_candidates(&auth, &sel, &opts, None).is_err());
    }

    #[test]
    fn compile_candidates_and_fallbacks_enforce_preference_health_witness_and_quality_order() {
        let auth = traversal_authority();
        let sel = NativeModelSelection {
            model: Some(ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-5".into(),
            }),
            provider_offering: None,
            preferred_provider_id: "openai".into(),
        };

        // Preferred provider outranks openrouter despite higher priority number;
        // one_authorization_witness emits only 1 credential per deployment; track_credential_checks records checks.
        let mut opts = CompileOptions {
            required_capabilities: vec!["chat".into()],
            required_context: 64_000,
            one_authorization_witness: true,
            track_credential_checks: true,
            cache_affinity_connection_id: "c-oa".into(),
            health_now: Some(1000.0),
            ..Default::default()
        };
        let mut health = HealthTable::new(64, 600.0);
        let out = compile_candidates(&auth, &sel, &opts, Some(&mut health)).unwrap();
        assert_eq!(out.candidates.len(), 2);
        assert_eq!(out.candidates[0].score.provider_id, "openai");
        assert_eq!(out.candidates[0].score.credential_id, "k-oa-1");
        assert!(out.candidates[0]
            .selection_reasons
            .iter()
            .any(|r| r == "cache_affinity"));
        assert_eq!(out.candidates[1].score.provider_id, "openrouter");
        assert_eq!(out.credential_checks.len(), 2);

        // Cooldown on openai deployment filters it out with health_unavailable rejection.
        health.record_failure(
            HealthTarget::new("deployment", "d-oa-gpt5", ""),
            "upstream_500",
            Some(120.0),
            1000.0,
        );
        opts.one_authorization_witness = false;
        let out_unhealthy = compile_candidates(&auth, &sel, &opts, Some(&mut health)).unwrap();
        assert_eq!(out_unhealthy.candidates.len(), 1);
        assert_eq!(out_unhealthy.candidates[0].score.provider_id, "openrouter");
        assert_eq!(out_unhealthy.rejections.get("health_unavailable"), Some(&2));

        // Protocol filter & price cap filter out mismatched offerings with explicit rejection reasons.
        let filtered = compile_candidates(
            &auth,
            &sel,
            &CompileOptions {
                required_protocols: vec!["openai_responses".into()],
                max_input_price: Some(4.0),
                price_currency: "USD".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(filtered.candidates.is_empty());
        assert_eq!(filtered.rejections.get("pricing_policy_denied"), Some(&1));
        assert_eq!(filtered.rejections.get("protocol_mismatch"), Some(&1));

        // compile_fallbacks excludes the failed model and returns claude-4 ranked by quality_rank.
        let fallbacks = compile_fallbacks(
            &auth,
            &sel,
            &CompileOptions {
                required_capabilities: vec!["chat".into()],
                required_context: 100_000,
                ..Default::default()
            },
            None,
            "openrouter",
            &[],
        )
        .unwrap();
        assert_eq!(fallbacks.len(), 1);
        assert_eq!(fallbacks[0].score.provider_id, "openrouter");
        assert_eq!(fallbacks[0].model.as_ref().unwrap()["model_id"], "claude-4");

        // Provider-scoped offering selection returns only that offering.
        let scoped = compile_candidates(
            &auth,
            &NativeModelSelection {
                model: None,
                provider_offering: Some(ProviderOfferingRef {
                    provider_id: "openrouter".into(),
                    offering_id: "off-or-claude".into(),
                }),
                preferred_provider_id: "openrouter".into(),
            },
            &CompileOptions::default(),
            None,
        )
        .unwrap();
        assert_eq!(scoped.candidates.len(), 1);
        assert_eq!(
            scoped.candidates[0].offering["offering_id"],
            "off-or-claude"
        );
    }

    #[test]
    fn cost_optimal_fallbacks_skip_multi_day_exhausted_credential_and_rank_healthy_supply() {
        let auth = traversal_authority();
        let now_s = 1_797_316_800.0_f64; // 2026-12-15T06:40:00Z
        let nine_days_later_s = 1_798_128_000.0_f64; // 2026-12-24T16:00:00Z
        let mut health = HealthTable::new(1024, 3600.0);
        // Circuit-break OpenAI credential for 9 full days (must NOT be capped at 24h ttl_seconds).
        health.record_unavailable_until(
            HealthTarget::new("credential", "k-oa-1", ""),
            "insufficient_quota",
            nine_days_later_s,
            now_s,
        );
        // 5 days later: OpenAI credential must STILL be unavailable!
        let five_days_later_s = now_s + 5.0 * 86_400.0;
        let opts = CompileOptions {
            required_capabilities: vec!["chat".into()],
            required_context: 100_000,
            now: five_days_later_s,
            ..Default::default()
        };
        let sel = NativeModelSelection {
            model: Some(ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-5".into(),
            }),
            provider_offering: None,
            preferred_provider_id: "openai".into(),
        };
        let fallbacks =
            compile_cost_optimal_fallbacks(&auth, &sel, &opts, Some(&mut health), &[], false)
                .unwrap();
        assert_eq!(fallbacks.len(), 1);
        assert_eq!(fallbacks[0].score.provider_id, "openrouter");
        assert_eq!(fallbacks[0].model.as_ref().unwrap()["model_id"], "claude-4");

        // After exact reset time passes, credential recovers automatically.
        let after_reset_opts = CompileOptions {
            required_capabilities: vec!["chat".into()],
            required_context: 100_000,
            now: nine_days_later_s + 1.0,
            ..Default::default()
        };
        let same_model =
            compile_candidates(&auth, &sel, &after_reset_opts, Some(&mut health)).unwrap();
        assert!(
            same_model
                .candidates
                .iter()
                .any(|c| c.score.credential_id == "k-oa-1"),
            "credential should be admissible once exact upstream reset passes"
        );
    }

    #[test]
    fn diversify_fallback_candidates_deprioritizes_failed_provider_and_interleaves_others() {
        let make_cand = |provider: &str, model: &str, tier: u8, qual: f64| -> CompiledCandidate {
            let mut score = make_score();
            score.provider_id = provider.into();
            score.channel_tier = tier;
            score.deployment_id = format!("d-{provider}-{model}");
            CompiledCandidate {
                model: Some(json!({
                    "creator_id": "c",
                    "model_id": model,
                    "quality_rank": qual,
                })),
                provider: json!({"provider_id": provider}),
                provider_access: json!({}),
                offering: json!({"offering_id": format!("off-{provider}-{model}")}),
                deployment: json!({"deployment_id": format!("d-{provider}-{model}")}),
                connection: json!({}),
                credential: json!({}),
                score,
                selection_reasons: Vec::new(),
                codex_account_fingerprints: Vec::new(),
                subscription_account_id: String::new(),
            }
        };

        // A second deployment of the first model keeps the same turn even
        // when another model of that provider intervenes in rank order.
        let mut duplicate = make_cand("a", "first", 0, -0.0);
        duplicate.score.deployment_id = "second-deployment".into();
        let ranked = vec![
            make_cand("a", "first", 0, 0.0),
            make_cand("a", "next", 0, 0.0),
            make_cand("b", "first", 0, 0.0),
            make_cand("b", "different-quality", 0, 1.0),
            duplicate,
            make_cand("b", "last", 0, 0.0),
        ];
        let out = diversify_fallback_candidates(ranked, "", false);
        assert_eq!(
            out.iter()
                .map(|c| c.score.deployment_id.as_str())
                .collect::<Vec<_>>(),
            [
                "d-a-first",
                "second-deployment",
                "d-b-first",
                "d-a-next",
                "d-b-last",
                "d-b-different-quality"
            ]
        );

        let input = vec![
            make_cand("bailian_token_plan", "qwen-a", 0, 50.0),
            make_cand("bailian_token_plan", "qwen-b", 0, 50.0),
            make_cand("oauth_codex", "gpt-a", 0, 50.0),
            make_cand("oauth_codex", "gpt-b", 0, 50.0),
            make_cand("opencode_go", "ds-a", 0, 50.0),
            make_cand("sub_credit_codex", "gpt-credit", 1, 50.0),
        ];

        let out = diversify_fallback_candidates(input, "bailian_token_plan", true);
        let labels: Vec<String> = out
            .iter()
            .map(|c| {
                format!(
                    "{}:{}",
                    c.score.provider_id,
                    c.model.as_ref().unwrap()["model_id"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "oauth_codex:gpt-a",
                "opencode_go:ds-a",
                "oauth_codex:gpt-b",
                "sub_credit_codex:gpt-credit",
                "bailian_token_plan:qwen-a",
                "bailian_token_plan:qwen-b",
            ]
        );
    }

    #[test]
    fn oauth_codex_live_grants_authorize_gpt_6_3_astra_alongside_scoped_accounts() {
        let empty_rev: BTreeMap<(String, String, String), Value> = BTreeMap::new();
        // A live-reconciled `authorization.models` grant authorizes newly launched
        // models (e.g. `gpt-6.3-astra`) even when a historical `codex_account_grants`
        // map only recorded older models, while account-scoped entries still bind
        // their specific accounts and revocations remain enforced.
        let scoped_with_live_astra = json!({
            "credential_id": "k-codex",
            "kind": "oauth",
            "authorization": {
                "connection_ids": ["c-codex"],
                "models": [
                    {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                    {"creator_id": "openai", "model_id": "gpt-6-luna"}
                ],
                "codex_account_grants": {
                    "fp-account": [
                        {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                    ]
                }
            }
        });
        assert_eq!(
            credential_authorization_val(
                &scoped_with_live_astra,
                "c-codex",
                Some(("openai", "gpt-6.3-astra")),
                "gpt-6.3-astra",
                &empty_rev
            )
            .unwrap(),
            (None, Vec::new())
        );
        assert_eq!(
            credential_authorization_val(
                &scoped_with_live_astra,
                "c-codex",
                Some(("openai", "gpt-6-luna")),
                "gpt-6-luna",
                &empty_rev
            )
            .unwrap(),
            (None, vec!["fp-account".to_owned()])
        );
        // Unlisted model stays denied.
        assert_eq!(
            credential_authorization_val(
                &scoped_with_live_astra,
                "c-codex",
                Some(("openai", "gpt-9-unlisted")),
                "gpt-9-unlisted",
                &empty_rev
            )
            .unwrap(),
            (Some("credential_model_denied".to_owned()), Vec::new())
        );

        // Both native oauth_codex (subscription) and sub_credit_codex (API key)
        // remain eligible for gpt-6.3-astra, with subscription tier ranked first.
        let authority = CompiledAuthority::from_normalized(json!({
            "revision": 5,
            "contract_version": "tofu.model-routing/v2",
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text"], "context_window": 1050000, "quality_rank": 90},
                {"creator_id": "openai", "model_id": "gpt-6-luna", "capabilities": ["text"], "context_window": 1050000, "quality_rank": 80}
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "owner"},
                {"provider_id": "sub_credit_codex", "name": "ChatGPT (Codex) API", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true},
                {"provider_access_id": "pa-credit", "provider_id": "sub_credit_codex", "enabled": true}
            ],
            "connections": [
                {"connection_id": "c-codex", "provider_access_id": "pa-codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "priority": 10, "enabled": true},
                {"connection_id": "c-credit", "provider_access_id": "pa-credit", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "priority": 10, "enabled": true}
            ],
            "credentials": [
                {
                    "credential_id": "k-codex",
                    "provider_access_id": "pa-codex",
                    "kind": "oauth",
                    "enabled": true,
                    "secret_reference": "oauth_codex",
                    "authorization": {
                        "connection_ids": ["c-codex"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}],
                        "codex_account_grants": {
                            "fp-account": [
                                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "wire_model_id": "gpt-6.3-astra"},
                                {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                            ]
                        }
                    }
                },
                {
                    "credential_id": "k-credit",
                    "provider_access_id": "pa-credit",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "mrs_credit",
                    "authorization": {
                        "connection_ids": ["c-credit"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                            {"creator_id": "openai", "model_id": "gpt-6-luna"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-codex-astra", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 100},
                {"offering_id": "off-codex-luna", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6-luna"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 100},
                {"offering_id": "off-credit-astra", "provider_access_id": "pa-credit", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 100}
            ],
            "subscription_accounts": [
                {"account_id": "acct-luna", "provider": "codex", "subject_fingerprint": "fp-account", "is_default": true, "expires_at": 1900000000.0}
            ],
            "deployments": [
                {"deployment_id": "d-codex-astra", "offering_id": "off-codex-astra", "connection_id": "c-codex", "wire_model_id": "gpt-6.3-astra", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-codex-luna", "offering_id": "off-codex-luna", "connection_id": "c-codex", "wire_model_id": "gpt-6-luna", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-credit-astra", "offering_id": "off-credit-astra", "connection_id": "c-credit", "wire_model_id": "gpt-6.3-astra", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"}
            ]
        })).expect("compiled authority");
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            now: 1_800_000_000.0,
            ..Default::default()
        };
        let astra_sel = NativeModelSelection {
            model: Some(crate::domain::ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-6.3-astra".into(),
            }),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let out = traverse_candidates(&authority, &astra_sel, &opts, None).unwrap();
        assert_eq!(out.candidates.len(), 2, "{:?}", out.candidates);
        assert_eq!(out.candidates[0].score.provider_id, "oauth_codex");
        assert_eq!(out.candidates[1].score.provider_id, "sub_credit_codex");

        let luna_sel = NativeModelSelection {
            model: Some(crate::domain::ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-6-luna".into(),
            }),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let luna = traverse_candidates(&authority, &luna_sel, &opts, None).unwrap();
        assert_eq!(luna.candidates.len(), 1);
        assert_eq!(luna.candidates[0].score.provider_id, "oauth_codex");
        assert_eq!(luna.candidates[0].score.account_id, "acct-luna");
    }

    #[test]
    fn cost_optimal_fallbacks_exclude_auxiliary_unverified_and_auto_admitted_when_owner_supply_exists(
    ) {
        let authority = CompiledAuthority::from_normalized(json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "zhipu", "name": "Zhipu"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5.4", "display_name": "GPT-5.4", "capabilities": ["text"], "context_window": 256_000, "quality_rank": 90.0},
                {"creator_id": "google", "model_id": "gemini-3.5-pro", "display_name": "Gemini 3.5 Pro", "capabilities": ["text"], "context_window": 1_000_000, "quality_rank": 85.0},
                {"creator_id": "zhipu", "model_id": "glm-5.3-fast", "display_name": "GLM-5.3 Fast", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0},
                {"creator_id": "google", "model_id": "gemini-2.5-computer-use-preview-10-2025", "display_name": "Computer Use", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0},
                {"creator_id": "openai", "model_id": "gpt-6-luna-decision", "display_name": "Decision", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0},
                {"creator_id": "zhipu", "model_id": "mystery-model", "display_name": "Mystery", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0, "metadata_provenance": "unverified"}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-1", "provider_access_id": "pa-1", "base_url": "https://api.example.com/v1", "protocol": "openai_chat", "enabled": true, "priority": 10}
            ],
            "credentials": [
                {
                    "credential_id": "k-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "secret_reference": "s-1",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-1"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-5.4"},
                            {"creator_id": "google", "model_id": "gemini-3.5-pro"},
                            {"creator_id": "zhipu", "model_id": "glm-5.3-fast"},
                            {"creator_id": "google", "model_id": "gemini-2.5-computer-use-preview-10-2025"},
                            {"creator_id": "openai", "model_id": "gpt-6-luna-decision"},
                            {"creator_id": "zhipu", "model_id": "mystery-model"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-main", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["text"], "context_window": 256_000, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "off-owner", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-pro"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "enablement_source": "owner_explicit", "stale": false, "priority": 20},
                {"offering_id": "off-auto", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "glm-5.3-fast"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "enablement_source": "auto_admitted", "stale": false, "priority": 1},
                {"offering_id": "off-cu", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-2.5-computer-use-preview-10-2025"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 1},
                {"offering_id": "off-dec", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6-luna-decision"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 1},
                {"offering_id": "off-unv", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "mystery-model"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "metadata_provenance": "unverified", "stale": false, "priority": 1}
            ],
            "deployments": [
                {"deployment_id": "d-main", "offering_id": "off-main", "connection_id": "c-1", "wire_model_id": "gpt-5.4", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-owner", "offering_id": "off-owner", "connection_id": "c-1", "wire_model_id": "gemini-3.5-pro", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-auto", "offering_id": "off-auto", "connection_id": "c-1", "wire_model_id": "glm-5.3-fast", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-cu", "offering_id": "off-cu", "connection_id": "c-1", "wire_model_id": "gemini-2.5-computer-use-preview-10-2025", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-dec", "offering_id": "off-dec", "connection_id": "c-1", "wire_model_id": "gpt-6-luna-decision", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "d-unv", "offering_id": "off-unv", "connection_id": "c-1", "wire_model_id": "mystery-model", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"}
            ]
        })).expect("compiled authority");
        let failed = NativeModelSelection {
            model: Some(crate::domain::ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-5.4".into(),
            }),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            now: 1_800_000_000.0,
            ..Default::default()
        };
        let ranked =
            compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], false).unwrap();
        let ids: Vec<&str> = ranked
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(ids, vec!["gemini-3.5-pro"]);

        // Brand-new user safety: if the only remaining non-excluded fallback is
        // `auto_admitted` (excluding `gemini-3.5-pro`), failover still succeeds
        // on `glm-5.3-fast` while continuing to exclude auxiliary/unverified rows.
        let excluded_owner = [crate::domain::ModelRef {
            creator_id: "google".into(),
            model_id: "gemini-3.5-pro".into(),
        }];
        let only_auto = compile_cost_optimal_fallbacks(
            &authority,
            &failed,
            &opts,
            None,
            &excluded_owner,
            false,
        )
        .unwrap();
        let auto_ids: Vec<&str> = only_auto
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(auto_ids, vec!["glm-5.3-fast"]);
    }

    #[test]
    fn cost_optimal_fallbacks_prefer_newer_generation_over_cheaper_legacy_model_at_equal_quality() {
        // Reproduces the coordinator failover regression: when equal-quality_rank
        // Gemini models coexist on `sub_credit_antigravity`, general failover
        // (`prefer_cheap_fast = false`) must prefer current-generation models
        // (`gemini-4-neon`, `gemini-4-hydrogen`, `gemini-3.8-flash`) ahead of
        // cheaper legacy `gemini-3.5-flash-lite` (2026-05), while explicit
        // low-cost workloads (`prefer_cheap_fast = true`) still sort by lowest
        // price first and break equal-price ties toward the newer generation.
        let authority = CompiledAuthority::from_normalized(json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "google", "name": "Google"}
            ],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text", "thinking", "cheap"], "context_window": 1_048_576, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-3.5-flash-lite", "display_name": "Gemini 3.5 Flash-Lite", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-3.8-flash", "display_name": "Gemini 3.8 Flash", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-4-hydrogen", "display_name": "Gemini 4 Hydrogen", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-future-preview", "display_name": "Gemini Future Preview", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0, "registration_metadata": {"release_date": "2026-12-20", "checked_at": "2026-12-20", "source_urls": ["https://ai.google.dev"]}}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
                {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/inference/go/openai/v1", "enabled": true, "priority": 100},
                {"connection_id": "c-ag", "provider_access_id": "pa-ag", "protocol": "openai_chat", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "enabled": true, "priority": 100}
            ],
            "credentials": [
                {
                    "credential_id": "k-oc",
                    "provider_access_id": "pa-oc",
                    "kind": "api_key",
                    "secret_reference": "s-oc",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}]
                    }
                },
                {
                    "credential_id": "k-ag",
                    "provider_access_id": "pa-ag",
                    "kind": "api_key",
                    "secret_reference": "s-ag",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-ag"],
                        "models": [
                            {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"},
                            {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                            {"creator_id": "google", "model_id": "gemini-4-hydrogen"},
                            {"creator_id": "google", "model_id": "gemini-4-neon"},
                            {"creator_id": "google", "model_id": "gemini-future-preview"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"offering_id": "off-35-lite", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"}, "capabilities": ["text", "thinking"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.30, "output": 2.49, "currency": "USD"}},
                {"offering_id": "off-38", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text", "thinking"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}},
                {"offering_id": "off-4-h", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-hydrogen"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}},
                {"offering_id": "off-4-n", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 3.00, "output": 15.00, "currency": "USD"}},
                {"offering_id": "off-fut", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-future-preview"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 4.00, "output": 20.00, "currency": "USD"}}
            ],
            "deployments": [
                {"deployment_id": "d-ds", "offering_id": "off-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-35-lite", "offering_id": "off-35-lite", "connection_id": "c-ag", "wire_model_id": "models/gemini-3.5-flash-lite", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-38", "offering_id": "off-38", "connection_id": "c-ag", "wire_model_id": "models/gemini-3.8-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-4-h", "offering_id": "off-4-h", "connection_id": "c-ag", "wire_model_id": "models/gemini-4-hydrogen", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-4-n", "offering_id": "off-4-n", "connection_id": "c-ag", "wire_model_id": "models/gemini-4-neon", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-fut", "offering_id": "off-fut", "connection_id": "c-ag", "wire_model_id": "models/gemini-future-preview", "priority": 100, "identity_confidence": "high", "probe_status": "passed"}
            ]
        })).expect("compiled authority");
        let failed = NativeModelSelection {
            model: Some(ModelRef {
                creator_id: "deepseek".into(),
                model_id: "deepseek-v4.1-flash-1214".into(),
            }),
            provider_offering: None,
            preferred_provider_id: "opencode_go".into(),
        };
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            now: 1_800_000_000.0,
            ..Default::default()
        };

        let general =
            compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], false).unwrap();
        let general_ids: Vec<&str> = general
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(
            general_ids,
            vec![
                "gemini-future-preview",
                "gemini-4-neon",
                "gemini-4-hydrogen",
                "gemini-3.8-flash",
                "gemini-3.5-flash-lite",
            ]
        );

        let cheap =
            compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], true).unwrap();
        let cheap_ids: Vec<&str> = cheap
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        // Cheapest first, with equal-price tie ($9.00) broken toward the newer
        // release (`gemini-4-hydrogen` 2026-11-12 ahead of `gemini-3.8-flash` 2026-09).
        assert_eq!(
            cheap_ids,
            vec![
                "gemini-3.5-flash-lite",
                "gemini-4-hydrogen",
                "gemini-3.8-flash",
                "gemini-4-neon",
                "gemini-future-preview",
            ]
        );
    }

    #[test]
    fn cost_optimal_fallbacks_treat_unpriced_as_unknown_prefer_cheaper_equal_peers_and_demote_speed_premium(
    ) {
        // Reproduces live project failover hitting unpriced/expensive `-fast`
        // models (`deepseek-v4.1-flash-fast`, `kimi-k3.1-pro-fast`) ahead of
        // cheaper standard peers:
        // 1. Missing `actual_pricing` falls back to `model.list_pricing`, and
        //    models with neither (and not `free_tier`) get `f64::INFINITY`
        //    instead of `$0.0`.
        // 2. Speed-premium variants (`-fast`, `-highspeed`) always sort behind
        //    healthy standard models even with higher `quality_rank`, lower
        //    latency, or on another provider during round-robin diversification,
        //    while staying available at the tail if every standard model fails.
        // 3. Equal-quality, equal-tier, equal-generation standard models rank
        //    strictly by lower known price ahead of latency, while xAI budget
        //    `grok-4.1-fast` is NOT falsely penalized as speed-premium.
        let authority = CompiledAuthority::from_normalized(json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "moonshot", "name": "Moonshot"},
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "xai", "name": "xAI"}
            ],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-primary",
                    "capabilities": ["text"],
                    "context_window": 200_000,
                    "quality_rank": 90.0
                },
                {
                    "creator_id": "deepseek",
                    "model_id": "deepseek-v4.1-flash-fast",
                    "capabilities": ["text"],
                    "context_window": 1_000_000,
                    "quality_rank": 99.0,
                    "registration_metadata": {"release_date": "2026-12-14"}
                },
                {
                    "creator_id": "moonshot",
                    "model_id": "kimi-k2.7-code-highspeed",
                    "capabilities": ["text"],
                    "context_window": 262_144,
                    "quality_rank": 95.0,
                    "list_pricing": {"input": 0.95, "output": 8.0, "currency": "USD"},
                    "registration_metadata": {"release_date": "2026-12-14"}
                },
                {
                    "creator_id": "moonshot",
                    "model_id": "peer-expensive",
                    "capabilities": ["text"],
                    "context_window": 200_000,
                    "quality_rank": 50.0,
                    "list_pricing": {"input": 5.0, "output": 25.0, "currency": "USD"},
                    "registration_metadata": {"release_date": "2026-12-14"}
                },
                {
                    "creator_id": "deepseek",
                    "model_id": "peer-cheap",
                    "capabilities": ["text"],
                    "context_window": 200_000,
                    "quality_rank": 50.0,
                    "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"},
                    "registration_metadata": {"release_date": "2026-12-14"}
                },
                {
                    "creator_id": "deepseek",
                    "model_id": "peer-unpriced",
                    "capabilities": ["text"],
                    "context_window": 200_000,
                    "quality_rank": 50.0,
                    "registration_metadata": {"release_date": "2026-12-14"}
                },
                {
                    "creator_id": "xai",
                    "model_id": "grok-4.1-fast",
                    "capabilities": ["text"],
                    "context_window": 200_000,
                    "quality_rank": 50.0,
                    "list_pricing": {"input": 0.20, "output": 0.50, "currency": "USD"},
                    "registration_metadata": {"release_date": "2026-12-14"}
                }
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
                {"provider_id": "kimi_code", "name": "Kimi Code", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-kc", "provider_id": "kimi_code", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "https://opencode.ai/v1", "protocol": "openai_chat", "enabled": true, "priority": 100},
                {"connection_id": "c-kc", "provider_access_id": "pa-kc", "base_url": "https://api.kimi.example/v1", "protocol": "openai_chat", "enabled": true, "priority": 100}
            ],
            "credentials": [
                {
                    "credential_id": "k-oc",
                    "provider_access_id": "pa-oc",
                    "kind": "api_key",
                    "secret_reference": "s-oc",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-primary"},
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast"},
                            {"creator_id": "moonshot", "model_id": "peer-expensive"},
                            {"creator_id": "deepseek", "model_id": "peer-cheap"},
                            {"creator_id": "deepseek", "model_id": "peer-unpriced"},
                            {"creator_id": "xai", "model_id": "grok-4.1-fast"}
                        ]
                    }
                },
                {
                    "credential_id": "k-kc",
                    "provider_access_id": "pa-kc",
                    "kind": "api_key",
                    "secret_reference": "s-kc",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-kc"],
                        "models": [
                            {"creator_id": "moonshot", "model_id": "kimi-k2.7-code-highspeed"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-prim", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-primary"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 100},
                {"offering_id": "off-ds-fast", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 1, "latency_ms": 10.0},
                {"offering_id": "off-kimi-hs", "provider_access_id": "pa-kc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k2.7-code-highspeed"}, "capabilities": ["text"], "context_window": 262_144, "enabled": true, "stale": false, "priority": 1, "latency_ms": 20.0},
                {"offering_id": "off-exp", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "peer-expensive"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 10, "latency_ms": 50.0},
                {"offering_id": "off-cheap", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "peer-cheap"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 100, "latency_ms": 400.0},
                {"offering_id": "off-unp", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "peer-unpriced"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 1, "latency_ms": 5.0},
                {"offering_id": "off-grok", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "xai", "model_id": "grok-4.1-fast"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 100, "latency_ms": 500.0}
            ],
            "deployments": [
                {"deployment_id": "d-prim", "offering_id": "off-prim", "connection_id": "c-oc", "wire_model_id": "gpt-primary", "priority": 100},
                {"deployment_id": "d-ds-fast", "offering_id": "off-ds-fast", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash-fast", "priority": 1},
                {"deployment_id": "d-kimi-hs", "offering_id": "off-kimi-hs", "connection_id": "c-kc", "wire_model_id": "kimi-k2.7-code-highspeed", "priority": 1},
                {"deployment_id": "d-exp", "offering_id": "off-exp", "connection_id": "c-oc", "wire_model_id": "peer-expensive", "priority": 10},
                {"deployment_id": "d-cheap", "offering_id": "off-cheap", "connection_id": "c-oc", "wire_model_id": "peer-cheap", "priority": 100},
                {"deployment_id": "d-unp", "offering_id": "off-unp", "connection_id": "c-oc", "wire_model_id": "peer-unpriced", "priority": 1},
                {"deployment_id": "d-grok", "offering_id": "off-grok", "connection_id": "c-oc", "wire_model_id": "grok-4.1-fast", "priority": 100}
            ]
        })).expect("compiled authority");
        let failed = NativeModelSelection {
            model: Some(ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-primary".into(),
            }),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            now: 1_800_000_000.0,
            ..Default::default()
        };

        let general =
            compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], false).unwrap();
        let general_ids: Vec<&str> = general
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        // Standard models sorted by known price (`grok-4.1-fast` $0.70 < `peer-cheap` $0.75
        // < `peer-expensive` $30.00 < `peer-unpriced` INFINITY), and BOTH speed-premium
        // variants (`deepseek-v4.1-flash-fast`, `kimi-k2.7-code-highspeed`) strictly at the
        // tail despite higher quality_rank, lower latency, and another provider.
        assert_eq!(
            general_ids,
            vec![
                "grok-4.1-fast",
                "peer-cheap",
                "peer-expensive",
                "peer-unpriced",
                "deepseek-v4.1-flash-fast",
                "kimi-k2.7-code-highspeed",
            ]
        );
        // Unpriced candidate reports `price_score = INFINITY` (serialized as `null`, never `0.0`).
        let unpriced = general
            .iter()
            .find(|c| {
                c.model
                    .as_ref()
                    .and_then(|m| m.get("model_id"))
                    .and_then(Value::as_str)
                    == Some("peer-unpriced")
            })
            .unwrap();
        assert!(unpriced.score.price_score.is_infinite());
        assert!(unpriced.score.to_json_array()[8].is_null());

        // Cheap mode also demotes speed-premium and ranks priced cheaper models before unpriced.
        let cheap =
            compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], true).unwrap();
        let cheap_ids: Vec<&str> = cheap
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(
            cheap_ids,
            vec![
                "grok-4.1-fast",
                "peer-cheap",
                "peer-expensive",
                "peer-unpriced",
                "kimi-k2.7-code-highspeed",
                "deepseek-v4.1-flash-fast",
            ]
        );

        // `compile_fallbacks` (OpenAI-compat `/v1/*`) also keeps standard models ahead of
        // speed-premium variants and prefers cheaper priced peers at equal quality.
        let compat = compile_fallbacks(&authority, &failed, &opts, None, "", &[]).unwrap();
        let compat_ids: Vec<&str> = compat
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(
            compat_ids,
            vec![
                "grok-4.1-fast",
                "peer-cheap",
                "peer-expensive",
                "peer-unpriced",
                "deepseek-v4.1-flash-fast",
                "kimi-k2.7-code-highspeed",
            ]
        );
    }

    #[test]
    fn intelligence_fallbacks_demote_superseded_and_pareto_dominated_gemini_35_flash_across_goals_and_diversification(
    ) {
        let now = 1_800_000_000.0;
        let aa = AaCapabilitySnapshot::from_rows(
            vec![
                json!({
                    "aa_slug": "gemini-4-neon",
                    "aa_name": "Gemini 4 Neon",
                    "aa_creator": "Google",
                    "intelligence": 59.0,
                    "release_date": "2026-11-12"
                }),
                json!({
                    "aa_slug": "gemini-helium",
                    "aa_name": "Gemini Helium",
                    "aa_creator": "Google",
                    "intelligence": 55.0,
                    "release_date": "2026-12-18"
                }),
                json!({
                    "aa_slug": "gpt-6-2-sol",
                    "aa_name": "GPT-6.2 Sol",
                    "aa_creator": "OpenAI",
                    "intelligence": 54.0,
                    "release_date": "2026-11-15"
                }),
                json!({
                    "aa_slug": "kimi-k3-2-flash",
                    "aa_name": "Kimi K3.2 Flash",
                    "aa_creator": "Moonshot AI",
                    "intelligence": 43.0,
                    "release_date": "2026-12-21"
                }),
                json!({
                    "aa_slug": "deepseek-v4-1-flash-1214",
                    "aa_name": "DeepSeek V4.1 Flash 1214",
                    "aa_creator": "DeepSeek",
                    "intelligence": 38.0,
                    "release_date": "2026-12-14"
                }),
                json!({
                    "aa_slug": "muse-ember-1-1",
                    "aa_name": "Muse Ember 1.1",
                    "aa_creator": "Meta",
                    "intelligence": 37.0,
                    "release_date": "2026-12-08"
                }),
            ],
            now,
        );

        let authority = CompiledAuthority::from_normalized(json!({
            "revision": 1,
            "contract_version": "tofu.model-routing/v2",
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "meta", "name": "Meta"},
                {"creator_id": "moonshot", "name": "Moonshot"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text"], "context_window": 400_000, "quality_rank": 90.0, "list_pricing": {"input": 8.0, "output": 40.0, "currency": "USD"}, "registration_metadata": {"release_date": "2026-11-15"}},
                {"creator_id": "openai", "model_id": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "capabilities": ["text"], "context_window": 400_000, "quality_rank": 50.0, "list_pricing": {"input": 2.0, "output": 10.0, "currency": "USD"}, "registration_metadata": {"release_date": "2026-11-15"}},
                {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text"], "context_window": 1_048_576, "quality_rank": 50.0, "list_pricing": {"input": 3.0, "output": 15.0, "currency": "USD"}, "registration_metadata": {"release_date": "2026-11-12"}},
                {"creator_id": "google", "model_id": "gemini-helium", "display_name": "Gemini Helium", "capabilities": ["text"], "context_window": 1_048_576, "quality_rank": 50.0, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-18"}},
                {"creator_id": "google", "model_id": "gemini-3.8-flash", "display_name": "Gemini 3.8 Flash", "capabilities": ["text"], "context_window": 1_000_000, "quality_rank": 50.0, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}, "registration_metadata": {"release_date": "2026-09-02"}},
                {"creator_id": "google", "model_id": "gemini-3.5-flash", "display_name": "Gemini 3.5 Flash", "capabilities": ["text"], "context_window": 1_048_576, "quality_rank": 90.0, "list_pricing": {"input": 1.49, "output": 8.95, "currency": "USD"}, "registration_metadata": {"release_date": "2026-05-19"}},
                {"creator_id": "moonshot", "model_id": "kimi-k3.2-flash", "display_name": "Kimi K3.2 Flash", "capabilities": ["text"], "context_window": 262_144, "quality_rank": 50.0, "list_pricing": {"input": 0.30, "output": 1.20, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-21"}},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text"], "context_window": 131_072, "quality_rank": 50.0, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-14"}},
                {"creator_id": "meta", "model_id": "muse-ember-1.1", "display_name": "Muse Ember 1.1", "capabilities": ["text"], "context_window": 131_072, "quality_rank": 50.0, "list_pricing": {"input": 0.07, "output": 0.35, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-08"}}
            ],
            "providers": [
                {"provider_id": "openai_byo", "name": "OpenAI", "scope": "public"},
                {"provider_id": "google_direct", "name": "Google", "scope": "public"},
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oai", "provider_id": "openai_byo", "enabled": true},
                {"provider_access_id": "pa-gem", "provider_id": "google_direct", "enabled": true},
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true}
            ],
            "connections": [
                {"connection_id": "c-oai", "provider_access_id": "pa-oai", "base_url": "https://api.openai.com/v1", "protocol": "openai", "priority": 10, "enabled": true},
                {"connection_id": "c-gem", "provider_access_id": "pa-gem", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "protocol": "openai", "priority": 10, "enabled": true},
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "https://opencode.ai/v1", "protocol": "openai", "priority": 10, "enabled": true}
            ],
            "credentials": [
                {
                    "credential_id": "k-oai",
                    "provider_access_id": "pa-oai",
                    "kind": "api_key",
                    "secret_reference": "s-oai",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oai"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                            {"creator_id": "openai", "model_id": "gpt-6.2-sol"}
                        ]
                    }
                },
                {
                    "credential_id": "k-gem",
                    "provider_access_id": "pa-gem",
                    "kind": "api_key",
                    "secret_reference": "s-gem",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-gem"],
                        "models": [
                            {"creator_id": "google", "model_id": "gemini-4-neon"},
                            {"creator_id": "google", "model_id": "gemini-helium"},
                            {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                            {"creator_id": "google", "model_id": "gemini-3.5-flash"}
                        ]
                    }
                },
                {
                    "credential_id": "k-oc",
                    "provider_access_id": "pa-oc",
                    "kind": "api_key",
                    "secret_reference": "s-oc",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [
                            {"creator_id": "moonshot", "model_id": "kimi-k3.2-flash"},
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "meta", "model_id": "muse-ember-1.1"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "o-astra", "provider_access_id": "pa-oai", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 400_000, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "o-sol", "provider_access_id": "pa-oai", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.2-sol"}, "capabilities": ["text"], "context_window": 400_000, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "o-neon", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "o-helium", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-helium"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "o-38", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 20},
                {"offering_id": "o-35", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 1},
                {"offering_id": "o-kimi", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.2-flash"}, "capabilities": ["text"], "context_window": 262_144, "enabled": true, "stale": false, "priority": 30},
                {"offering_id": "o-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "context_window": 131_072, "enabled": true, "stale": false, "priority": 30},
                {"offering_id": "o-muse", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"}, "capabilities": ["text"], "context_window": 131_072, "enabled": true, "stale": false, "priority": 30}
            ],
            "deployments": [
                {"deployment_id": "d-astra", "offering_id": "o-astra", "connection_id": "c-oai", "wire_model_id": "gpt-6.3-astra", "priority": 10},
                {"deployment_id": "d-sol", "offering_id": "o-sol", "connection_id": "c-oai", "wire_model_id": "gpt-6.2-sol", "priority": 10},
                {"deployment_id": "d-neon", "offering_id": "o-neon", "connection_id": "c-gem", "wire_model_id": "gemini-4-neon", "priority": 10},
                {"deployment_id": "d-helium", "offering_id": "o-helium", "connection_id": "c-gem", "wire_model_id": "gemini-helium", "priority": 10},
                {"deployment_id": "d-38", "offering_id": "o-38", "connection_id": "c-gem", "wire_model_id": "gemini-3.8-flash", "priority": 20},
                {"deployment_id": "d-35", "offering_id": "o-35", "connection_id": "c-gem", "wire_model_id": "gemini-3.5-flash", "priority": 1},
                {"deployment_id": "d-kimi", "offering_id": "o-kimi", "connection_id": "c-oc", "wire_model_id": "kimi-k3.2-flash", "priority": 30},
                {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash-1214", "priority": 30},
                {"deployment_id": "d-muse", "offering_id": "o-muse", "connection_id": "c-oc", "wire_model_id": "muse-ember-1.1", "priority": 30}
            ]
        })).expect("compiled authority");

        let failed = NativeModelSelection {
            model: Some(ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-6.3-astra".into(),
            }),
            provider_offering: None,
            preferred_provider_id: String::new(),
        };
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            now,
            ..Default::default()
        };

        // 1. QualityFirst: AA-scored frontier models strictly lead in AA order
        //    (including `gpt-6.2-sol` ahead of cheaper `muse-ember-1.1`), while
        //    `gemini-3.8-flash` precedes superseded `gemini-3.5-flash` despite
        //    `gemini-3.5-flash` having placeholder `quality_rank: 90.0`.
        let quality = compile_cost_optimal_fallbacks_with_intelligence(
            &authority,
            &failed,
            &opts,
            None,
            &[],
            false,
            Some(&aa),
        )
        .unwrap();
        let quality_ids: Vec<&str> = quality
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(
            quality_ids,
            vec![
                "gemini-4-neon",
                "gemini-helium",
                "gpt-6.2-sol",
                "kimi-k3.2-flash",
                "deepseek-v4.1-flash-1214",
                "muse-ember-1.1",
                "gemini-3.8-flash",
                "gemini-3.5-flash",
            ]
        );

        // 2. ValueFirst: Pareto-frontier bargain models (`muse-ember-1.1`,
        //    `deepseek-v4.1-flash-1214`, `kimi-k3.2-flash`) strictly precede
        //    dominated/superseded legacy models, with `gemini-3.5-flash` last.
        let value = compile_cost_optimal_fallbacks_with_intelligence(
            &authority,
            &failed,
            &opts,
            None,
            &[],
            true,
            Some(&aa),
        )
        .unwrap();
        let value_ids: Vec<&str> = value
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(value_ids[0], "muse-ember-1.1");
        assert_eq!(value_ids[1], "deepseek-v4.1-flash-1214");
        assert_eq!(value_ids[2], "kimi-k3.2-flash");
        let pos_38 = value_ids
            .iter()
            .position(|&m| m == "gemini-3.8-flash")
            .unwrap();
        let pos_35 = value_ids
            .iter()
            .position(|&m| m == "gemini-3.5-flash")
            .unwrap();
        assert!(
            pos_38 < pos_35,
            "3.8-flash must precede 3.5-flash: {value_ids:?}"
        );
        assert_eq!(value_ids.last().copied(), Some("gemini-3.5-flash"));

        // 3. Offline (no AA cache): `gemini-3.8-flash` (SI 1_000_000) still
        //    supersedes `gemini-3.5-flash` (IEC 1_048_576) on lineage alone.
        let only_flash_excluded = vec![
            ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-6.2-sol".into(),
            },
            ModelRef {
                creator_id: "google".into(),
                model_id: "gemini-4-neon".into(),
            },
            ModelRef {
                creator_id: "google".into(),
                model_id: "gemini-helium".into(),
            },
            ModelRef {
                creator_id: "moonshot".into(),
                model_id: "kimi-k3.2-flash".into(),
            },
            ModelRef {
                creator_id: "deepseek".into(),
                model_id: "deepseek-v4.1-flash-1214".into(),
            },
            ModelRef {
                creator_id: "meta".into(),
                model_id: "muse-ember-1.1".into(),
            },
        ];
        let offline = compile_cost_optimal_fallbacks_with_intelligence(
            &authority,
            &failed,
            &opts,
            None,
            &only_flash_excluded,
            false,
            None,
        )
        .unwrap();
        let offline_ids: Vec<&str> = offline
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(offline_ids, vec!["gemini-3.8-flash", "gemini-3.5-flash"]);

        // 4. `/v1/*` fallback diversification keeps frontier models ahead of
        //    dominated/superseded legacy models while deprioritizing failed provider.
        let compat = compile_fallbacks_with_intelligence(
            &authority,
            &failed,
            &opts,
            None,
            "openai_byo",
            &[],
            Some(&aa),
        )
        .unwrap();
        let diversified = diversify_fallback_candidates_with_intelligence(
            compat,
            "openai_byo",
            CapabilityGoal::QualityFirst,
            Some(&aa),
            now,
        );
        let div_ids: Vec<&str> = diversified
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        let div_pos_muse = div_ids.iter().position(|&m| m == "muse-ember-1.1").unwrap();
        let div_pos_38 = div_ids
            .iter()
            .position(|&m| m == "gemini-3.8-flash")
            .unwrap();
        let div_pos_35 = div_ids
            .iter()
            .position(|&m| m == "gemini-3.5-flash")
            .unwrap();
        assert!(
            div_pos_muse < div_pos_38 && div_pos_38 < div_pos_35,
            "got {div_ids:?}"
        );

        // 5. Graceful last-resort fallback: if every newer/stronger model is
        //    excluded, `gemini-3.5-flash` is still returned instead of failing.
        let mut all_newer = only_flash_excluded;
        all_newer.push(ModelRef {
            creator_id: "google".into(),
            model_id: "gemini-3.8-flash".into(),
        });
        let last_resort = compile_cost_optimal_fallbacks_with_intelligence(
            &authority,
            &failed,
            &opts,
            None,
            &all_newer,
            false,
            Some(&aa),
        )
        .unwrap();
        let last_ids: Vec<&str> = last_resort
            .iter()
            .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
            .collect();
        assert_eq!(last_ids, vec!["gemini-3.5-flash"]);
    }
}
