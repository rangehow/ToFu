//! Automatic new-model discovery, built-in + cloud catalog snapshot
//! reconciliation, curated provider surfacing, and truthful public metadata
//! enrichment (`models.dev` / OpenRouter fallback).
//!
//! Strictly obeys `docs/MODEL_REGISTRATION.md` and `AGENTS.md`:
//! - Never fabricates missing prices, context windows, capabilities, or
//!   official `ready` status. Unknown facts stay absent and models enriched
//!   only from upstream listings or public registries carry honest
//!   `metadata_provenance = "upstream_reported"` (or `"unverified"`) and
//!   `registration_state = "pending_metadata"`.
//! - Never overwrites explicit owner `enabled = false` switches, priorities,
//!   custom display names, credentials, or `revocation_history` tombstones.
//! - Zero tuning hyperparameters; every rule derives from official contracts
//!   or upstream protocol payloads.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::catalog::{merge_missing_catalog_entities, reconcile_catalog_identities};
use crate::catalog_overlay::{reconcile_document_with_catalog_overlay, CatalogOverlay};
use crate::creator_identity::{
    brand_family, creator_family, infer_model_kind_from_id, infer_service_tier,
    non_chat_capability_for_kind, normalize_wire_identity, strip_channel_tier_suffix,
    strip_routing_decoration, strip_speed_variant_suffix,
};
use crate::display_names::canonical_display_name;
use crate::error::RoutingError;
use crate::json_util::{
    as_exact_i64, as_finite_f64, as_plain_object, py_text_or_empty, sha256_hex, stable_id,
};
use crate::model_defaults::{spelling_identity, ModelDefaultsEntry, ModelDefaultsTable};
use crate::model_info::{op_release_date, op_static_context_profile, ModelInfoState};
use crate::offering::UNKNOWN_CONTEXT_ADMISSION_BUDGET;
use crate::providers::infer_non_chat_capability;
use crate::registration::{
    model_kind_for_caps, project_normalized_document, registration_missing_fields,
};
use crate::upstream_metadata::{extract_upstream_model_metadata, UpstreamModelMetadata};

/// Capabilities that belong to non-chat task families and must stay excluded
/// from the main chat model picker.
const NON_CHAT_TASK_CAPABILITIES: &[&str] = &[
    "image_gen",
    "video_gen",
    "audio_gen",
    "tts",
    "transcription",
    "embedding",
    "reranking",
];

/// Curated offering entry extracted from a provider template or Codex cache.
#[derive(Clone, Debug, PartialEq)]
pub struct CuratedOfferingSpec {
    pub creator_id: String,
    pub model_id: String,
    pub wire_model_id: String,
    pub display_name: Option<String>,
    pub capabilities: Vec<String>,
    pub context_window: Option<i64>,
    pub max_output_tokens: Option<i64>,
    pub inference_profile: Option<Value>,
    pub metadata_provenance: Option<String>,
}

/// Complete active catalog snapshot combining compiled-in/repository authorities
/// with any verified signed cloud catalog overlay.
#[derive(Clone, Debug)]
pub struct BuiltinCatalogSnapshot {
    pub overlay: CatalogOverlay,
    pub curated_recipes: BTreeMap<String, Vec<CuratedOfferingSpec>>,
    pub retired_by_provider: BTreeMap<String, BTreeSet<String>>,
    pub digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileScope {
    /// Safe automatic startup/read-path reconciliation: only adds official
    /// models referenced by existing `pending_identity` Offerings,
    /// `pending_metadata`/`pending_validation` Models, or enabled connected
    /// curated providers/subscriptions. Leaves unrelated synthetic documents
    /// completely untouched.
    Targeted,
    /// Full catalog reconciliation used by explicit catalog hot-sync: merges
    /// all absent official models from the built-in + verified cloud catalog,
    /// upgrades all pending rows, and surfaces curated provider offerings.
    FullCatalog,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoReconcileReport {
    pub added_models: usize,
    pub upgraded_models: usize,
    pub confirmed_offerings: usize,
    pub surfaced_curated_offerings: usize,
    pub changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveDiscoveryApplyReport {
    pub listed_count: usize,
    pub discovered_new_models: usize,
    pub admitted_offerings: usize,
    pub upgraded_official: usize,
    pub enriched_upstream: usize,
    pub skipped_non_chat: usize,
    pub changed: bool,
}

fn merge_public_metadata_entry(
    existing: &UpstreamModelMetadata,
    incoming: &UpstreamModelMetadata,
) -> UpstreamModelMetadata {
    let score = |m: &UpstreamModelMetadata| {
        let effort_bonus = m
            .inference_profile
            .as_ref()
            .and_then(|ip| ip.get("reasoning"))
            .and_then(|r| r.get("supported_efforts"))
            .and_then(Value::as_array)
            .map_or(0, |a| if a.is_empty() { 1 } else { 3 });
        usize::from(m.context_window.is_some())
            + usize::from(m.max_output_tokens.is_some())
            + usize::from(m.actual_pricing.is_some())
            + usize::from(m.capabilities.len() > 1)
            + usize::from(m.display_name.is_some())
            + usize::from(m.release_date.is_some())
            + effort_bonus
    };
    let (primary, secondary) = if score(incoming) > score(existing) {
        (incoming, existing)
    } else {
        (existing, incoming)
    };
    let mut out = primary.clone();
    if out.context_window.is_none() {
        out.context_window = secondary.context_window;
    }
    if out.max_output_tokens.is_none() {
        out.max_output_tokens = secondary.max_output_tokens;
    }
    if out.actual_pricing.is_none() {
        out.actual_pricing = secondary.actual_pricing.clone();
    }
    if out.display_name.is_none() {
        out.display_name = secondary.display_name.clone();
    }
    if out.release_date.is_none() {
        out.release_date = secondary.release_date.clone();
    }
    let primary_efforts = out
        .inference_profile
        .as_ref()
        .and_then(|ip| ip.get("reasoning"))
        .and_then(|r| r.get("supported_efforts"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let secondary_efforts = secondary
        .inference_profile
        .as_ref()
        .and_then(|ip| ip.get("reasoning"))
        .and_then(|r| r.get("supported_efforts"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if out.inference_profile.is_none() || (primary_efforts == 0 && secondary_efforts > 0) {
        if let Some(ref ip) = secondary.inference_profile {
            out.inference_profile = Some(ip.clone());
        }
    }
    if secondary.capabilities.len() > out.capabilities.len()
        && !is_chat_picker_excluded(&out.raw_id, &out.capabilities)
        && !is_chat_picker_excluded(&secondary.raw_id, &secondary.capabilities)
    {
        let mut merged: BTreeSet<String> = out.capabilities.iter().cloned().collect();
        merged.extend(secondary.capabilities.iter().cloned());
        out.capabilities = merged.into_iter().collect();
    }
    for url in &secondary.source_urls {
        if out.source_urls.len() >= 8 {
            break;
        }
        if !out.source_urls.iter().any(|u| u == url) {
            out.source_urls.push(url.clone());
        }
    }
    out.has_real_metadata = out.has_real_metadata || secondary.has_real_metadata;
    out
}

/// Public open metadata registry index built from conditional-`ETag` reads of
/// `models.dev/api.json` and/or `openrouter.ai/api/v1/models`.
///
/// Strictly provides `upstream_reported` fallback metadata when a connected
/// provider (such as OpenAI `/v1/models`) returns bare model IDs without
/// context limits, pricing, or reasoning effort ladders. Never grants
/// `official_catalog` or `ready` status.
#[derive(Clone, Debug, Default)]
pub struct PublicModelMetadataIndex {
    /// Exact lowercased key (`"openai/gpt-6.9"` or `"gpt-6.9"`) -> metadata.
    by_exact: BTreeMap<String, UpstreamModelMetadata>,
    /// `(creator_id, bare_lower)` -> metadata.
    by_creator_bare: BTreeMap<(String, String), UpstreamModelMetadata>,
    /// `bare_lower` -> list of `(creator_hint, metadata)` (used only when unique).
    by_bare: BTreeMap<String, Vec<(Option<String>, UpstreamModelMetadata)>>,
}

impl PublicModelMetadataIndex {
    pub fn is_empty(&self) -> bool {
        self.by_exact.is_empty()
    }

    pub fn len(&self) -> usize {
        self.by_exact.len()
    }

    fn insert_entry(&mut self, creator_hint: Option<&str>, mut meta: UpstreamModelMetadata) {
        if !meta.has_real_metadata {
            return;
        }
        let raw_lower = meta.raw_id.trim().to_ascii_lowercase();
        if raw_lower.is_empty() {
            return;
        }
        // Skip OpenRouter router aliases (`~google/gemini-helium-latest`) and
        // `:batch` / `:nitro` / `:floor` / `:online` / `:exacto` pricing variants
        // so half-price batch rows never overwrite standard inference pricing.
        if raw_lower.starts_with('~')
            || [
                ":batch",
                ":nitro",
                ":floor",
                ":online",
                ":exacto",
                ":extended",
            ]
            .iter()
            .any(|suffix| raw_lower.ends_with(suffix))
        {
            return;
        }
        let stripped = strip_routing_decoration(&meta.raw_id);
        let bare = strip_channel_tier_suffix(&stripped)
            .trim()
            .to_ascii_lowercase();
        let inferred_creator = creator_hint
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| !c.is_empty())
            .or_else(|| {
                brand_family(
                    meta.raw_id
                        .split_once('/')
                        .map(|(p, _)| p)
                        .unwrap_or_default(),
                )
                .map(str::to_owned)
            })
            .or_else(|| creator_family(&meta.raw_id).map(str::to_owned))
            .or_else(|| creator_family(&bare).map(str::to_owned));

        meta.free_tier = false;

        let merged_exact = match self.by_exact.get(&raw_lower) {
            Some(prev) => merge_public_metadata_entry(prev, &meta),
            None => meta.clone(),
        };
        self.by_exact.insert(raw_lower, merged_exact);
        if let Some(ref cid) = inferred_creator {
            let scoped_key = format!("{cid}/{bare}");
            let merged_scoped = match self.by_exact.get(&scoped_key) {
                Some(prev) => merge_public_metadata_entry(prev, &meta),
                None => meta.clone(),
            };
            self.by_exact.insert(scoped_key, merged_scoped);

            let pair = (cid.clone(), bare.clone());
            let merged_pair = match self.by_creator_bare.get(&pair) {
                Some(prev) => merge_public_metadata_entry(prev, &meta),
                None => meta.clone(),
            };
            self.by_creator_bare.insert(pair, merged_pair);
        }
        if !bare.is_empty() {
            let bucket = self.by_bare.entry(bare).or_default();
            if let Some(pos) = bucket.iter().position(|(c, _)| c == &inferred_creator) {
                bucket[pos].1 = merge_public_metadata_entry(&bucket[pos].1, &meta);
            } else {
                bucket.push((inferred_creator, meta));
            }
        }
    }

    /// Merge entries from a `models.dev/api.json` payload:
    /// `{ "<provider>": { "id": "...", "models": { "<model_id>": { ... } } } }`.
    pub fn ingest_models_dev_payload(&mut self, payload: &Value) -> usize {
        let Some(root) = as_plain_object(payload) else {
            return 0;
        };
        let mut count = 0usize;
        for (provider_key, provider_val) in root {
            let Some(pobj) = as_plain_object(provider_val) else {
                continue;
            };
            let Some(models) = pobj.get("models").and_then(as_plain_object) else {
                continue;
            };
            let creator_hint = brand_family(provider_key).or_else(|| {
                pobj.get("id")
                    .and_then(Value::as_str)
                    .and_then(brand_family)
            });
            for (model_key, model_val) in models {
                let Some(mut mobj) = as_plain_object(model_val).cloned() else {
                    continue;
                };
                if !mobj.contains_key("id") {
                    mobj.insert("id".into(), Value::String(model_key.clone()));
                }
                if let Some(mut meta) = extract_upstream_model_metadata(&Value::Object(mobj)) {
                    if meta.has_real_metadata {
                        meta.source_urls = vec!["https://models.dev/api.json".to_owned()];
                        let resolved_creator = creator_family(&meta.raw_id).or(creator_hint);
                        self.insert_entry(resolved_creator, meta);
                        count += 1;
                    }
                }
            }
        }
        count
    }

    /// Merge entries from an OpenRouter `/api/v1/models` payload:
    /// `{ "data": [ { "id": "openai/...", ... } ] }`.
    pub fn ingest_openrouter_payload(&mut self, payload: &Value) -> usize {
        let Some(rows) = payload
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| payload.as_array())
        else {
            return 0;
        };
        let mut count = 0usize;
        for row in rows {
            if let Some(mut meta) = extract_upstream_model_metadata(row) {
                if meta.has_real_metadata {
                    meta.source_urls = vec!["https://openrouter.ai/api/v1/models".to_owned()];
                    let prefix_creator = meta
                        .raw_id
                        .split_once('/')
                        .and_then(|(p, _)| brand_family(p))
                        .or_else(|| creator_family(&meta.raw_id));
                    self.insert_entry(prefix_creator, meta);
                    count += 1;
                }
            }
        }
        count
    }

    pub fn lookup(
        &self,
        raw_id: &str,
        creator_hint: Option<&str>,
    ) -> Option<&UpstreamModelMetadata> {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(found) = self.by_exact.get(&lower) {
            return Some(found);
        }
        let stripped = strip_routing_decoration(trimmed);
        let bare = strip_channel_tier_suffix(&stripped)
            .trim()
            .to_ascii_lowercase();
        let resolved_creator = creator_hint
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| !c.is_empty() && c != "custom")
            .or_else(|| creator_family(trimmed).map(str::to_owned))
            .or_else(|| creator_family(&bare).map(str::to_owned));

        if let Some(ref cid) = resolved_creator {
            if let Some(found) = self.by_creator_bare.get(&(cid.clone(), bare.clone())) {
                return Some(found);
            }
        }
        if let Some(bucket) = self.by_bare.get(&bare) {
            if bucket.len() == 1 {
                return Some(&bucket[0].1);
            }
            if let Some(ref cid) = resolved_creator {
                if let Some((_, meta)) = bucket.iter().find(|(c, _)| c.as_deref() == Some(cid)) {
                    return Some(meta);
                }
            }
        }
        None
    }
}

/// Enrich a provider-reported `UpstreamModelMetadata` row using the public
/// metadata registry (`models.dev` / OpenRouter) ONLY for missing fields.
///
/// The provider's own reported fields always win; provenance remains strictly
/// `"upstream_reported"` (when enriched) or `"unverified"` (when still bare) —
/// NEVER `"official_catalog"`.
pub fn enrich_upstream_metadata(
    primary: &UpstreamModelMetadata,
    creator_hint: Option<&str>,
    registry: Option<&PublicModelMetadataIndex>,
) -> UpstreamModelMetadata {
    let Some(reg) = registry else {
        return primary.clone();
    };
    let Some(fallback) = reg.lookup(&primary.raw_id, creator_hint) else {
        return primary.clone();
    };
    let mut out = primary.clone();
    let mut enriched = false;
    if out.context_window.is_none() {
        if let Some(ctx) = fallback.context_window {
            out.context_window = Some(ctx);
            enriched = true;
        }
    }
    if out.max_output_tokens.is_none() {
        if let Some(mot) = fallback.max_output_tokens {
            out.max_output_tokens = Some(mot);
            enriched = true;
        }
    }
    if out.actual_pricing.is_none() {
        if let Some(ref ap) = fallback.actual_pricing {
            out.actual_pricing = Some(ap.clone());
            enriched = true;
        }
    }
    if out.display_name.is_none() {
        if let Some(ref dn) = fallback.display_name {
            out.display_name = Some(dn.clone());
        }
    }
    if out.release_date.is_none() {
        if let Some(ref rd) = fallback.release_date {
            out.release_date = Some(rd.clone());
        }
    }
    if out.inference_profile.is_none() {
        if let Some(ref ip) = fallback.inference_profile {
            out.inference_profile = Some(ip.clone());
            enriched = true;
        }
    }
    for url in &fallback.source_urls {
        if out.source_urls.len() >= 8 {
            break;
        }
        if !out.source_urls.iter().any(|u| u == url) {
            out.source_urls.push(url.clone());
        }
    }
    let primary_is_bare_text = out.capabilities.is_empty()
        || (out.capabilities.len() == 1 && out.capabilities[0] == "text");
    let primary_is_non_chat = is_chat_picker_excluded(&out.raw_id, &out.capabilities);
    if !primary_is_non_chat && fallback.capabilities.len() > 1 {
        if primary_is_bare_text {
            let mut merged: BTreeSet<String> = fallback.capabilities.iter().cloned().collect();
            if !merged
                .iter()
                .any(|c| NON_CHAT_TASK_CAPABILITIES.contains(&c.as_str()))
            {
                merged.insert("text".to_owned());
            }
            out.capabilities = merged.into_iter().collect();
            enriched = true;
        } else if out.inference_profile.is_some()
            && !out.capabilities.iter().any(|c| c == "thinking")
        {
            let mut merged: BTreeSet<String> = out.capabilities.iter().cloned().collect();
            merged.insert("thinking".to_owned());
            out.capabilities = merged.into_iter().collect();
            enriched = true;
        }
    }
    if enriched {
        out.has_real_metadata = true;
    }
    out
}

fn has_configured_reasoning(profile: Option<&Value>) -> bool {
    profile
        .and_then(as_plain_object)
        .and_then(|ip| ip.get("reasoning"))
        .and_then(as_plain_object)
        .and_then(|r| r.get("support"))
        .and_then(Value::as_str)
        .is_some_and(|s| matches!(s, "supported" | "unsupported"))
}

fn today_utc_iso_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    tofu_bytes_util::civil::format_utc_date(secs)
}

/// Build a schema-valid `registration_metadata` object from real upstream
/// registry metadata (`models.dev` / OpenRouter) when both `release_date` and
/// HTTPS `source_urls` are present.
fn build_upstream_registration_metadata(meta: &UpstreamModelMetadata) -> Option<Value> {
    let release_date = meta.release_date.as_deref()?;
    let urls: Vec<Value> = meta
        .source_urls
        .iter()
        .filter(|u| u.starts_with("https://"))
        .take(8)
        .map(|u| Value::String(u.clone()))
        .collect();
    if urls.is_empty() {
        return None;
    }
    let candidate = json!({
        "registration_metadata": {
            "release_date": release_date,
            "checked_at": today_utc_iso_date(),
            "source_urls": urls,
        }
    });
    if crate::registration::validate_registration_metadata(&candidate).is_ok() {
        candidate.get("registration_metadata").cloned()
    } else {
        None
    }
}

/// Evaluate whether an upstream-enriched Model row satisfies all registration
/// requirements (release_date + evidence URLs + pricing + capabilities +
/// compilable inference_profile). When complete, promotes `registration_state`
/// to `"ready"` while keeping honest `metadata_provenance = "upstream_reported"`
/// (never fabricating `"official_catalog"`).
fn evaluate_upstream_model_readiness(mobj: &mut Map<String, Value>) -> bool {
    let empty_defaults = ModelDefaultsTable::default();
    let empty_map = Map::new();
    let empty_pricing_ids = BTreeSet::new();
    let empty_media = BTreeMap::new();
    let empty_dialects = BTreeSet::new();
    let probe_doc = json!({"models": [Value::Object(mobj.clone())]});
    let projected = project_normalized_document(probe_doc, &empty_map, &empty_map, &empty_media);
    let proj_model = projected
        .get("models")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| Value::Object(mobj.clone()));
    let missing = registration_missing_fields(
        &proj_model,
        &empty_defaults,
        &empty_pricing_ids,
        &empty_media,
        &empty_dialects,
    );
    if missing.is_empty() {
        mobj.insert("registration_state".into(), Value::String("ready".into()));
        mobj.insert("registration_issues".into(), Value::Array(Vec::new()));
        true
    } else {
        mobj.insert(
            "registration_state".into(),
            Value::String("pending_metadata".into()),
        );
        mobj.insert(
            "registration_issues".into(),
            Value::Array(missing.into_iter().map(Value::String).collect()),
        );
        false
    }
}

/// Non-destructively backfill missing `inference_profile`, `context_window`,
/// `max_output_tokens`, `capabilities`, `list_pricing`, `registration_metadata`,
/// and `actual_pricing` onto existing non-`ready` (`pending_metadata` /
/// `pending_validation`) models and their confirmed non-`local_cli` offerings
/// from the public open metadata registry (`models.dev` / OpenRouter).
///
/// When all registration facts are present from upstream registries, promotes
/// `registration_state` to `"ready"` so the model works first-class out of the
/// box while preserving honest `metadata_provenance = "upstream_reported"`
/// (never fabricating `"official_catalog"`).
pub fn backfill_pending_models_from_public_registry(
    document: &mut Value,
    registry: &PublicModelMetadataIndex,
) -> usize {
    if registry.is_empty() || !document.is_object() {
        return 0;
    }
    let mut updated = 0usize;
    let mut pending_model_updates: BTreeMap<(String, String), UpstreamModelMetadata> =
        BTreeMap::new();
    let mut model_bounds: BTreeMap<(String, String), (i64, BTreeSet<String>, bool)> =
        BTreeMap::new();

    if let Some(models) = document.get_mut("models").and_then(Value::as_array_mut) {
        for model in models.iter_mut() {
            let Some(mobj) = model.as_object_mut() else {
                continue;
            };
            let cid = py_text_or_empty(mobj.get("creator_id"));
            let mid = py_text_or_empty(mobj.get("model_id"));
            if cid.is_empty() || mid.is_empty() {
                continue;
            }
            let state = mobj
                .get("registration_state")
                .and_then(Value::as_str)
                .unwrap_or("ready");
            if matches!(state, "ready" | "disabled") {
                let mctx = mobj
                    .get("context_window")
                    .and_then(as_exact_i64)
                    .unwrap_or(0);
                let mcaps: BTreeSet<String> = mobj
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let m_unsup = mobj
                    .get("inference_profile")
                    .and_then(as_plain_object)
                    .and_then(|ip| ip.get("reasoning"))
                    .and_then(as_plain_object)
                    .and_then(|r| r.get("support"))
                    .and_then(Value::as_str)
                    == Some("unsupported");
                model_bounds.insert((cid, mid), (mctx, mcaps, m_unsup));
                continue;
            }
            if let Some(found) = registry.lookup(&mid, Some(&cid)) {
                let mut touched = false;
                if !has_configured_reasoning(mobj.get("inference_profile")) {
                    if let Some(ref ip) = found.inference_profile {
                        if crate::inference::validate_inference_profile(ip, "inference_profile")
                            .is_ok()
                        {
                            mobj.insert("inference_profile".into(), ip.clone());
                            touched = true;
                        }
                    }
                }
                if !mobj.contains_key("list_pricing") {
                    if let Some(ref ap) = found.actual_pricing {
                        if crate::registration::valid_price(Some(ap)) {
                            mobj.insert("list_pricing".into(), ap.clone());
                            touched = true;
                        }
                    }
                }
                if !mobj.contains_key("registration_metadata") {
                    if let Some(rm) = build_upstream_registration_metadata(found) {
                        mobj.insert("registration_metadata".into(), rm);
                        touched = true;
                    }
                }
                let cur_ctx = mobj
                    .get("context_window")
                    .and_then(as_exact_i64)
                    .unwrap_or(0);
                if matches!(cur_ctx, 0 | UNKNOWN_CONTEXT_ADMISSION_BUDGET | 128_000) {
                    if let Some(ctx) = found.context_window.filter(|&c| c > cur_ctx) {
                        mobj.insert("context_window".into(), Value::from(ctx));
                        touched = true;
                    }
                }
                if !mobj.contains_key("max_output_tokens") {
                    if let Some(mot) = found.max_output_tokens.filter(|&v| v > 0) {
                        mobj.insert("max_output_tokens".into(), Value::from(mot));
                        touched = true;
                    }
                }
                let cur_caps: Vec<String> = mobj
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if !is_chat_picker_excluded(&mid, &cur_caps) && !found.capabilities.is_empty() {
                    let mut merged: BTreeSet<String> = cur_caps.iter().cloned().collect();
                    let before_len = merged.len();
                    let is_bare =
                        cur_caps.is_empty() || (cur_caps.len() == 1 && cur_caps[0] == "text");
                    if is_bare {
                        for c in &found.capabilities {
                            if !NON_CHAT_TASK_CAPABILITIES.contains(&c.as_str()) {
                                merged.insert(c.clone());
                            }
                        }
                    } else {
                        for c in &found.capabilities {
                            if matches!(c.as_str(), "thinking" | "vision" | "audio_chat" | "video")
                            {
                                merged.insert(c.clone());
                            }
                        }
                    }
                    if mobj
                        .get("inference_profile")
                        .and_then(as_plain_object)
                        .and_then(|ip| ip.get("reasoning"))
                        .and_then(as_plain_object)
                        .and_then(|r| r.get("support"))
                        .and_then(Value::as_str)
                        == Some("unsupported")
                    {
                        merged.remove("thinking");
                    }
                    if merged.len() > before_len
                        || (cur_caps.contains(&"thinking".to_owned())
                            && !merged.contains("thinking"))
                    {
                        merged.insert("text".to_owned());
                        mobj.insert(
                            "capabilities".into(),
                            Value::Array(merged.into_iter().map(Value::String).collect()),
                        );
                        touched = true;
                    }
                }
                if touched {
                    if mobj.get("metadata_provenance").and_then(Value::as_str)
                        != Some("official_catalog")
                    {
                        mobj.insert(
                            "metadata_provenance".into(),
                            Value::String("upstream_reported".into()),
                        );
                    }
                    evaluate_upstream_model_readiness(mobj);
                    updated += 1;
                }
                pending_model_updates.insert((cid.clone(), mid.clone()), found.clone());
            }
            let final_ctx = mobj
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            let final_caps: BTreeSet<String> = mobj
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let final_unsup = mobj
                .get("inference_profile")
                .and_then(as_plain_object)
                .and_then(|ip| ip.get("reasoning"))
                .and_then(as_plain_object)
                .and_then(|r| r.get("support"))
                .and_then(Value::as_str)
                == Some("unsupported");
            model_bounds.insert((cid, mid), (final_ctx, final_caps, final_unsup));
        }
    }

    // Identify local_cli accesses so we never overwrite their `local_cli_effort_wire` profiles.
    let local_cli_accesses: BTreeSet<String> = document
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|c| c.get("protocol").and_then(Value::as_str) == Some("local_cli"))
                .map(|c| py_text_or_empty(c.get("provider_access_id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // Also collect deployment wires for `pending_identity` offerings.
    let mut wire_by_off: BTreeMap<String, String> = BTreeMap::new();
    if let Some(deps) = document.get("deployments").and_then(Value::as_array) {
        for d in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(d.get("offering_id"));
            let wire = py_text_or_empty(d.get("wire_model_id"));
            if !oid.is_empty() && !wire.is_empty() {
                wire_by_off.entry(oid).or_insert(wire);
            }
        }
    }

    if let Some(offerings) = document.get_mut("offerings").and_then(Value::as_array_mut) {
        for off in offerings.iter_mut() {
            let Some(oobj) = off.as_object_mut() else {
                continue;
            };
            let aid = py_text_or_empty(oobj.get("provider_access_id"));
            if local_cli_accesses.contains(&aid) {
                continue;
            }
            let confirmed_model_key: Option<(String, String)>;
            let found_owned: Option<UpstreamModelMetadata>;
            let found_ref =
                if oobj.get("identity_state").and_then(Value::as_str) == Some("confirmed") {
                    let Some(mref) = oobj.get("model").and_then(as_plain_object) else {
                        continue;
                    };
                    let cid = py_text_or_empty(mref.get("creator_id"));
                    let mid = py_text_or_empty(mref.get("model_id"));
                    confirmed_model_key = Some((cid.clone(), mid.clone()));
                    pending_model_updates.get(&(cid, mid))
                } else {
                    confirmed_model_key = None;
                    let oid = py_text_or_empty(oobj.get("offering_id"));
                    let raw = oobj
                        .get("pending_model_id")
                        .and_then(Value::as_str)
                        .or_else(|| wire_by_off.get(&oid).map(String::as_str))
                        .unwrap_or("");
                    found_owned = registry.lookup(raw, None).cloned();
                    found_owned.as_ref()
                };
            let bound = confirmed_model_key
                .as_ref()
                .and_then(|key| model_bounds.get(key));
            let Some(found) = found_ref else {
                continue;
            };
            let mut touched = false;
            if !has_configured_reasoning(oobj.get("inference_profile")) {
                if let Some(ref ip) = found.inference_profile {
                    if crate::inference::validate_inference_profile(ip, "inference_profile").is_ok()
                    {
                        oobj.insert("inference_profile".into(), ip.clone());
                        touched = true;
                    }
                }
            }
            let cur_ctx = oobj
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            if matches!(cur_ctx, 0 | UNKNOWN_CONTEXT_ADMISSION_BUDGET | 128_000) {
                let target_ctx = found.context_window.map(|c| {
                    if let Some((model_ctx, _, _)) = bound {
                        if *model_ctx > 0 {
                            c.min(*model_ctx)
                        } else {
                            c
                        }
                    } else {
                        c
                    }
                });
                if let Some(ctx) = target_ctx.filter(|&c| c > cur_ctx) {
                    oobj.insert("context_window".into(), Value::from(ctx));
                    touched = true;
                }
            }
            if !oobj.contains_key("max_output_tokens") {
                if let Some(mot) = found.max_output_tokens.filter(|&v| v > 0) {
                    oobj.insert("max_output_tokens".into(), Value::from(mot));
                    touched = true;
                }
            }
            if !oobj.contains_key("actual_pricing") {
                if let Some(ref ap) = found.actual_pricing {
                    oobj.insert("actual_pricing".into(), ap.clone());
                    touched = true;
                }
            }
            let cur_caps: Vec<String> = oobj
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let check_id = confirmed_model_key
                .as_ref()
                .map(|(_, mid)| mid.as_str())
                .unwrap_or(found.raw_id.as_str());
            if !cur_caps.is_empty() && !is_chat_picker_excluded(check_id, &cur_caps) {
                let mut merged: BTreeSet<String> = cur_caps.iter().cloned().collect();
                let before = merged.clone();
                let off_reasoning_unsupported = oobj
                    .get("inference_profile")
                    .and_then(as_plain_object)
                    .and_then(|ip| ip.get("reasoning"))
                    .and_then(as_plain_object)
                    .and_then(|r| r.get("support"))
                    .and_then(Value::as_str)
                    == Some("unsupported");
                for c in &found.capabilities {
                    if matches!(c.as_str(), "thinking" | "vision" | "audio_chat" | "video") {
                        let allowed_by_model = bound
                            .map(|(_, mcaps, m_unsup)| {
                                mcaps.contains(c) && !(c == "thinking" && *m_unsup)
                            })
                            .unwrap_or(true);
                        if allowed_by_model && !(c == "thinking" && off_reasoning_unsupported) {
                            merged.insert(c.clone());
                        }
                    }
                }
                if let Some((_, mcaps, m_unsup)) = bound {
                    if (*m_unsup || !mcaps.contains("thinking")) && merged.contains("thinking") {
                        merged.remove("thinking");
                    }
                }
                if merged != before && !merged.is_empty() {
                    oobj.insert(
                        "capabilities".into(),
                        Value::Array(merged.into_iter().map(Value::String).collect()),
                    );
                    touched = true;
                }
            }
            if touched {
                if oobj.get("metadata_provenance").and_then(Value::as_str)
                    != Some("official_catalog")
                {
                    oobj.insert(
                        "metadata_provenance".into(),
                        Value::String("upstream_reported".into()),
                    );
                }
                updated += 1;
            }
        }
    }

    updated
}

/// Identifies auxiliary non-chat endpoints (moderation, realtime audio, legacy
/// completions, internal review helpers) that must never flood the chat picker.
pub fn is_non_chat_auxiliary_endpoint(raw_id: &str) -> bool {
    matches!(
        infer_model_kind_from_id(raw_id),
        "moderation" | "realtime" | "auxiliary"
    )
}

/// Returns `true` when a model or offering belongs to a non-chat endpoint
/// (`embedding`, `reranking`, `moderation`, `tts`, `whisper`/`transcription`,
/// `realtime`, `image_gen`, `video_gen`, `audio_gen`, `auxiliary`) and must be
/// excluded from the main chat model picker.
pub fn is_chat_picker_excluded(raw_id: &str, capabilities: &[String]) -> bool {
    if infer_model_kind_from_id(raw_id) != "chat" || infer_non_chat_capability(raw_id).is_some() {
        return true;
    }
    let caps: BTreeSet<String> = capabilities.iter().cloned().collect();
    if !caps.is_empty() && model_kind_for_caps(&caps) != "chat" {
        return true;
    }
    capabilities
        .iter()
        .any(|c| NON_CHAT_TASK_CAPABILITIES.contains(&c.as_str()))
}

/// Returns `true` if a model-routing v2 Offering is eligible to appear in the
/// main Chat Model Picker.
pub fn is_chat_picker_eligible_offering(offering: &Value, model: Option<&Value>) -> bool {
    let Some(off_obj) = as_plain_object(offering) else {
        return false;
    };
    if off_obj.get("enabled").and_then(Value::as_bool) != Some(true)
        || off_obj.get("stale").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    if let Some(m) = model.and_then(as_plain_object) {
        if m.get("registration_state").and_then(Value::as_str) == Some("disabled") {
            return false;
        }
    }
    let id = model
        .and_then(as_plain_object)
        .and_then(|m| m.get("model_id"))
        .and_then(Value::as_str)
        .or_else(|| {
            off_obj
                .get("model")
                .and_then(as_plain_object)
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
        })
        .or_else(|| off_obj.get("pending_model_id").and_then(Value::as_str))
        .unwrap_or("");
    let caps: Vec<String> = off_obj
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    !is_chat_picker_excluded(id, &caps)
}

/// Returns `true` when an offering was silently enabled by automatic catalog
/// reconciliation or live provider discovery (`enablement_source == "auto_admitted"`)
/// rather than explicitly enabled by the owner.
pub fn is_auto_admitted_offering(offering: &Value) -> bool {
    as_plain_object(offering)
        .and_then(|o| o.get("enablement_source"))
        .and_then(Value::as_str)
        == Some("auto_admitted")
}

/// Returns `true` when an offering (or its parent model when the offering omits
/// `metadata_provenance`) carries `"unverified"` metadata provenance.
pub fn is_unverified_offering(offering: &Value, model: Option<&Value>) -> bool {
    let off_prov = as_plain_object(offering)
        .and_then(|o| o.get("metadata_provenance"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(prov) = off_prov {
        return prov == "unverified";
    }
    model
        .and_then(as_plain_object)
        .and_then(|m| m.get("metadata_provenance"))
        .and_then(Value::as_str)
        == Some("unverified")
}

/// Structural per-`ProviderAccess` opt-out policy derived strictly from the
/// owner's existing non-stale chat offerings on that access.
///
/// Preserves zero-friction immediate callability on fresh/uncurated accesses
/// and for new official releases from enabled creators, while preventing
/// auto-discovery / curated reconciliation from silently enabling models that
/// violate explicit owner opt-outs:
/// 1. Speed-premium accelerated variants (`-fast`, `-highspeed`, etc.) never
///    silently auto-enable (they stay `catalog_default` for explicit 1-click
///    owner opt-in), and preview/variant offerings of an explicitly disabled
///    base model on this access stay disabled (e.g. `step-5-preview` when
///    `step-5` is disabled).
/// 2. Any new offering for a creator whose existing chat offerings on this
///    access are 100% disabled (`disabled > 0 && enabled == 0`).
/// 3. Unverified mystery wire IDs (`metadata_provenance == "unverified"`) on
///    an access that already has existing chat offerings.
/// 4. Non-official (`pending_metadata`) offerings on an owner-curated access
///    (one with disabled chat offerings) whose creator is `"custom"` or has
///    zero enabled offerings on this access.
#[derive(Clone, Debug, Default)]
pub struct AccessAutoEnablePolicy {
    disabled_models: BTreeSet<(String, String)>,
    enabled_models: BTreeSet<(String, String)>,
    disabled_by_creator: BTreeMap<String, usize>,
    enabled_by_creator: BTreeMap<String, usize>,
    has_any_existing_chat_offering: bool,
    has_owner_disabled_chat_offering: bool,
}

impl AccessAutoEnablePolicy {
    /// Build the opt-out policy for one `provider_access_id` from a slice of
    /// offering JSON objects.
    pub fn from_offerings_for_access(offerings: &[Value], provider_access_id: &str) -> Self {
        let mut policy = Self::default();
        for o in offerings.iter().filter_map(as_plain_object) {
            if py_text_or_empty(o.get("provider_access_id")) != provider_access_id {
                continue;
            }
            if o.get("stale").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(m) = o.get("model").and_then(as_plain_object) else {
                continue;
            };
            let cid = py_text_or_empty(m.get("creator_id")).to_ascii_lowercase();
            let mid = py_text_or_empty(m.get("model_id")).to_ascii_lowercase();
            if cid.is_empty() || mid.is_empty() {
                continue;
            }
            let caps: Vec<String> = o
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if is_chat_picker_excluded(&mid, &caps) {
                continue;
            }
            policy.has_any_existing_chat_offering = true;
            if o.get("enabled").and_then(Value::as_bool) == Some(false) {
                policy.has_owner_disabled_chat_offering = true;
                policy.disabled_models.insert((cid.clone(), mid));
                *policy.disabled_by_creator.entry(cid).or_default() += 1;
            } else {
                policy.enabled_models.insert((cid.clone(), mid));
                *policy.enabled_by_creator.entry(cid).or_default() += 1;
            }
        }
        policy
    }

    /// Build the opt-out policy for one `provider_access_id` directly from a
    /// `tofu.model-routing/v2` document.
    pub fn from_document_access(document: &Value, provider_access_id: &str) -> Self {
        let Some(offerings) = document.get("offerings").and_then(Value::as_array) else {
            return Self::default();
        };
        Self::from_offerings_for_access(offerings, provider_access_id)
    }

    /// Returns `true` when admitting `(creator_id, model_id)` as immediately
    /// callable (`enabled: true, enablement_source: "auto_admitted"`) respects
    /// the owner's existing opt-outs on this access. When `false`, callers
    /// admit the offering as `enabled: false, enablement_source: "catalog_default"`
    /// without credential grants so it remains visible for explicit 1-click
    /// opt-in without silently becoming callable.
    pub fn allows_auto_enable(
        &self,
        creator_id: &str,
        model_id: &str,
        is_official: bool,
        provenance: &str,
    ) -> bool {
        let creator_lc = creator_id.trim().to_ascii_lowercase();
        let model_lc = model_id.trim().to_ascii_lowercase();
        if creator_lc.is_empty() || model_lc.is_empty() {
            return false;
        }
        // 1. Speed-premium accelerated variants (`-fast`, `-highspeed`, ...)
        //    charge higher per-token rates or subscription quota multipliers
        //    for identical intelligence; never silently auto-enable them unless
        //    the owner explicitly enables them.
        if crate::creator_identity::is_speed_premium_model_id(&model_lc) {
            return false;
        }
        // Direct match or preview/variant of an explicitly disabled base model.
        if self
            .disabled_models
            .contains(&(creator_lc.clone(), model_lc.clone()))
            && !self
                .enabled_models
                .contains(&(creator_lc.clone(), model_lc.clone()))
        {
            return false;
        }
        let base_lc = strip_speed_variant_suffix(&model_lc).to_ascii_lowercase();
        if base_lc != model_lc
            && self
                .disabled_models
                .contains(&(creator_lc.clone(), base_lc.clone()))
            && !self.enabled_models.contains(&(creator_lc.clone(), base_lc))
        {
            return false;
        }
        // 2. Creator-level opt-out: every existing non-stale chat offering for
        //    this creator on this access is disabled.
        let disabled_for_creator = self
            .disabled_by_creator
            .get(&creator_lc)
            .copied()
            .unwrap_or(0);
        let enabled_for_creator = self
            .enabled_by_creator
            .get(&creator_lc)
            .copied()
            .unwrap_or(0);
        if disabled_for_creator > 0 && enabled_for_creator == 0 {
            return false;
        }
        // 3. Unverified mystery wire IDs never auto-enable on populated accesses.
        if provenance == "unverified" && self.has_any_existing_chat_offering {
            return false;
        }
        // 4. On an owner-curated access (which already has disabled chat
        //    offerings), unrecognized (`!is_official`) models from the `"custom"`
        //    catch-all bucket or from a creator with zero enabled offerings
        //    stay `catalog_default` until explicitly enabled by the owner.
        if !is_official
            && self.has_owner_disabled_chat_offering
            && (creator_lc == "custom" || enabled_for_creator == 0)
        {
            return false;
        }
        true
    }
}

fn creator_display_name(creator_id: &str) -> String {
    crate::creator_identity::creator_display_name(creator_id)
}

fn pricing_row_to_list_pricing(row: &Map<String, Value>) -> Option<Value> {
    let inp = row.get("input").and_then(Value::as_f64)?;
    let out = row.get("output").and_then(Value::as_f64)?;
    if !inp.is_finite() || !out.is_finite() || (inp <= 0.0 && out <= 0.0) {
        return None;
    }
    let currency = row
        .get("currency")
        .and_then(Value::as_str)
        .filter(|c| matches!(*c, "USD" | "CNY"))
        .unwrap_or("USD");
    let mut lp = Map::new();
    lp.insert("input".into(), json!(inp));
    lp.insert("output".into(), json!(out));
    lp.insert("currency".into(), Value::String(currency.to_owned()));
    lp.insert("unit".into(), Value::String("per_million_tokens".into()));
    if let Some(cr_mul) = row.get("cacheReadMul").and_then(Value::as_f64) {
        if cr_mul > 0.0 && inp > 0.0 {
            let cr = ((inp * cr_mul) * 1_000_000.0).round() / 1_000_000.0;
            lp.insert("cache_read".into(), json!(cr));
        }
    }
    if let Some(cw_mul) = row.get("cacheWriteMul").and_then(Value::as_f64) {
        if cw_mul > 0.0 && inp > 0.0 && (cw_mul - 1.0).abs() > f64::EPSILON {
            let cw = ((inp * cw_mul) * 1_000_000.0).round() / 1_000_000.0;
            lp.insert("cache_write".into(), json!(cw));
        }
    }
    Some(Value::Object(lp))
}

fn lookup_pricing_ci<'a>(
    pricing_lower: &'a BTreeMap<String, &'a Map<String, Value>>,
    model_id: &str,
) -> Option<&'a Map<String, Value>> {
    let lower = model_id.to_ascii_lowercase();
    if let Some(row) = pricing_lower.get(&lower) {
        return Some(*row);
    }
    let stripped = strip_routing_decoration(model_id).to_ascii_lowercase();
    pricing_lower.get(&stripped).copied()
}

/// Build a deterministic snapshot of the active built-in catalog merged with
/// any verified signed cloud catalog overlay.
pub fn build_builtin_catalog_snapshot(
    provider_templates: &[Value],
    defaults: &ModelDefaultsTable,
    official_pricing_rows: &Map<String, Value>,
    media_facts: &BTreeMap<(String, String), Value>,
    active_overlay: Option<&CatalogOverlay>,
) -> BuiltinCatalogSnapshot {
    let mut pricing_lower: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    for (k, v) in official_pricing_rows {
        if let Some(obj) = as_plain_object(v) {
            pricing_lower.entry(k.to_ascii_lowercase()).or_insert(obj);
        }
    }

    let mut creators: BTreeMap<String, Value> = BTreeMap::new();
    let mut models: BTreeMap<(String, String), Map<String, Value>> = BTreeMap::new();
    let mut curated_recipes: BTreeMap<String, Vec<CuratedOfferingSpec>> = BTreeMap::new();
    let mut retired_by_provider: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut wire_mappings: BTreeMap<String, (String, String, Option<String>)> = BTreeMap::new();
    let mut deprecated_aliases: BTreeMap<String, (String, String)> = BTreeMap::new();

    let ensure_creator = |map: &mut BTreeMap<String, Value>, cid: &str| {
        map.entry(cid.to_owned()).or_insert_with(|| {
            json!({
                "creator_id": cid,
                "name": creator_display_name(cid),
            })
        });
    };

    // 1. Harvest official OpenAI contract models & curated provider offering recipes.
    let mut openai_contract_ctx = 1_050_000_i64;
    let mut openai_contract_max_out = 128_000_i64;

    for tpl in provider_templates {
        let Some(obj) = as_plain_object(tpl) else {
            continue;
        };
        let key = py_text_or_empty(obj.get("key"));
        if key.is_empty() {
            continue;
        }
        let brand = py_text_or_empty(obj.get("brand"));
        if let Some(retired) = obj.get("retired_model_ids").and_then(Value::as_array) {
            let set: BTreeSet<String> = retired
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect();
            if !set.is_empty() {
                retired_by_provider.insert(key.clone(), set);
            }
        }

        if key == "openai" {
            if let Some(contract) = obj.get("contract").and_then(as_plain_object) {
                if let Some(ctx) = contract.get("context_window").and_then(as_exact_i64) {
                    openai_contract_ctx = ctx;
                }
                if let Some(mot) = contract.get("max_output_tokens").and_then(as_exact_i64) {
                    openai_contract_max_out = mot;
                }
                if let Some(alias_map) = contract.get("alias").and_then(as_plain_object) {
                    for (alias, target) in alias_map {
                        if let Some(target_id) = target.as_str() {
                            deprecated_aliases.insert(
                                alias.trim().to_ascii_lowercase(),
                                ("openai".to_owned(), target_id.to_owned()),
                            );
                        }
                    }
                }
                if let Some(cmodels) = contract.get("models").and_then(as_plain_object) {
                    for (mid, spec_val) in cmodels {
                        let Some(spec) = as_plain_object(spec_val) else {
                            continue;
                        };
                        ensure_creator(&mut creators, "openai");
                        let display_name = spec
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| canonical_display_name(mid));
                        let mut m = Map::new();
                        m.insert("creator_id".into(), Value::String("openai".into()));
                        m.insert("model_id".into(), Value::String(mid.clone()));
                        m.insert("display_name".into(), Value::String(display_name));
                        m.insert("capabilities".into(), json!(["text", "vision", "thinking"]));
                        m.insert(
                            "context_window".into(),
                            Value::from(
                                spec.get("context_window")
                                    .and_then(as_exact_i64)
                                    .unwrap_or(openai_contract_ctx),
                            ),
                        );
                        m.insert(
                            "max_output_tokens".into(),
                            Value::from(
                                spec.get("max_output_tokens")
                                    .and_then(as_exact_i64)
                                    .unwrap_or(openai_contract_max_out),
                            ),
                        );
                        m.insert("quality_rank".into(), json!(90.0));
                        m.insert("lifecycle".into(), Value::String("stable".into()));
                        if let (Some(inp), Some(out)) = (
                            spec.get("input").and_then(Value::as_f64),
                            spec.get("output").and_then(Value::as_f64),
                        ) {
                            let mut lp = json!({
                                "input": inp,
                                "output": out,
                                "currency": "USD",
                                "unit": "per_million_tokens",
                            });
                            if let Some(cr) = spec.get("cached_input").and_then(Value::as_f64) {
                                lp["cache_read"] = json!(cr);
                            }
                            if let Some(cw) = spec.get("cache_write").and_then(Value::as_f64) {
                                lp["cache_write"] = json!(cw);
                            }
                            m.insert("list_pricing".into(), lp);
                        }
                        models.insert(("openai".to_owned(), mid.clone()), m);
                    }
                }
            }
        }

        let is_curated = obj.get("catalog_mode").and_then(Value::as_str) == Some("curated")
            || matches!(
                key.as_str(),
                "openai"
                    | "deepseek"
                    | "anthropic"
                    | "gemini"
                    | "opencode_go"
                    | "kimi"
                    | "kimi_code"
            );
        let mut template_specs: Vec<CuratedOfferingSpec> = Vec::new();
        if let Some(recipes) = obj.get("offering_recipes").and_then(Value::as_array) {
            for recipe in recipes.iter().filter_map(as_plain_object) {
                let raw_mid = py_text_or_empty(recipe.get("model_id"));
                let raw_mid = raw_mid.trim();
                if raw_mid.is_empty() {
                    continue;
                }
                let bare = raw_mid.rsplit_once('/').map_or(raw_mid, |(_, t)| t);
                let Some(cid) = creator_family(raw_mid)
                    .or_else(|| creator_family(bare))
                    .or_else(|| brand_family(&brand))
                else {
                    continue;
                };
                ensure_creator(&mut creators, cid);
                // Canonicalize template recipe spelling variants (e.g. `qwen-3.8-27b` vs
                // canonical `qwen3.8-27b` in `model_inference_defaults.json`) so the
                // built-in catalog never emits duplicate alias rows while still mapping
                // the provider's wire ID cleanly to the canonical model.
                let canonical_mid: String = if defaults
                    .exact
                    .contains_key(&(cid.to_owned(), bare.to_owned()))
                {
                    bare.to_owned()
                } else if let Some(twins) = defaults.spelling.get(&spelling_identity(cid, bare)) {
                    if twins.len() == 1 {
                        twins[0].1.clone()
                    } else {
                        bare.to_owned()
                    }
                } else {
                    bare.to_owned()
                };
                if !raw_mid.eq_ignore_ascii_case(&canonical_mid) {
                    wire_mappings.insert(
                        raw_mid.to_ascii_lowercase(),
                        (cid.to_owned(), canonical_mid.clone(), None),
                    );
                }
                if !bare.eq_ignore_ascii_case(&canonical_mid) {
                    wire_mappings.insert(
                        bare.to_ascii_lowercase(),
                        (cid.to_owned(), canonical_mid.clone(), Some(key.clone())),
                    );
                }
                let wire_id = recipe
                    .get("request_ids")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(raw_mid)
                    .to_owned();
                if !wire_id.eq_ignore_ascii_case(&canonical_mid) {
                    wire_mappings.insert(
                        wire_id.to_ascii_lowercase(),
                        (cid.to_owned(), canonical_mid.clone(), Some(key.clone())),
                    );
                }
                let recipe_caps: Vec<String> = recipe
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let clean_model_caps: Vec<String> = recipe_caps
                    .iter()
                    .filter(|c| c.as_str() != "cheap")
                    .cloned()
                    .collect();
                let recipe_ctx = recipe
                    .get("context_window")
                    .and_then(as_exact_i64)
                    .filter(|&v| v > 0);
                let recipe_mot = recipe
                    .get("max_output_tokens")
                    .and_then(as_exact_i64)
                    .filter(|&v| v > 0);
                let recipe_name = recipe
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                let entry = models
                    .entry((cid.to_owned(), canonical_mid.clone()))
                    .or_insert_with(|| {
                        let mut m = Map::new();
                        m.insert("creator_id".into(), Value::String(cid.to_owned()));
                        m.insert("model_id".into(), Value::String(canonical_mid.clone()));
                        m.insert(
                            "display_name".into(),
                            Value::String(
                                recipe_name
                                    .clone()
                                    .unwrap_or_else(|| canonical_display_name(&canonical_mid)),
                            ),
                        );
                        m.insert(
                            "capabilities".into(),
                            Value::Array(if clean_model_caps.is_empty() {
                                vec![Value::String("text".into())]
                            } else {
                                clean_model_caps
                                    .iter()
                                    .cloned()
                                    .map(Value::String)
                                    .collect()
                            }),
                        );
                        m.insert(
                            "context_window".into(),
                            Value::from(recipe_ctx.unwrap_or(128_000)),
                        );
                        if let Some(mot) = recipe_mot {
                            m.insert("max_output_tokens".into(), Value::from(mot));
                        }
                        m.insert("quality_rank".into(), json!(50.0));
                        m
                    });
                // Upgrade capabilities / context / max_output_tokens from official templates.
                if !clean_model_caps.is_empty() {
                    let cur_len = entry
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    if clean_model_caps.len() > cur_len {
                        entry.insert(
                            "capabilities".into(),
                            Value::Array(
                                clean_model_caps
                                    .iter()
                                    .cloned()
                                    .map(Value::String)
                                    .collect(),
                            ),
                        );
                    }
                }
                if let Some(ctx) = recipe_ctx {
                    let cur = entry
                        .get("context_window")
                        .and_then(as_exact_i64)
                        .unwrap_or(0);
                    if ctx > cur {
                        entry.insert("context_window".into(), Value::from(ctx));
                    }
                }
                if let Some(mot) = recipe_mot {
                    if !entry.contains_key("max_output_tokens") {
                        entry.insert("max_output_tokens".into(), Value::from(mot));
                    }
                }

                if is_curated {
                    template_specs.push(CuratedOfferingSpec {
                        creator_id: cid.to_owned(),
                        model_id: canonical_mid,
                        wire_model_id: wire_id,
                        display_name: recipe_name,
                        capabilities: if recipe_caps.is_empty() {
                            vec!["text".to_owned()]
                        } else {
                            recipe_caps
                        },
                        context_window: recipe_ctx,
                        max_output_tokens: recipe_mot,
                        inference_profile: recipe.get("inference_profile").cloned(),
                        metadata_provenance: Some("official_catalog".to_owned()),
                    });
                }
            }
        }
        if is_curated && !template_specs.is_empty() {
            curated_recipes.insert(key, template_specs);
        }
    }

    // 2. Harvest every official model declared in `model_inference_defaults.json`.
    //    This guarantees built-in models like `hy4-flash`, `step-5`, `MiniMax-M4`,
    //    `glm-5.4`, `gemini-4-neon`, `gpt-6.3-astra`, and `deepseek-v4.1-flash-1214`
    //    are always present in the built-in snapshot even if not listed on a template.
    let info_state = ModelInfoState::default();
    for ((cid, mid), def_entry) in &defaults.exact {
        ensure_creator(&mut creators, cid);
        let entry = models.entry((cid.clone(), mid.clone())).or_insert_with(|| {
            let mut m = Map::new();
            m.insert("creator_id".into(), Value::String(cid.clone()));
            m.insert("model_id".into(), Value::String(mid.clone()));
            let dn = lookup_pricing_ci(&pricing_lower, mid)
                .and_then(|p| p.get("name").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| canonical_display_name(mid));
            m.insert("display_name".into(), Value::String(dn));
            let mut caps = vec!["text".to_owned()];
            if def_entry
                .profile
                .get("reasoning")
                .and_then(|r| r.get("support"))
                .and_then(Value::as_str)
                == Some("supported")
            {
                caps.push("thinking".to_owned());
            }
            m.insert(
                "capabilities".into(),
                Value::Array(caps.into_iter().map(Value::String).collect()),
            );
            m.insert("context_window".into(), Value::from(128_000));
            m.insert("quality_rank".into(), json!(50.0));
            m
        });
        entry.insert("inference_profile".into(), def_entry.profile.clone());
        if def_entry
            .profile
            .get("reasoning")
            .and_then(|r| r.get("support"))
            .and_then(Value::as_str)
            == Some("supported")
        {
            if let Some(caps) = entry.get_mut("capabilities").and_then(Value::as_array_mut) {
                let is_media = caps.iter().any(|c| {
                    c.as_str()
                        .is_some_and(|s| NON_CHAT_TASK_CAPABILITIES.contains(&s))
                });
                if !is_media && !caps.iter().any(|c| c.as_str() == Some("thinking")) {
                    caps.push(Value::String("thinking".into()));
                }
            }
        }
    }

    // 3. Harvest official media models from `media_model_facts.json`.
    for ((cid, mid), facts) in media_facts {
        let Some(fobj) = as_plain_object(facts) else {
            continue;
        };
        let cap = match fobj.get("kind").and_then(Value::as_str) {
            Some("video_generation") => "video_gen",
            Some("image_generation") => "image_gen",
            Some("audio_generation") => "audio_gen",
            Some("speech_synthesis") => "tts",
            Some("speech_recognition") => "transcription",
            Some("embedding") => "embedding",
            Some("reranking") => "reranking",
            _ => continue,
        };
        ensure_creator(&mut creators, cid);
        let entry = models.entry((cid.clone(), mid.clone())).or_insert_with(|| {
            let mut m = Map::new();
            m.insert("creator_id".into(), Value::String(cid.clone()));
            m.insert("model_id".into(), Value::String(mid.clone()));
            m.insert(
                "display_name".into(),
                Value::String(canonical_display_name(mid)),
            );
            m.insert("capabilities".into(), json!([cap]));
            m.insert("context_window".into(), Value::from(128_000));
            m.insert("quality_rank".into(), json!(50.0));
            m
        });
        if let Some(mp) = fobj.get("media_pricing") {
            entry.insert("media_pricing".into(), mp.clone());
        }
        if let Some(mp) = fobj.get("media_profile") {
            entry.insert("media_profile".into(), mp.clone());
        }
    }

    // 4. Enrich every harvested built-in model with exact static context window,
    //    official release date, and official list pricing.
    let mut release_dates = Map::new();
    let mut context_windows: BTreeMap<String, i64> = BTreeMap::new();
    let mut models_by_lower: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut exact_defaults: BTreeMap<(String, String), ModelDefaultsEntry> = defaults.exact.clone();

    for ((cid, mid), mobj) in &mut models {
        let lower_mid = mid.to_ascii_lowercase();
        let bucket = models_by_lower.entry(lower_mid.clone()).or_default();
        let key = (cid.clone(), mid.clone());
        if !bucket.contains(&key) {
            bucket.push(key);
        }

        if let Ok(profile) = op_static_context_profile(&info_state, &json!({"model": mid})) {
            if profile.get("exact").and_then(Value::as_bool) == Some(true) {
                if let Some(win) = profile.get("window").and_then(as_exact_i64) {
                    if win > 0 {
                        mobj.insert("context_window".into(), Value::from(win));
                        context_windows.insert(lower_mid.clone(), win);
                    }
                }
            }
        }
        if let Some(ctx) = mobj.get("context_window").and_then(as_exact_i64) {
            if ctx > 0 {
                context_windows.entry(lower_mid.clone()).or_insert(ctx);
            }
        }
        if let Ok(Value::String(date)) = op_release_date(&json!({"model": mid})) {
            if !date.is_empty() {
                release_dates.insert(mid.clone(), Value::String(date.clone()));
                release_dates.insert(lower_mid.clone(), Value::String(date));
            }
        }
        if !mobj.contains_key("list_pricing") {
            if let Some(prow) = lookup_pricing_ci(&pricing_lower, mid) {
                if let Some(lp) = pricing_row_to_list_pricing(prow) {
                    mobj.insert("list_pricing".into(), lp);
                }
                if let Some(pname) = prow.get("name").and_then(Value::as_str) {
                    if !pname.trim().is_empty()
                        && mobj.get("display_name").and_then(Value::as_str)
                            == Some(canonical_display_name(mid).as_str())
                    {
                        mobj.insert("display_name".into(), Value::String(pname.to_owned()));
                    }
                }
            }
        }
    }

    let mut overlay_models: BTreeMap<(String, String), Value> = models
        .into_iter()
        .map(|(k, v)| (k, Value::Object(v)))
        .collect();
    let mut overlay_media = media_facts.clone();
    let mut overlay_pricing = official_pricing_rows.clone();
    let mut catalog_version = "builtin".to_owned();
    let mut published_at = String::new();
    let mut verified_key_id = String::new();

    // 5. Layer active verified signed cloud overlay on top so signed cloud facts
    //    always win over compiled-in defaults.
    if let Some(ov) = active_overlay {
        catalog_version = ov.catalog_version.clone();
        published_at = ov.published_at.clone();
        verified_key_id = ov.verified_key_id.clone();
        for (k, v) in &ov.creators {
            creators.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.models {
            let lower_mid = k.1.to_ascii_lowercase();
            let bucket = models_by_lower.entry(lower_mid).or_default();
            if !bucket.contains(k) {
                bucket.push(k.clone());
            }
            overlay_models.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.inference_defaults.exact {
            exact_defaults.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.release_dates {
            release_dates.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.context_windows {
            context_windows.insert(k.clone(), *v);
        }
        for (k, v) in &ov.media_facts {
            overlay_media.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.wire_mappings {
            wire_mappings.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.deprecated_aliases {
            deprecated_aliases.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.pricing_rows {
            overlay_pricing.insert(k.clone(), v.clone());
        }
    }

    let mut spelling: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
    for key in exact_defaults.keys() {
        spelling
            .entry(spelling_identity(&key.0, &key.1))
            .or_default()
            .push(key.clone());
    }
    let inference_defaults = ModelDefaultsTable {
        exact: exact_defaults,
        spelling,
    };

    // Compute deterministic SHA-256 catalog digest over sorted active catalog state.
    let mut digest_buf = String::with_capacity(4096);
    digest_buf.push_str("v3|");
    digest_buf.push_str(&catalog_version);
    digest_buf.push('|');
    digest_buf.push_str(&published_at);
    digest_buf.push('\n');
    for ((cid, mid), mval) in &overlay_models {
        digest_buf.push_str(cid);
        digest_buf.push('/');
        digest_buf.push_str(mid);
        digest_buf.push(':');
        if let Some(ctx) = mval.get("context_window").and_then(as_exact_i64) {
            digest_buf.push_str(&ctx.to_string());
        }
        digest_buf.push(':');
        if let Some(mot) = mval.get("max_output_tokens").and_then(as_exact_i64) {
            digest_buf.push_str(&mot.to_string());
        }
        digest_buf.push(':');
        if let Some(rd) = release_dates.get(mid).and_then(Value::as_str) {
            digest_buf.push_str(rd);
        }
        digest_buf.push('\n');
    }
    for (prov, specs) in &curated_recipes {
        digest_buf.push_str("recipe:");
        digest_buf.push_str(prov);
        digest_buf.push('=');
        for spec in specs {
            digest_buf.push_str(&spec.creator_id);
            digest_buf.push('/');
            digest_buf.push_str(&spec.model_id);
            digest_buf.push(',');
        }
        digest_buf.push('\n');
    }
    let digest = sha256_hex(digest_buf.as_bytes());

    let (
        provider_templates,
        retired_template_keys,
        mcp_catalog,
        retired_mcp_ids,
        skills_catalog,
        retired_skill_ids,
        skipped_incompatible_items,
    ) = if let Some(ov) = active_overlay {
        (
            ov.provider_templates.clone(),
            ov.retired_template_keys.clone(),
            ov.mcp_catalog.clone(),
            ov.retired_mcp_ids.clone(),
            ov.skills_catalog.clone(),
            ov.retired_skill_ids.clone(),
            ov.skipped_incompatible_items,
        )
    } else {
        (
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeSet::new(),
            0,
        )
    };

    let overlay = CatalogOverlay {
        catalog_version,
        published_at,
        verified_key_id,
        creators,
        models: overlay_models,
        models_by_lower,
        inference_defaults,
        release_dates,
        context_windows,
        media_facts: overlay_media,
        wire_mappings,
        deprecated_aliases,
        pricing_rows: overlay_pricing,
        provider_templates,
        retired_template_keys,
        mcp_catalog,
        retired_mcp_ids,
        skills_catalog,
        retired_skill_ids,
        skipped_incompatible_items,
    };

    BuiltinCatalogSnapshot {
        overlay,
        curated_recipes,
        retired_by_provider,
        digest,
    }
}

fn collect_revoked_models(document: &Value) -> BTreeSet<(String, String, String)> {
    let mut out = BTreeSet::new();
    let Some(revs) = document.get("revocation_history").and_then(Value::as_array) else {
        return out;
    };
    for row in revs.iter().filter_map(as_plain_object) {
        if row.get("model_revoked").and_then(Value::as_bool) == Some(true) {
            let cid = py_text_or_empty(row.get("credential_id"));
            let creator = py_text_or_empty(row.get("creator_id"));
            let model = py_text_or_empty(row.get("model_id"));
            if !cid.is_empty() && !creator.is_empty() && !model.is_empty() {
                out.insert((cid, creator, model));
            }
        }
    }
    out
}

fn collect_revoked_wires(document: &Value) -> BTreeSet<(String, String, String, String)> {
    let mut out = BTreeSet::new();
    let Some(revs) = document.get("revocation_history").and_then(Value::as_array) else {
        return out;
    };
    for row in revs.iter().filter_map(as_plain_object) {
        let cid = py_text_or_empty(row.get("credential_id"));
        let creator = py_text_or_empty(row.get("creator_id"));
        let model = py_text_or_empty(row.get("model_id"));
        if cid.is_empty() || creator.is_empty() || model.is_empty() {
            continue;
        }
        if let Some(wires) = row.get("excluded_wire_model_ids").and_then(Value::as_array) {
            for w in wires.iter().filter_map(Value::as_str) {
                let wt = w.trim();
                if !wt.is_empty() {
                    out.insert((
                        cid.clone(),
                        creator.clone(),
                        model.clone(),
                        wt.to_ascii_lowercase(),
                    ));
                }
            }
        }
    }
    out
}

fn template_key_for_provider_id(provider_id: &str) -> Option<&str> {
    match provider_id {
        "openai" | "sub_credit_codex" => Some("openai"),
        "deepseek" => Some("deepseek"),
        "anthropic" | "sub_credit_claude" | "oauth_claude" => Some("anthropic"),
        "gemini" | "sub_credit_antigravity" => Some("gemini"),
        "kimi" | "sub_credit_kimi" => Some("kimi"),
        "opencode_go" => Some("opencode_go"),
        other => Some(other),
    }
}

/// Idempotently reconcile an owner's `tofu.model-routing/v2` document against
/// the active built-in + verified cloud catalog snapshot and curated provider
/// recipes (plus optional Codex provisioned models):
/// 1. Adds absent official models and upgrades `pending_metadata` Models and
///    `pending_identity` Offerings to `ready`/`confirmed` WITHOUT touching
///    owner `enabled = false` switches, priorities, or credentials.
/// 2. Surfaces newly added curated models into enabled connected curated
///    providers/subscriptions (`codex`, `openai`, `deepseek`, `opencode_go`,
///    `claude`, `gemini`, `kimi`, etc.), strictly respecting existing offerings
///    (including disabled ones) and `revocation_history` tombstones.
pub fn reconcile_document_with_builtin_and_curated(
    document: &mut Value,
    snapshot: &BuiltinCatalogSnapshot,
    codex_curated: &[CuratedOfferingSpec],
    base_defaults: &ModelDefaultsTable,
    official_pricing_rows: &Map<String, Value>,
    base_media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Result<AutoReconcileReport, RoutingError> {
    reconcile_document_with_builtin_and_curated_scoped(
        document,
        snapshot,
        codex_curated,
        base_defaults,
        official_pricing_rows,
        base_media_facts,
        registered_dialects,
        ReconcileScope::FullCatalog,
    )
}

/// Build a filtered overlay containing ONLY the official models actually needed
/// by `document` (matching `pending_identity` Offerings, `pending_*` Models, or
/// curated models for enabled connected providers) so automatic startup /
/// read-path reconciliation never injects unrelated models into minimal documents.
fn build_targeted_overlay(
    document: &Value,
    snapshot: &BuiltinCatalogSnapshot,
    codex_curated: &[CuratedOfferingSpec],
) -> CatalogOverlay {
    let mut needed_keys: BTreeSet<(String, String)> = BTreeSet::new();

    // 1. Existing non-ready models in `doc["models"]`, PLUS already-ready models
    //    that still carry placeholder bare `["text"]` caps, placeholder context
    //    windows (`0 | 32768 | 128000`), or placeholder `quality_rank == 0.5`.
    if let Some(models) = document.get("models").and_then(Value::as_array) {
        for m in models.iter().filter_map(as_plain_object) {
            let state = m
                .get("registration_state")
                .and_then(Value::as_str)
                .unwrap_or("ready");
            if state == "disabled" {
                continue;
            }
            let needs_repair = state != "ready"
                || m.get("metadata_provenance").and_then(Value::as_str) != Some("official_catalog")
                || m.get("context_window")
                    .and_then(as_exact_i64)
                    .is_some_and(|c| matches!(c, 0 | UNKNOWN_CONTEXT_ADMISSION_BUDGET | 128_000))
                || m.get("quality_rank")
                    .and_then(as_finite_f64)
                    .is_some_and(|r| (r - 0.5).abs() < 1e-6)
                || m.get("capabilities")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.len() == 1 && a[0].as_str() == Some("text"));
            if needs_repair {
                let cid = py_text_or_empty(m.get("creator_id"));
                let mid = py_text_or_empty(m.get("model_id"));
                if let Some(found) = snapshot.overlay.lookup_model(&cid, &mid) {
                    let fc = py_text_or_empty(found.get("creator_id"));
                    let fm = py_text_or_empty(found.get("model_id"));
                    if !fc.is_empty() && !fm.is_empty() {
                        needed_keys.insert((fc, fm));
                    }
                }
            }
        }
    }

    // 2. Existing `pending_identity` Offerings (resolve via pending_model_id or deployment wire).
    let mut wire_by_off: BTreeMap<String, String> = BTreeMap::new();
    if let Some(deps) = document.get("deployments").and_then(Value::as_array) {
        for d in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(d.get("offering_id"));
            let wire = py_text_or_empty(d.get("wire_model_id"));
            if !oid.is_empty() && !wire.is_empty() {
                wire_by_off.entry(oid).or_insert(wire);
            }
        }
    }
    let mut access_provider: BTreeMap<String, String> = BTreeMap::new();
    if let Some(accesses) = document.get("provider_accesses").and_then(Value::as_array) {
        for a in accesses.iter().filter_map(as_plain_object) {
            let aid = py_text_or_empty(a.get("provider_access_id"));
            let pid = py_text_or_empty(a.get("provider_id"));
            if !aid.is_empty() && !pid.is_empty() {
                access_provider.insert(aid, pid);
            }
        }
    }
    if let Some(offs) = document.get("offerings").and_then(Value::as_array) {
        for o in offs.iter().filter_map(as_plain_object) {
            if o.get("identity_state").and_then(Value::as_str) != Some("pending_identity") {
                continue;
            }
            let aid = py_text_or_empty(o.get("provider_access_id"));
            let pid = access_provider.get(&aid).map(String::as_str);
            let oid = py_text_or_empty(o.get("offering_id"));
            let mut candidates: Vec<String> = Vec::new();
            if let Some(pm) = o.get("pending_model_id").and_then(Value::as_str) {
                if !pm.trim().is_empty() {
                    candidates.push(pm.trim().to_owned());
                }
            }
            if let Some(w) = wire_by_off.get(&oid) {
                candidates.push(w.clone());
            }
            for raw in candidates {
                if let Some((c, m)) = snapshot.overlay.resolve_mapped_identity(&raw, pid) {
                    if snapshot
                        .overlay
                        .models
                        .contains_key(&(c.clone(), m.clone()))
                    {
                        needed_keys.insert((c, m));
                        continue;
                    }
                }
                let norm = normalize_wire_identity(&raw, pid);
                for cand in [
                    raw.as_str(),
                    norm.stripped_wire.as_str(),
                    norm.canonical_slug.as_str(),
                ] {
                    let lower = cand.to_ascii_lowercase();
                    if let Some(matches) = snapshot.overlay.models_by_lower.get(&lower) {
                        if matches.len() == 1 {
                            needed_keys.insert(matches[0].clone());
                        } else if let Some(inferred) = norm.inferred_creator {
                            if let Some(exact) = matches.iter().find(|(c, _)| c == inferred) {
                                needed_keys.insert(exact.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Curated recipes for enabled connected providers/subscriptions.
    let enabled_conn_accesses: BTreeSet<String> = document
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|c| {
                    c.get("enabled").and_then(Value::as_bool) != Some(false)
                        && c.get("protocol").and_then(Value::as_str) != Some("local_cli")
                })
                .map(|c| py_text_or_empty(c.get("provider_access_id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let enabled_cred_accesses: BTreeSet<String> = document
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
                .map(|c| py_text_or_empty(c.get("provider_access_id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if let Some(accesses) = document.get("provider_accesses").and_then(Value::as_array) {
        for a in accesses.iter().filter_map(as_plain_object) {
            if a.get("enabled").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let aid = py_text_or_empty(a.get("provider_access_id"));
            let pid = py_text_or_empty(a.get("provider_id"));
            if !enabled_conn_accesses.contains(&aid) || !enabled_cred_accesses.contains(&aid) {
                continue;
            }
            let specs: &[CuratedOfferingSpec] = if pid == "oauth_codex" {
                codex_curated
            } else if let Some(tpl_key) = template_key_for_provider_id(&pid) {
                snapshot
                    .curated_recipes
                    .get(tpl_key)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            } else {
                &[]
            };
            for spec in specs {
                if crate::provider_capabilities::is_codex_chatgpt_account_provider(&pid)
                    && !crate::provider_capabilities::codex_chatgpt_account_supports_model(
                        &spec.model_id,
                    )
                {
                    continue;
                }
                if let Some(found) = snapshot
                    .overlay
                    .lookup_model(&spec.creator_id, &spec.model_id)
                {
                    let fc = py_text_or_empty(found.get("creator_id"));
                    let fm = py_text_or_empty(found.get("model_id"));
                    if !fc.is_empty() && !fm.is_empty() {
                        needed_keys.insert((fc, fm));
                    }
                }
            }
        }
    }

    let mut filtered_models = BTreeMap::new();
    let mut filtered_by_lower: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut filtered_creators = BTreeMap::new();
    for key in needed_keys {
        if let Some(mval) = snapshot.overlay.models.get(&key) {
            filtered_models.insert(key.clone(), mval.clone());
            filtered_by_lower
                .entry(key.1.to_ascii_lowercase())
                .or_default()
                .push(key.clone());
            if let Some(cval) = snapshot.overlay.creators.get(&key.0) {
                filtered_creators.insert(key.0.clone(), cval.clone());
            }
        }
    }

    CatalogOverlay {
        catalog_version: snapshot.overlay.catalog_version.clone(),
        published_at: snapshot.overlay.published_at.clone(),
        verified_key_id: snapshot.overlay.verified_key_id.clone(),
        creators: filtered_creators,
        models: filtered_models,
        models_by_lower: filtered_by_lower,
        inference_defaults: snapshot.overlay.inference_defaults.clone(),
        release_dates: snapshot.overlay.release_dates.clone(),
        context_windows: snapshot.overlay.context_windows.clone(),
        media_facts: snapshot.overlay.media_facts.clone(),
        wire_mappings: snapshot.overlay.wire_mappings.clone(),
        deprecated_aliases: snapshot.overlay.deprecated_aliases.clone(),
        pricing_rows: snapshot.overlay.pricing_rows.clone(),
        provider_templates: snapshot.overlay.provider_templates.clone(),
        retired_template_keys: snapshot.overlay.retired_template_keys.clone(),
        mcp_catalog: snapshot.overlay.mcp_catalog.clone(),
        retired_mcp_ids: snapshot.overlay.retired_mcp_ids.clone(),
        skills_catalog: snapshot.overlay.skills_catalog.clone(),
        retired_skill_ids: snapshot.overlay.retired_skill_ids.clone(),
        skipped_incompatible_items: snapshot.overlay.skipped_incompatible_items,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile_document_with_builtin_and_curated_scoped(
    document: &mut Value,
    snapshot: &BuiltinCatalogSnapshot,
    codex_curated: &[CuratedOfferingSpec],
    base_defaults: &ModelDefaultsTable,
    official_pricing_rows: &Map<String, Value>,
    base_media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
    scope: ReconcileScope,
) -> Result<AutoReconcileReport, RoutingError> {
    let mut report = AutoReconcileReport::default();
    if !document.is_object() {
        return Ok(report);
    }

    // Phase 1: Reconcile built-in + verified cloud overlay catalog models and
    // upgrade any matching `pending_identity` Offerings & `pending_metadata` Models.
    let targeted_storage;
    let effective_overlay: &CatalogOverlay = match scope {
        ReconcileScope::FullCatalog => &snapshot.overlay,
        ReconcileScope::Targeted => {
            targeted_storage = build_targeted_overlay(document, snapshot, codex_curated);
            &targeted_storage
        }
    };
    let overlay_stats = reconcile_document_with_catalog_overlay(
        document,
        effective_overlay,
        base_defaults,
        official_pricing_rows,
        base_media_facts,
        registered_dialects,
    )?;
    report.added_models = overlay_stats.added_models;
    report.upgraded_models = overlay_stats.upgraded_models;
    report.confirmed_offerings = overlay_stats.confirmed_offerings;
    report.changed = overlay_stats.changed;

    // Phase 1.5: Deterministically promote remaining non-`oauth_codex`
    // `pending_identity` Offerings whose wire/pending ID maps cleanly to an
    // unambiguous known creator via the unified `normalize_wire_identity`
    // normalizer (stripping `models/`, regional/creator/relay prefixes, and
    // channel tier suffixes). Non-chat endpoints receive exact `model_kind`
    // and non-chat capability tags; unknown official models stay honestly
    // `registration_state: "pending_metadata"` (NEVER fabricating prices or
    // `ready` status), and owner `enabled` switches & revocations are preserved.
    let phase15_confirmed = promote_deterministic_pending_offerings(document)?;
    if phase15_confirmed > 0 {
        report.confirmed_offerings += phase15_confirmed;
        report.changed = true;
    }

    // Phase 2: Surface newly added curated models on enabled connected curated
    // providers/subscriptions while honoring existing offerings (even disabled)
    // and revocation tombstones.
    let revoked_models = collect_revoked_models(document);
    let revoked_wires = collect_revoked_wires(document);

    // Index current catalog models.
    let mut models_by_key: BTreeMap<(String, String), Value> = BTreeMap::new();
    let mut models_by_lower: BTreeMap<String, (String, String)> = BTreeMap::new();
    if let Some(models) = document.get("models").and_then(Value::as_array) {
        for m in models {
            if let Some(mobj) = as_plain_object(m) {
                let cid = py_text_or_empty(mobj.get("creator_id"));
                let mid = py_text_or_empty(mobj.get("model_id"));
                if !cid.is_empty() && !mid.is_empty() {
                    models_by_lower
                        .entry(mid.to_ascii_lowercase())
                        .or_insert_with(|| (cid.clone(), mid.clone()));
                    models_by_key.insert((cid, mid), m.clone());
                }
            }
        }
    }

    // Collect enabled provider accesses that have an enabled connection + credential.
    let accesses: Vec<(String, String)> = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|a| a.get("enabled").and_then(Value::as_bool) == Some(true))
                .map(|a| {
                    (
                        py_text_or_empty(a.get("provider_access_id")),
                        py_text_or_empty(a.get("provider_id")),
                    )
                })
                .filter(|(aid, pid)| !aid.is_empty() && !pid.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut primary_conn_by_access: BTreeMap<String, String> = BTreeMap::new();
    if let Some(conns) = document.get("connections").and_then(Value::as_array) {
        let mut by_access: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
        for c in conns.iter().filter_map(as_plain_object) {
            if c.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if c.get("protocol").and_then(Value::as_str) == Some("local_cli") {
                continue;
            }
            let aid = py_text_or_empty(c.get("provider_access_id"));
            let cid = py_text_or_empty(c.get("connection_id"));
            let prio = c.get("priority").and_then(as_exact_i64).unwrap_or(100);
            if !aid.is_empty() && !cid.is_empty() {
                by_access.entry(aid).or_default().push((prio, cid));
            }
        }
        for (aid, mut list) in by_access {
            list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            if let Some((_, cid)) = list.into_iter().next() {
                primary_conn_by_access.insert(aid, cid);
            }
        }
    }

    let mut enabled_creds_by_access: BTreeMap<String, Vec<(String, BTreeSet<String>, bool)>> =
        BTreeMap::new();
    if let Some(creds) = document.get("credentials").and_then(Value::as_array) {
        for c in creds.iter().filter_map(as_plain_object) {
            if c.get("enabled").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let aid = py_text_or_empty(c.get("provider_access_id"));
            let cid = py_text_or_empty(c.get("credential_id"));
            if aid.is_empty() || cid.is_empty() {
                continue;
            }
            let auth = c.get("authorization").and_then(as_plain_object);
            let conn_ids: BTreeSet<String> = auth
                .and_then(|a| a.get("connection_ids"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let has_scoped_codex_grants = auth
                .and_then(|a| a.get("codex_account_grants"))
                .and_then(as_plain_object)
                .is_some_and(|m| !m.is_empty());
            enabled_creds_by_access.entry(aid).or_default().push((
                cid,
                conn_ids,
                has_scoped_codex_grants,
            ));
        }
    }

    // Track existing offerings and deployments per access (including disabled ones
    // so an owner-disabled offering is NEVER duplicated or resurrected), plus
    // enabled confirmed offerings so missing non-revoked credential grants (for
    // example newly surfaced Codex models on credentials with `codex_account_grants`)
    // can be repaired cleanly.
    let mut existing_models_by_access: BTreeMap<String, BTreeSet<(String, String)>> =
        BTreeMap::new();
    let mut enabled_confirmed_models_by_access: BTreeMap<String, BTreeSet<(String, String)>> =
        BTreeMap::new();
    let mut existing_pending_by_access: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut offering_access_map: BTreeMap<String, String> = BTreeMap::new();
    let mut wires_by_offering: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(offs) = document.get("offerings").and_then(Value::as_array) {
        for o in offs.iter().filter_map(as_plain_object) {
            let aid = py_text_or_empty(o.get("provider_access_id"));
            let oid = py_text_or_empty(o.get("offering_id"));
            if !oid.is_empty() && !aid.is_empty() {
                offering_access_map.insert(oid, aid.clone());
            }
            if let Some(m) = o.get("model").and_then(as_plain_object) {
                let cid = py_text_or_empty(m.get("creator_id")).to_ascii_lowercase();
                let mid = py_text_or_empty(m.get("model_id")).to_ascii_lowercase();
                if !cid.is_empty() && !mid.is_empty() {
                    existing_models_by_access
                        .entry(aid.clone())
                        .or_default()
                        .insert((cid.clone(), mid.clone()));
                    if o.get("enabled").and_then(Value::as_bool) == Some(true)
                        && o.get("identity_state").and_then(Value::as_str) == Some("confirmed")
                    {
                        enabled_confirmed_models_by_access
                            .entry(aid.clone())
                            .or_default()
                            .insert((cid, mid));
                    }
                }
            }
            if let Some(pm) = o.get("pending_model_id").and_then(Value::as_str) {
                let pml = pm.trim().to_ascii_lowercase();
                if !pml.is_empty() {
                    existing_pending_by_access
                        .entry(aid.clone())
                        .or_default()
                        .insert(pml);
                }
            }
        }
    }
    let mut existing_wires_by_access: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(deps) = document.get("deployments").and_then(Value::as_array) {
        for d in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(d.get("offering_id"));
            let wire = py_text_or_empty(d.get("wire_model_id"))
                .trim()
                .to_ascii_lowercase();
            if !wire.is_empty() {
                if !oid.is_empty() {
                    wires_by_offering
                        .entry(oid.clone())
                        .or_default()
                        .push(wire.clone());
                }
                if let Some(aid) = offering_access_map.get(&oid) {
                    existing_wires_by_access
                        .entry(aid.clone())
                        .or_default()
                        .insert(wire);
                }
            }
        }
    }

    let mut new_offerings: Vec<Value> = Vec::new();
    let mut new_deployments: Vec<Value> = Vec::new();
    // (credential_id, creator_id, model_id)
    let mut new_grants: Vec<(String, String, String)> = Vec::new();
    // Existing `oauth_codex` offerings previously marked `stale: true` that are
    // now confirmed present in the live Codex accessible catalog.
    let mut unstale_codex_pairs: BTreeSet<(String, (String, String))> = BTreeSet::new();
    // Provider-specific offering `inference_profile` overrides declared on curated
    // recipes (e.g. `opencode_go`'s always-on `reasoning_effort` overriding a
    // creator model's official `thinking_type` default), keyed by both canonical
    // `(access_id, (creator_id, model_id))` and `(access_id, wire_model_id)` so
    // dated aliases served behind a shared provider wire (e.g.
    // `deepseek-v4.1-flash-1214` behind wire `deepseek-v4.1-flash`) also inherit
    // the exact provider offering profile.
    let mut curated_profile_by_model: BTreeMap<(String, (String, String)), Value> = BTreeMap::new();
    let mut curated_profile_by_wire: BTreeMap<(String, String), Value> = BTreeMap::new();

    for (access_id, provider_id) in accesses {
        let Some(conn_id) = primary_conn_by_access.get(&access_id).cloned() else {
            continue;
        };
        let Some(access_creds) = enabled_creds_by_access.get(&access_id) else {
            continue;
        };
        if access_creds.is_empty() {
            continue;
        }

        let specs: Vec<CuratedOfferingSpec> = if provider_id == "oauth_codex" {
            codex_curated.to_vec()
        } else if let Some(tpl_key) = template_key_for_provider_id(&provider_id) {
            snapshot
                .curated_recipes
                .get(tpl_key)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if specs.is_empty() {
            continue;
        }
        let retired = template_key_for_provider_id(&provider_id)
            .and_then(|k| snapshot.retired_by_provider.get(k));

        let access_policy = AccessAutoEnablePolicy::from_document_access(document, &access_id);
        let existing_models = existing_models_by_access
            .entry(access_id.clone())
            .or_default();
        let existing_wires = existing_wires_by_access
            .entry(access_id.clone())
            .or_default();
        let existing_pending = existing_pending_by_access
            .entry(access_id.clone())
            .or_default();

        for spec in specs {
            if crate::provider_capabilities::is_codex_chatgpt_account_provider(&provider_id)
                && (!crate::provider_capabilities::codex_chatgpt_account_supports_model(
                    &spec.model_id,
                ) || !crate::provider_capabilities::codex_chatgpt_account_supports_model(
                    &spec.wire_model_id,
                ))
            {
                continue;
            }
            if is_non_chat_auxiliary_endpoint(&spec.wire_model_id)
                || is_non_chat_auxiliary_endpoint(&spec.model_id)
            {
                continue;
            }
            if retired.is_some_and(|set| {
                set.contains(&spec.model_id.to_ascii_lowercase())
                    || set.contains(&spec.wire_model_id.to_ascii_lowercase())
            }) {
                continue;
            }
            let wire_lower = spec.wire_model_id.to_ascii_lowercase();
            let validated_spec_ip = spec.inference_profile.as_ref().filter(|ip| {
                crate::inference::validate_inference_profile(ip, "inference_profile").is_ok()
            });
            if let Some(ip) = validated_spec_ip {
                if !wire_lower.is_empty() {
                    curated_profile_by_wire
                        .entry((access_id.clone(), wire_lower.clone()))
                        .or_insert_with(|| ip.clone());
                }
            }
            // Resolve canonical (creator_id, model_id) from doc["models"].
            let canonical_pair =
                if models_by_key.contains_key(&(spec.creator_id.clone(), spec.model_id.clone())) {
                    Some((spec.creator_id.clone(), spec.model_id.clone()))
                } else {
                    models_by_lower
                        .get(&spec.model_id.to_ascii_lowercase())
                        .cloned()
                };
            let Some((cid, mid)) = canonical_pair else {
                continue;
            };
            let Some(model_val) = models_by_key.get(&(cid.clone(), mid.clone())) else {
                continue;
            };
            if model_val.get("registration_state").and_then(Value::as_str) == Some("disabled") {
                continue;
            }
            let pair_lower = (cid.to_ascii_lowercase(), mid.to_ascii_lowercase());
            if let Some(ip) = validated_spec_ip {
                curated_profile_by_model
                    .entry((access_id.clone(), pair_lower.clone()))
                    .or_insert_with(|| ip.clone());
            }

            // Respect revocation tombstones: if every reachable enabled credential
            // explicitly revoked this model or wire, never resurrect or grant it.
            // Note: credentials carrying `codex_account_grants` still authorize
            // models listed in `authorization.models` (checked first by traversal
            // and provider_routing), so non-revoked curated/live Codex models must
            // be granted there rather than left as uncallable orphan offerings.
            let eligible_creds: Vec<&str> = access_creds
                .iter()
                .filter(|(cred_id, conn_ids, _has_scoped)| {
                    (conn_ids.is_empty() || conn_ids.contains(&conn_id))
                        && !revoked_models.contains(&(cred_id.clone(), cid.clone(), mid.clone()))
                        && !revoked_wires.contains(&(
                            cred_id.clone(),
                            cid.clone(),
                            mid.clone(),
                            wire_lower.clone(),
                        ))
                })
                .map(|(cred_id, _, _)| cred_id.as_str())
                .collect();

            if existing_models.contains(&pair_lower)
                || existing_wires.contains(&wire_lower)
                || existing_pending.contains(&wire_lower)
                || existing_pending.contains(&mid.to_ascii_lowercase())
            {
                if provider_id == "oauth_codex" {
                    unstale_codex_pairs.insert((access_id.clone(), pair_lower.clone()));
                }
                // Repair orphaned enabled confirmed offerings (e.g., surfaced on
                // `oauth_codex` before scoped-credential grant support) without
                // ever touching disabled or revoked offerings.
                if enabled_confirmed_models_by_access
                    .get(&access_id)
                    .is_some_and(|set| set.contains(&pair_lower))
                {
                    for cred_id in eligible_creds {
                        new_grants.push((cred_id.to_owned(), cid.clone(), mid.clone()));
                    }
                }
                continue;
            }

            let all_revoked = access_creds.iter().all(|(cred_id, _, _)| {
                revoked_models.contains(&(cred_id.clone(), cid.clone(), mid.clone()))
                    || revoked_wires.contains(&(
                        cred_id.clone(),
                        cid.clone(),
                        mid.clone(),
                        wire_lower.clone(),
                    ))
            });
            if all_revoked {
                continue;
            }

            let model_caps: Vec<String> = model_val
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let allowed_set: BTreeSet<String> = model_caps.iter().cloned().collect();
            let mut off_caps: Vec<String> = spec
                .capabilities
                .iter()
                .filter(|c| allowed_set.contains(*c) || c.as_str() == "cheap")
                .cloned()
                .collect();
            if off_caps.is_empty() {
                off_caps = model_caps;
            }
            if off_caps.is_empty() {
                off_caps.push("text".to_owned());
            }

            let model_ctx = model_val
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET);
            let off_ctx = match spec.context_window {
                Some(c) if c > 0 => c.min(model_ctx),
                _ => model_ctx,
            };
            let off_mot = spec
                .max_output_tokens
                .or_else(|| model_val.get("max_output_tokens").and_then(as_exact_i64));
            let is_ready =
                model_val.get("registration_state").and_then(Value::as_str) == Some("ready");
            let prov = if is_ready {
                "official_catalog"
            } else {
                spec.metadata_provenance
                    .as_deref()
                    .unwrap_or("upstream_reported")
            };

            let offering_id = stable_id("off_cur", &[&access_id, &cid, &mid, &spec.wire_model_id]);
            let deployment_id = stable_id("dep_cur", &[&access_id, &conn_id, &spec.wire_model_id]);
            let off_caps_set: BTreeSet<String> = off_caps.iter().cloned().collect();
            let off_kind = crate::registration::model_kind_for_model(&mid, &off_caps_set);
            let off_tier = infer_service_tier(&provider_id, None, None, false);
            let offering_enabled = access_policy.allows_auto_enable(&cid, &mid, is_ready, prov);
            let enable_source = if offering_enabled {
                "auto_admitted"
            } else {
                "catalog_default"
            };

            let mut off = json!({
                "offering_id": offering_id,
                "provider_access_id": access_id,
                "identity_state": "confirmed",
                "model": {"creator_id": cid, "model_id": mid},
                "model_kind": off_kind,
                "service_tier": off_tier,
                "capabilities": off_caps,
                "context_window": off_ctx,
                "metadata_provenance": prov,
                "enabled": offering_enabled,
                "enablement_source": enable_source,
                "stale": false,
                "priority": 100,
            });
            if let Some(mot) = off_mot.filter(|&v| v > 0) {
                off["max_output_tokens"] = json!(mot);
            }
            // Always attach a curated provider recipe's validated offering-level
            // `inference_profile` — even when the creator model is already `ready`
            // — because third-party providers (e.g. `opencode_go`) can expose a
            // different reasoning wire format or `can_disable` contract than the
            // creator's official API.
            if let Some(ref ip) = spec.inference_profile {
                if crate::inference::validate_inference_profile(ip, "inference_profile").is_ok() {
                    off["inference_profile"] = ip.clone();
                }
            }
            new_offerings.push(off);
            new_deployments.push(json!({
                "deployment_id": deployment_id,
                "offering_id": offering_id,
                "connection_id": conn_id,
                "wire_model_id": spec.wire_model_id,
                "service_tier": off_tier,
                "identity_confidence": "high",
                "probe_status": "unprobed",
                "enabled": offering_enabled,
                "priority": 100,
            }));
            if offering_enabled {
                for cred_id in eligible_creds {
                    new_grants.push((cred_id.to_owned(), cid.clone(), mid.clone()));
                }
            }
            existing_models.insert(pair_lower);
            existing_wires.insert(wire_lower);
        }
    }

    if !new_offerings.is_empty() || !new_grants.is_empty() {
        let surfaced = new_offerings.len();
        let mut grants_added = false;
        if let Some(doc_obj) = document.as_object_mut() {
            if !new_offerings.is_empty() {
                if let Some(arr) = doc_obj
                    .entry("offerings".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                {
                    arr.extend(new_offerings);
                }
                if let Some(arr) = doc_obj
                    .entry("deployments".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                {
                    arr.extend(new_deployments);
                }
            }
            if let Some(creds) = doc_obj.get_mut("credentials").and_then(Value::as_array_mut) {
                for (target_cred, cid, mid) in new_grants {
                    for cred in creds.iter_mut().filter_map(Value::as_object_mut) {
                        if cred.get("credential_id").and_then(Value::as_str)
                            != Some(target_cred.as_str())
                        {
                            continue;
                        }
                        if let Some(models_arr) = cred
                            .get_mut("authorization")
                            .and_then(Value::as_object_mut)
                            .and_then(|a| a.get_mut("models"))
                            .and_then(Value::as_array_mut)
                        {
                            let already = models_arr.iter().filter_map(Value::as_object).any(|g| {
                                g.get("creator_id").and_then(Value::as_str) == Some(cid.as_str())
                                    && g.get("model_id").and_then(Value::as_str)
                                        == Some(mid.as_str())
                            });
                            if !already {
                                models_arr.push(json!({"creator_id": cid, "model_id": mid}));
                                grants_added = true;
                            }
                        }
                    }
                }
            }
        }
        if surfaced > 0 {
            report.surfaced_curated_offerings = surfaced;
            report.changed = true;
        } else if grants_added {
            report.changed = true;
        }
    }

    if !unstale_codex_pairs.is_empty()
        || !curated_profile_by_model.is_empty()
        || !curated_profile_by_wire.is_empty()
    {
        if let Some(offerings) = document
            .as_object_mut()
            .and_then(|d| d.get_mut("offerings"))
            .and_then(Value::as_array_mut)
        {
            for offering in offerings.iter_mut().filter_map(Value::as_object_mut) {
                let aid = py_text_or_empty(offering.get("provider_access_id"));
                let oid = py_text_or_empty(offering.get("offering_id"));
                let pair_opt = offering.get("model").and_then(as_plain_object).map(|m| {
                    (
                        py_text_or_empty(m.get("creator_id")).to_ascii_lowercase(),
                        py_text_or_empty(m.get("model_id")).to_ascii_lowercase(),
                    )
                });
                if offering.get("stale").and_then(Value::as_bool) == Some(true) {
                    if let Some(ref pair) = pair_opt {
                        if unstale_codex_pairs.contains(&(aid.clone(), pair.clone())) {
                            offering.insert("stale".to_owned(), Value::Bool(false));
                            report.changed = true;
                        }
                    }
                }
                let offering_matches_model_default = offering
                    .get("inference_profile")
                    .zip(pair_opt.as_ref().and_then(|pair| {
                        models_by_lower
                            .get(&pair.1)
                            .and_then(|k| models_by_key.get(k))
                            .and_then(|m| m.get("inference_profile"))
                    }))
                    .is_some_and(|(off_ip, model_ip)| off_ip == model_ip);
                if !has_configured_reasoning(offering.get("inference_profile"))
                    || offering_matches_model_default
                {
                    let matched_profile = pair_opt
                        .as_ref()
                        .and_then(|pair| curated_profile_by_model.get(&(aid.clone(), pair.clone())))
                        .or_else(|| {
                            wires_by_offering.get(&oid).and_then(|wires| {
                                wires.iter().find_map(|wire| {
                                    curated_profile_by_wire.get(&(aid.clone(), wire.clone()))
                                })
                            })
                        });
                    if let Some(ip) = matched_profile {
                        if offering.get("inference_profile") != Some(ip) {
                            offering.insert("inference_profile".to_owned(), ip.clone());
                            report.changed = true;
                        }
                    }
                }
            }
        }
    }

    // Phase 3: enforce verified provider capability boundaries on existing
    // catalog rows. The Codex ChatGPT-account endpoint rejects models outside
    // its accessible catalog with 400 model_not_found; keep those offerings
    // non-callable (stale) while leaving API-key routes of the same model
    // untouched. Owner `enabled` switches are preserved; the boundary is
    // expressed by the contract's existing `stale` flag (excluded from picker
    // listing, traversal, routing and credential re-grants).
    if enforce_codex_chatgpt_capability_boundary(document) {
        report.changed = true;
    }

    Ok(report)
}

fn enforce_codex_chatgpt_capability_boundary(document: &mut Value) -> bool {
    let Some(doc) = document.as_object_mut() else {
        return false;
    };
    let codex_accesses: BTreeSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|a| {
                    crate::provider_capabilities::is_codex_chatgpt_account_provider(
                        &py_text_or_empty(a.get("provider_id")),
                    )
                })
                .map(|a| py_text_or_empty(a.get("provider_access_id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if codex_accesses.is_empty() {
        return false;
    }
    let mut wire_by_offering: BTreeMap<String, String> = BTreeMap::new();
    if let Some(deps) = doc.get("deployments").and_then(Value::as_array) {
        for d in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(d.get("offering_id"));
            let wire = py_text_or_empty(d.get("wire_model_id"));
            if !oid.is_empty() && !wire.is_empty() {
                wire_by_offering.entry(oid).or_insert(wire);
            }
        }
    }
    let mut changed = false;
    if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        for offering in offerings.iter_mut().filter_map(Value::as_object_mut) {
            let aid = py_text_or_empty(offering.get("provider_access_id"));
            if !codex_accesses.contains(&aid) {
                continue;
            }
            let oid = py_text_or_empty(offering.get("offering_id"));
            let model_id = offering
                .get("model")
                .and_then(Value::as_object)
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let wire = wire_by_offering.get(&oid).cloned().unwrap_or_default();
            let unsupported = crate::provider_capabilities::is_codex_chatgpt_account_unsupported_model(
                &model_id,
            ) || (!wire.is_empty()
                && crate::provider_capabilities::is_codex_chatgpt_account_unsupported_model(
                    &wire,
                ));
            if !unsupported {
                continue;
            }
            if offering.get("stale").and_then(Value::as_bool) != Some(true) {
                offering.insert("stale".to_owned(), Value::Bool(true));
                changed = true;
            }
        }
    }
    changed
}

fn promote_deterministic_pending_offerings(document: &mut Value) -> Result<usize, RoutingError> {
    let Some(doc) = document.as_object_mut() else {
        return Ok(0);
    };
    let revoked_models = collect_revoked_models(&Value::Object(doc.clone()));
    let revoked_wires = collect_revoked_wires(&Value::Object(doc.clone()));

    let mut provider_brand_by_id: BTreeMap<String, String> = BTreeMap::new();
    if let Some(provs) = doc.get("providers").and_then(Value::as_array) {
        for p in provs.iter().filter_map(as_plain_object) {
            let pid = py_text_or_empty(p.get("provider_id"));
            let brand = py_text_or_empty(p.get("brand"));
            if !pid.is_empty() && !brand.is_empty() {
                provider_brand_by_id.insert(pid, brand);
            }
        }
    }
    let mut access_provider: BTreeMap<String, String> = BTreeMap::new();
    if let Some(accesses) = doc.get("provider_accesses").and_then(Value::as_array) {
        for a in accesses.iter().filter_map(as_plain_object) {
            let aid = py_text_or_empty(a.get("provider_access_id"));
            let pid = py_text_or_empty(a.get("provider_id"));
            if !aid.is_empty() && !pid.is_empty() {
                access_provider.insert(aid, pid);
            }
        }
    }
    let mut wire_by_offering: BTreeMap<String, String> = BTreeMap::new();
    let mut deps_by_offering: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    if let Some(deps) = doc.get("deployments").and_then(Value::as_array) {
        for (idx, dep) in deps.iter().enumerate() {
            if let Some(dobj) = as_plain_object(dep) {
                let oid = py_text_or_empty(dobj.get("offering_id"));
                if oid.is_empty() {
                    continue;
                }
                deps_by_offering.entry(oid.clone()).or_default().push(idx);
                let wire = py_text_or_empty(dobj.get("wire_model_id"));
                if !wire.is_empty() {
                    wire_by_offering.entry(oid).or_insert(wire);
                }
            }
        }
    }

    let mut existing_creators: BTreeSet<String> = doc
        .get("creators")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .map(|c| py_text_or_empty(c.get("creator_id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut existing_models_lower: BTreeMap<(String, String), (String, String, Vec<String>, i64)> =
        BTreeMap::new();
    if let Some(models) = doc.get("models").and_then(Value::as_array) {
        for m in models.iter().filter_map(as_plain_object) {
            let cid = py_text_or_empty(m.get("creator_id"));
            let mid = py_text_or_empty(m.get("model_id"));
            if cid.is_empty() || mid.is_empty() {
                continue;
            }
            let caps: Vec<String> = m
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let ctx = m
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET);
            existing_models_lower.insert(
                (cid.to_ascii_lowercase(), mid.to_ascii_lowercase()),
                (cid, mid, caps, ctx),
            );
        }
    }

    let info_state = ModelInfoState::default();
    let mut new_creators: Vec<Value> = Vec::new();
    let mut new_models: Vec<Value> = Vec::new();
    let mut dep_indices_to_upgrade: Vec<usize> = Vec::new();
    // (access_id, offering_id, creator_id, model_id, wire_lower, enabled)
    let mut promoted: Vec<(String, String, String, String, String, bool)> = Vec::new();

    if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        for offering in offerings.iter_mut() {
            let Some(oobj) = offering.as_object_mut() else {
                continue;
            };
            if oobj.get("identity_state").and_then(Value::as_str) != Some("pending_identity") {
                continue;
            }
            let aid = py_text_or_empty(oobj.get("provider_access_id"));
            let pid = access_provider.get(&aid).map(String::as_str).unwrap_or("");
            // Managed Codex OAuth retains strict curated identity rules.
            if pid == "oauth_codex" {
                continue;
            }
            let oid = py_text_or_empty(oobj.get("offering_id"));
            let raw_id = oobj
                .get("pending_model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| wire_by_offering.get(&oid).cloned())
                .unwrap_or_default();
            if raw_id.is_empty() {
                continue;
            }
            let brand_hint = provider_brand_by_id.get(pid).map(String::as_str);
            let norm = normalize_wire_identity(&raw_id, brand_hint);
            let Some(inferred_creator) = norm.inferred_creator else {
                continue;
            };
            if norm.canonical_slug.is_empty() || norm.canonical_slug.chars().count() > 256 {
                continue;
            }

            let pair_key = (
                inferred_creator.to_ascii_lowercase(),
                norm.canonical_slug.to_ascii_lowercase(),
            );
            let off_caps_raw: Vec<String> = oobj
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let off_ctx = oobj
                .get("context_window")
                .and_then(as_exact_i64)
                .filter(|&c| c > 0)
                .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET);

            let (cid, mid, target_caps, target_ctx) =
                if let Some((ec, em, ecaps, ectx)) = existing_models_lower.get(&pair_key) {
                    (ec.clone(), em.clone(), ecaps.clone(), *ectx)
                } else {
                    let cid = inferred_creator.to_owned();
                    let mid = norm.canonical_slug.clone();
                    if existing_creators.insert(cid.clone()) {
                        new_creators.push(json!({
                            "creator_id": cid,
                            "name": creator_display_name(&cid),
                        }));
                    }
                    let model_caps =
                        if let Some(non_chat_cap) = non_chat_capability_for_kind(norm.model_kind) {
                            vec![non_chat_cap.to_owned()]
                        } else if off_caps_raw.is_empty() {
                            vec!["text".to_owned()]
                        } else {
                            off_caps_raw.clone()
                        };
                    let exact_static_ctx =
                        op_static_context_profile(&info_state, &json!({"model": mid}))
                            .ok()
                            .filter(|p| p.get("exact").and_then(Value::as_bool) == Some(true))
                            .and_then(|p| p.get("window").and_then(as_exact_i64))
                            .filter(|&w| w > 0);
                    let model_ctx = exact_static_ctx.unwrap_or(off_ctx).max(off_ctx);
                    let has_upstream_facts = (off_ctx > 0
                        && off_ctx != UNKNOWN_CONTEXT_ADMISSION_BUDGET)
                        || oobj.get("actual_pricing").is_some_and(|v| !v.is_null())
                        || oobj
                            .get("max_output_tokens")
                            .and_then(as_exact_i64)
                            .is_some_and(|v| v > 0);
                    let provenance = if has_upstream_facts {
                        "upstream_reported"
                    } else {
                        "unverified"
                    };
                    let display_name = oobj
                        .get("upstream_display_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| canonical_display_name(&mid));
                    let mut mobj = json!({
                        "creator_id": cid,
                        "model_id": mid,
                        "display_name": display_name,
                        "model_kind": norm.model_kind,
                        "capabilities": model_caps,
                        "context_window": model_ctx,
                        "quality_rank": 0.5,
                        "registration_state": "pending_metadata",
                        "metadata_provenance": provenance,
                    });
                    if let Some(mot) = oobj
                        .get("max_output_tokens")
                        .and_then(as_exact_i64)
                        .filter(|&v| v > 0)
                    {
                        mobj["max_output_tokens"] = json!(mot);
                    }
                    new_models.push(mobj);
                    existing_models_lower.insert(
                        pair_key,
                        (cid.clone(), mid.clone(), model_caps.clone(), model_ctx),
                    );
                    (cid, mid, model_caps, model_ctx)
                };

            oobj.insert("model".into(), json!({"creator_id": cid, "model_id": mid}));
            oobj.insert("identity_state".into(), Value::String("confirmed".into()));
            oobj.shift_remove("pending_model_id");
            oobj.insert("model_kind".into(), Value::String(norm.model_kind.into()));

            // Repair stale `["text"]` capabilities on non-chat offerings and clamp
            // offering capabilities/context to the bound Model invariants.
            let target_caps_set: BTreeSet<String> = target_caps.iter().cloned().collect();
            let next_caps: Vec<String> =
                if let Some(non_chat_cap) = non_chat_capability_for_kind(norm.model_kind) {
                    if target_caps_set.contains(non_chat_cap) {
                        vec![non_chat_cap.to_owned()]
                    } else {
                        target_caps.clone()
                    }
                } else {
                    let filtered: Vec<String> = off_caps_raw
                        .iter()
                        .filter(|c| target_caps_set.contains(*c) || c.as_str() == "cheap")
                        .cloned()
                        .collect();
                    if filtered.is_empty() {
                        target_caps.clone()
                    } else {
                        filtered
                    }
                };
            if !next_caps.is_empty() {
                oobj.insert(
                    "capabilities".into(),
                    Value::Array(next_caps.into_iter().map(Value::String).collect()),
                );
            }
            if off_ctx > target_ctx && target_ctx > 0 {
                oobj.insert("context_window".into(), Value::from(target_ctx));
            }
            if !oobj.contains_key("service_tier") {
                let is_free = oobj.get("free_tier").and_then(Value::as_bool) == Some(true)
                    || norm.wire_signals_free;
                let tier = infer_service_tier(pid, None, None, is_free);
                oobj.insert("service_tier".into(), Value::String(tier.into()));
                if is_free {
                    oobj.insert("free_tier".into(), Value::Bool(true));
                }
            }

            if let Some(dindices) = deps_by_offering.get(&oid) {
                dep_indices_to_upgrade.extend(dindices.iter().copied());
            }
            let is_enabled = oobj.get("enabled").and_then(Value::as_bool) == Some(true);
            let wire_lower = wire_by_offering
                .get(&oid)
                .cloned()
                .unwrap_or(raw_id)
                .to_ascii_lowercase();
            promoted.push((aid, oid, cid, mid, wire_lower, is_enabled));
        }
    }

    if promoted.is_empty() {
        return Ok(0);
    }

    if !new_creators.is_empty() {
        if let Some(arr) = doc
            .entry("creators".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
        {
            arr.extend(new_creators);
        }
    }
    if !new_models.is_empty() {
        if let Some(arr) = doc
            .entry("models".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
        {
            arr.extend(new_models);
        }
    }
    if let Some(deps) = doc.get_mut("deployments").and_then(Value::as_array_mut) {
        for idx in dep_indices_to_upgrade {
            if let Some(dobj) = deps.get_mut(idx).and_then(Value::as_object_mut) {
                if dobj.get("identity_confidence").and_then(Value::as_str) == Some("pending") {
                    dobj.insert("identity_confidence".into(), Value::String("medium".into()));
                }
            }
        }
    }

    // Grant promoted enabled offerings on non-revoked eligible credentials so
    // already-enabled authorized pending offerings stay callable after promotion.
    if let Some(creds) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
        for (aid, oid, cid, mid, wire_lower, is_enabled) in &promoted {
            if !*is_enabled {
                continue;
            }
            for cred in creds.iter_mut().filter_map(Value::as_object_mut) {
                if cred.get("provider_access_id").and_then(Value::as_str) != Some(aid.as_str())
                    || cred.get("enabled").and_then(Value::as_bool) != Some(true)
                {
                    continue;
                }
                let cred_id = py_text_or_empty(cred.get("credential_id"));
                if revoked_models.contains(&(cred_id.clone(), cid.clone(), mid.clone()))
                    || revoked_wires.contains(&(
                        cred_id.clone(),
                        cid.clone(),
                        mid.clone(),
                        wire_lower.clone(),
                    ))
                {
                    continue;
                }
                let Some(auth) = cred.get_mut("authorization").and_then(Value::as_object_mut)
                else {
                    continue;
                };
                if let Some(oids) = auth.get("offering_ids").and_then(Value::as_array) {
                    if !oids.is_empty() && !oids.iter().any(|v| v.as_str() == Some(oid.as_str())) {
                        continue;
                    }
                }
                if let Some(models_arr) = auth.get_mut("models").and_then(Value::as_array_mut) {
                    let already = models_arr.iter().filter_map(Value::as_object).any(|g| {
                        g.get("creator_id").and_then(Value::as_str) == Some(cid.as_str())
                            && g.get("model_id").and_then(Value::as_str) == Some(mid.as_str())
                    });
                    if !already {
                        models_arr.push(json!({"creator_id": cid, "model_id": mid}));
                    }
                }
            }
        }
    }

    Ok(promoted.len())
}

fn infer_creator_and_model(raw_wire: &str, provider_brand: Option<&str>) -> (String, String) {
    let norm = normalize_wire_identity(raw_wire, provider_brand);
    let model_id = if norm.canonical_slug.is_empty() {
        raw_wire.trim().to_owned()
    } else {
        norm.canonical_slug
    };
    let creator_id = norm.inferred_creator.unwrap_or("custom").to_owned();
    (creator_id, model_id)
}

/// Apply live upstream `/models` discovery results from one connected provider
/// into the owner's `tofu.model-routing/v2` document.
///
/// - Official built-in / signed cloud catalog matches admit with
///   `metadata_provenance = "official_catalog"`.
/// - Brand-new unseen models are enriched from the provider payload first,
///   then optional `public_registry` (`models.dev` / OpenRouter), strictly
///   carrying `metadata_provenance = "upstream_reported"` (or `"unverified"`)
///   and `registration_state = "pending_metadata"` — NEVER forging official status.
/// - Per the 2026-12-12 owner decision, chat/coding models are immediately
///   callable when `auto_admit_new_models` is enabled (and not revoked), while
///   non-chat endpoints (`moderation`, `realtime`, `tts`, `embedding`, `whisper`,
///   etc.) stay cleanly excluded from the chat model picker.
#[allow(clippy::too_many_arguments)]
pub fn apply_live_discovered_models(
    document: &mut Value,
    provider_id: &str,
    provider_access_id: &str,
    connection_id: &str,
    provider_brand: Option<&str>,
    discovered_rows: &[Value],
    snapshot: &BuiltinCatalogSnapshot,
    public_registry: Option<&PublicModelMetadataIndex>,
    auto_admit_new_models: bool,
) -> Result<LiveDiscoveryApplyReport, RoutingError> {
    let mut report = LiveDiscoveryApplyReport::default();
    if !document.is_object() || discovered_rows.is_empty() {
        return Ok(report);
    }

    let revoked_models = collect_revoked_models(document);
    let revoked_wires = collect_revoked_wires(document);
    let access_policy = AccessAutoEnablePolicy::from_document_access(document, provider_access_id);

    // Existing offerings/wires for this access (NEVER resurrect disabled offerings).
    let mut offering_ids: BTreeSet<String> = BTreeSet::new();
    let mut existing_models: BTreeSet<(String, String)> = BTreeSet::new();
    let mut enabled_confirmed_by_offering: BTreeMap<String, (String, String)> = BTreeMap::new();
    if let Some(offs) = document.get("offerings").and_then(Value::as_array) {
        for o in offs.iter().filter_map(as_plain_object) {
            if py_text_or_empty(o.get("provider_access_id")) != provider_access_id {
                continue;
            }
            let oid = py_text_or_empty(o.get("offering_id"));
            offering_ids.insert(oid.clone());
            if let Some(m) = o.get("model").and_then(as_plain_object) {
                let cid = py_text_or_empty(m.get("creator_id"));
                let mid = py_text_or_empty(m.get("model_id"));
                existing_models.insert((cid.to_ascii_lowercase(), mid.to_ascii_lowercase()));
                if !oid.is_empty()
                    && !cid.is_empty()
                    && !mid.is_empty()
                    && o.get("enabled").and_then(Value::as_bool) == Some(true)
                    && o.get("identity_state").and_then(Value::as_str) == Some("confirmed")
                {
                    enabled_confirmed_by_offering.insert(oid, (cid, mid));
                }
            }
        }
    }
    let mut existing_wires: BTreeSet<String> = BTreeSet::new();
    let mut enabled_confirmed_by_wire: BTreeMap<String, (String, String)> = BTreeMap::new();
    if let Some(deps) = document.get("deployments").and_then(Value::as_array) {
        for d in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(d.get("offering_id"));
            let cid = py_text_or_empty(d.get("connection_id"));
            if offering_ids.contains(&oid) || cid == connection_id {
                let w = py_text_or_empty(d.get("wire_model_id"))
                    .trim()
                    .to_ascii_lowercase();
                if !w.is_empty() {
                    existing_wires.insert(w.clone());
                    if let Some(pair) = enabled_confirmed_by_offering.get(&oid) {
                        enabled_confirmed_by_wire
                            .entry(w)
                            .or_insert_with(|| pair.clone());
                    }
                }
            }
        }
    }

    // Index doc["models"].
    let mut doc_models_by_pair: BTreeMap<(String, String), Value> = BTreeMap::new();
    let mut doc_models_by_lower: BTreeMap<String, (String, String)> = BTreeMap::new();
    if let Some(models) = document.get("models").and_then(Value::as_array) {
        for m in models {
            if let Some(mobj) = as_plain_object(m) {
                let cid = py_text_or_empty(mobj.get("creator_id"));
                let mid = py_text_or_empty(mobj.get("model_id"));
                if !cid.is_empty() && !mid.is_empty() {
                    doc_models_by_lower
                        .entry(mid.to_ascii_lowercase())
                        .or_insert_with(|| (cid.clone(), mid.clone()));
                    doc_models_by_pair.insert((cid, mid), m.clone());
                }
            }
        }
    }

    // Enabled credentials for this access.
    let access_creds: Vec<(String, BTreeSet<String>, bool)> = document
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|c| {
                    py_text_or_empty(c.get("provider_access_id")) == provider_access_id
                        && c.get("enabled").and_then(Value::as_bool) == Some(true)
                })
                .map(|c| {
                    let cid = py_text_or_empty(c.get("credential_id"));
                    let auth = c.get("authorization").and_then(as_plain_object);
                    let conns: BTreeSet<String> = auth
                        .and_then(|a| a.get("connection_ids"))
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    let scoped = auth
                        .and_then(|a| a.get("codex_account_grants"))
                        .and_then(as_plain_object)
                        .is_some_and(|m| !m.is_empty());
                    (cid, conns, scoped)
                })
                .filter(|(cid, _, _)| !cid.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let snapshot_pricing_ids: BTreeSet<String> =
        snapshot.overlay.pricing_rows.keys().cloned().collect();

    let mut incoming_creators: Vec<Value> = Vec::new();
    let mut incoming_models: Vec<Value> = Vec::new();
    let mut new_offerings: Vec<Value> = Vec::new();
    let mut new_deployments: Vec<Value> = Vec::new();
    let mut new_grants: Vec<(String, String, String)> = Vec::new();
    let mut live_confirmed_wires: BTreeSet<String> = BTreeSet::new();

    for raw_row in discovered_rows {
        if let Some(robj) = as_plain_object(raw_row) {
            if robj.get("supported_in_api").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if robj.get("visibility").and_then(Value::as_str) == Some("hide") {
                continue;
            }
        }
        let Some(base_meta) = extract_upstream_model_metadata(raw_row) else {
            continue;
        };
        let raw_wire = base_meta.raw_id.trim().to_owned();
        if raw_wire.is_empty() || raw_wire.chars().count() > 256 {
            continue;
        }
        if crate::provider_capabilities::is_codex_chatgpt_account_provider(provider_id)
            && !crate::provider_capabilities::codex_chatgpt_account_supports_model(&raw_wire)
        {
            continue;
        }
        report.listed_count += 1;

        let wire_lower = raw_wire.to_ascii_lowercase();
        if existing_wires.contains(&wire_lower) {
            live_confirmed_wires.insert(wire_lower.clone());
            // Backfill missing non-revoked credential grants for live-confirmed
            // enabled offerings (e.g., `oauth_codex` credentials with
            // `codex_account_grants` whose active `/models` listing includes a
            // newly launched model such as `gpt-6.3-astra`).
            if let Some((cid, mid)) = enabled_confirmed_by_wire.get(&wire_lower) {
                for (cred_id, conns, _scoped) in &access_creds {
                    if !conns.is_empty() && !conns.contains(connection_id) {
                        continue;
                    }
                    if revoked_models.contains(&(cred_id.clone(), cid.clone(), mid.clone()))
                        || revoked_wires.contains(&(
                            cred_id.clone(),
                            cid.clone(),
                            mid.clone(),
                            wire_lower.clone(),
                        ))
                    {
                        continue;
                    }
                    new_grants.push((cred_id.clone(), cid.clone(), mid.clone()));
                }
            }
            continue;
        }

        // Skip auxiliary non-chat endpoints (moderation, realtime audio, legacy
        // completions) completely so they never flood the chat picker.
        if is_non_chat_auxiliary_endpoint(&raw_wire) {
            report.skipped_non_chat += 1;
            continue;
        }

        let (inferred_creator, inferred_model) = infer_creator_and_model(&raw_wire, provider_brand);
        let stripped = strip_routing_decoration(&raw_wire);
        let stripped_tier = strip_channel_tier_suffix(&stripped).trim();

        // Check non-chat task families (embedding, tts, whisper/transcription,
        // image_gen, video_gen, audio_gen, reranking).
        let is_non_chat = is_chat_picker_excluded(&raw_wire, &base_meta.capabilities);

        // Try matching official catalog (existing doc["models"] or built-in/cloud snapshot).
        let existing_doc_match = doc_models_by_pair
            .get(&(inferred_creator.clone(), inferred_model.clone()))
            .cloned()
            .or_else(|| {
                doc_models_by_lower
                    .get(&inferred_model.to_ascii_lowercase())
                    .and_then(|k| doc_models_by_pair.get(k))
                    .cloned()
            })
            .or_else(|| {
                doc_models_by_lower
                    .get(&stripped_tier.to_ascii_lowercase())
                    .and_then(|k| doc_models_by_pair.get(k))
                    .cloned()
            });

        let official_snapshot_match = if existing_doc_match.is_none() {
            snapshot
                .overlay
                .resolve_mapped_identity(&raw_wire, Some(provider_id))
                .and_then(|(c, m)| snapshot.overlay.models.get(&(c, m)))
                .or_else(|| {
                    snapshot
                        .overlay
                        .lookup_model(&inferred_creator, &inferred_model)
                })
                .or_else(|| {
                    snapshot
                        .overlay
                        .lookup_model(&inferred_creator, stripped_tier)
                })
                .cloned()
        } else {
            None
        };

        // If this is a non-chat endpoint (e.g. `tts-1`, `text-embedding-3-large`,
        // `whisper-1`) that is NOT in the official catalog, skip admitting it
        // during automatic discovery so non-chat noise never enters the chat picker.
        if is_non_chat && existing_doc_match.is_none() && official_snapshot_match.is_none() {
            report.skipped_non_chat += 1;
            continue;
        }

        let enriched =
            enrich_upstream_metadata(&base_meta, Some(&inferred_creator), public_registry);

        let (
            creator_id,
            model_id,
            capabilities,
            context_window,
            max_output_tokens,
            provenance,
            is_official,
        ) = if let Some(ref existing) = existing_doc_match {
            if existing.get("registration_state").and_then(Value::as_str) == Some("disabled") {
                continue;
            }
            let cid = py_text_or_empty(existing.get("creator_id"));
            let mid = py_text_or_empty(existing.get("model_id"));
            let caps: Vec<String> = existing
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| enriched.capabilities.clone());
            let ctx = existing
                .get("context_window")
                .and_then(as_exact_i64)
                .filter(|&v| v > 0)
                .unwrap_or_else(|| {
                    enriched
                        .context_window
                        .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET)
                });
            let mot = existing
                .get("max_output_tokens")
                .and_then(as_exact_i64)
                .or(enriched.max_output_tokens);
            let ready = existing.get("registration_state").and_then(Value::as_str) == Some("ready");
            let prov = if ready {
                "official_catalog"
            } else {
                enriched.provenance()
            };
            (cid, mid, caps, ctx, mot, prov, ready)
        } else if let Some(ref snap_model) = official_snapshot_match {
            let cid = py_text_or_empty(snap_model.get("creator_id"));
            let mid = py_text_or_empty(snap_model.get("model_id"));
            let probe_doc = json!({ "models": [snap_model] });
            let projected = project_normalized_document(
                probe_doc,
                &snapshot.overlay.release_dates,
                &snapshot.overlay.pricing_rows,
                &snapshot.overlay.media_facts,
            );
            let proj_model = projected
                .get("models")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .unwrap_or(snap_model);
            let missing = registration_missing_fields(
                proj_model,
                &snapshot.overlay.inference_defaults,
                &snapshot_pricing_ids,
                &snapshot.overlay.media_facts,
                &BTreeSet::new(),
            );
            let snap_ready = missing.is_empty();
            let mut mclone = snap_model.clone();
            if let Some(mobj) = mclone.as_object_mut() {
                mobj.remove("release_date");
                mobj.insert(
                    "metadata_provenance".into(),
                    Value::String(
                        if snap_ready {
                            "official_catalog"
                        } else {
                            enriched.provenance()
                        }
                        .into(),
                    ),
                );
                mobj.insert(
                    "registration_state".into(),
                    Value::String(
                        if snap_ready {
                            "ready"
                        } else {
                            "pending_metadata"
                        }
                        .into(),
                    ),
                );
                if snap_ready {
                    mobj.insert("registration_issues".into(), Value::Array(Vec::new()));
                }
            }
            incoming_creators.push(json!({
                "creator_id": cid,
                "name": creator_display_name(&cid),
            }));
            incoming_models.push(mclone.clone());
            doc_models_by_pair.insert((cid.clone(), mid.clone()), mclone.clone());
            doc_models_by_lower.insert(mid.to_ascii_lowercase(), (cid.clone(), mid.clone()));

            let caps: Vec<String> = snap_model
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| vec!["text".to_owned()]);
            let ctx = snap_model
                .get("context_window")
                .and_then(as_exact_i64)
                .filter(|&v| v > 0)
                .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET);
            let mot = snap_model
                .get("max_output_tokens")
                .and_then(as_exact_i64)
                .or(enriched.max_output_tokens);
            if snap_ready {
                report.upgraded_official += 1;
            }
            report.discovered_new_models += 1;
            let prov = if snap_ready {
                "official_catalog"
            } else {
                enriched.provenance()
            };
            (cid, mid, caps, ctx, mot, prov, snap_ready)
        } else {
            // Unseen brand-new model (e.g. next week's `openai/gpt-6.9-future`):
            // NEVER fabricate `official_catalog`, and promote to `ready` ONLY when
            // all registration facts (release_date + source URLs + valid pricing +
            // capabilities + compilable inference_profile) are grounded in real
            // upstream registries (`models.dev` / OpenRouter).
            let cid = inferred_creator.clone();
            let mid = inferred_model.clone();
            let caps = if enriched.capabilities.is_empty() {
                vec!["text".to_owned()]
            } else {
                enriched.capabilities.clone()
            };
            let ctx = enriched
                .context_window
                .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET);
            let prov = enriched.provenance();
            let display_name = enriched
                .display_name
                .clone()
                .unwrap_or_else(|| canonical_display_name(&mid));

            let mut mobj = json!({
                "creator_id": cid,
                "model_id": mid,
                "display_name": display_name,
                "capabilities": caps.clone(),
                "context_window": ctx,
                "quality_rank": 0.5,
                "registration_state": "pending_metadata",
                "metadata_provenance": prov,
            });
            if let Some(mot) = enriched.max_output_tokens {
                mobj["max_output_tokens"] = json!(mot);
            }
            if let Some(ref ip) = enriched.inference_profile {
                if crate::inference::validate_inference_profile(ip, "inference_profile").is_ok() {
                    mobj["inference_profile"] = ip.clone();
                }
            }
            if let Some(ref ap) = enriched.actual_pricing {
                if crate::registration::valid_price(Some(ap)) {
                    mobj["list_pricing"] = ap.clone();
                }
            }
            if let Some(rm) = build_upstream_registration_metadata(&enriched) {
                mobj["registration_metadata"] = rm;
            }
            if let Some(map) = mobj.as_object_mut() {
                evaluate_upstream_model_readiness(map);
            }
            incoming_creators.push(json!({
                "creator_id": cid,
                "name": creator_display_name(&cid),
            }));
            incoming_models.push(mobj.clone());
            doc_models_by_pair.insert((cid.clone(), mid.clone()), mclone_val(&mobj));
            doc_models_by_lower.insert(mid.to_ascii_lowercase(), (cid.clone(), mid.clone()));

            if prov == "upstream_reported" {
                report.enriched_upstream += 1;
            }
            report.discovered_new_models += 1;
            (cid, mid, caps, ctx, enriched.max_output_tokens, prov, false)
        };

        // Re-check chat exclusion using resolved capabilities (so official
        // embedding/tts/image/video models stay cleanly tagged non-chat and
        // never pollute the chat picker).
        let final_is_non_chat = is_chat_picker_excluded(&model_id, &capabilities);
        if final_is_non_chat {
            report.skipped_non_chat += 1;
        }

        let pair_lower = (
            creator_id.to_ascii_lowercase(),
            model_id.to_ascii_lowercase(),
        );
        if existing_models.contains(&pair_lower) {
            existing_wires.insert(wire_lower);
            continue;
        }

        // Respect revocation tombstones strictly.
        let all_revoked = !access_creds.is_empty()
            && access_creds.iter().all(|(cred_id, _, _)| {
                revoked_models.contains(&(cred_id.clone(), creator_id.clone(), model_id.clone()))
                    || revoked_wires.contains(&(
                        cred_id.clone(),
                        creator_id.clone(),
                        model_id.clone(),
                        wire_lower.clone(),
                    ))
            });
        if all_revoked {
            existing_wires.insert(wire_lower);
            continue;
        }

        // Admit callable offering when auto_admit_new_models is enabled, not an
        // auxiliary non-chat endpoint, and permitted by the owner's per-access
        // opt-out policy. Offerings blocked by opt-out remain recorded as
        // `enabled: false, enablement_source: "catalog_default"` (no credential
        // grants) so the owner can still opt in with 1 click in Settings.
        let offering_enabled = auto_admit_new_models
            && !final_is_non_chat
            && access_policy.allows_auto_enable(&creator_id, &model_id, is_official, provenance);
        if !auto_admit_new_models && !is_official {
            continue;
        }

        let offering_id = stable_id(
            "off_disc",
            &[provider_access_id, &creator_id, &model_id, &raw_wire],
        );
        let deployment_id = stable_id("dep_disc", &[provider_access_id, connection_id, &raw_wire]);
        let caps_set: BTreeSet<String> = capabilities.iter().cloned().collect();
        let off_kind = crate::registration::model_kind_for_model(&model_id, &caps_set);
        let off_tier = infer_service_tier(provider_id, None, None, enriched.free_tier);
        let enable_source = if offering_enabled {
            "auto_admitted"
        } else {
            "catalog_default"
        };

        let mut offering = json!({
            "offering_id": offering_id,
            "provider_access_id": provider_access_id,
            "identity_state": "confirmed",
            "model": {"creator_id": creator_id, "model_id": model_id},
            "model_kind": off_kind,
            "service_tier": off_tier,
            "capabilities": capabilities,
            "context_window": context_window,
            "metadata_provenance": provenance,
            "enabled": offering_enabled,
            "enablement_source": enable_source,
            "stale": false,
            "priority": 100,
        });
        if let Some(mot) = max_output_tokens.filter(|&v| v > 0) {
            offering["max_output_tokens"] = json!(mot);
        }
        if let Some(ref ap) = enriched.actual_pricing {
            offering["actual_pricing"] = ap.clone();
        }
        if let Some(ref dn) = enriched.display_name {
            offering["upstream_display_name"] = json!(dn);
        }
        if enriched.free_tier {
            offering["free_tier"] = json!(true);
        }
        if !is_official {
            if let Some(ref ip) = enriched.inference_profile {
                offering["inference_profile"] = ip.clone();
            }
        }

        let mut dep = json!({
            "deployment_id": deployment_id,
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": raw_wire,
            "service_tier": off_tier,
            "identity_confidence": if is_official { "high" } else { "medium" },
            "probe_status": "unprobed",
            "enabled": offering_enabled,
            "priority": 100,
        });
        if enriched.free_tier {
            dep["free_tier"] = json!(true);
        }

        new_offerings.push(offering);
        new_deployments.push(dep);
        if offering_enabled {
            for (cred_id, conns, _scoped) in &access_creds {
                if !conns.is_empty() && !conns.contains(connection_id) {
                    continue;
                }
                if revoked_models.contains(&(cred_id.clone(), creator_id.clone(), model_id.clone()))
                    || revoked_wires.contains(&(
                        cred_id.clone(),
                        creator_id.clone(),
                        model_id.clone(),
                        wire_lower.clone(),
                    ))
                {
                    continue;
                }
                new_grants.push((cred_id.clone(), creator_id.clone(), model_id.clone()));
            }
        }
        existing_models.insert(pair_lower);
        existing_wires.insert(wire_lower);
    }

    if !incoming_models.is_empty() {
        merge_missing_catalog_entities(
            document,
            &json!({
                "creators": incoming_creators,
                "models": incoming_models,
            }),
        )?;
        report.changed = true;
    }

    if !new_offerings.is_empty() || !new_grants.is_empty() {
        report.admitted_offerings = new_offerings.len();
        let mut grants_added = false;
        if let Some(doc_obj) = document.as_object_mut() {
            if !new_offerings.is_empty() {
                if let Some(arr) = doc_obj
                    .entry("offerings".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                {
                    arr.extend(new_offerings);
                }
                if let Some(arr) = doc_obj
                    .entry("deployments".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                {
                    arr.extend(new_deployments);
                }
            }
            if let Some(creds) = doc_obj.get_mut("credentials").and_then(Value::as_array_mut) {
                for (target_cred, cid, mid) in new_grants {
                    for cred in creds.iter_mut().filter_map(Value::as_object_mut) {
                        if cred.get("credential_id").and_then(Value::as_str)
                            != Some(target_cred.as_str())
                        {
                            continue;
                        }
                        if let Some(models_arr) = cred
                            .get_mut("authorization")
                            .and_then(Value::as_object_mut)
                            .and_then(|a| a.get_mut("models"))
                            .and_then(Value::as_array_mut)
                        {
                            let already = models_arr.iter().filter_map(Value::as_object).any(|g| {
                                g.get("creator_id").and_then(Value::as_str) == Some(cid.as_str())
                                    && g.get("model_id").and_then(Value::as_str)
                                        == Some(mid.as_str())
                            });
                            if !already {
                                models_arr.push(json!({"creator_id": cid, "model_id": mid}));
                                grants_added = true;
                            }
                        }
                    }
                }
            }
        }
        if report.admitted_offerings > 0 || grants_added {
            report.changed = true;
        }
    }

    if !live_confirmed_wires.is_empty() {
        let unstale_offering_ids: BTreeSet<String> = document
            .get("deployments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(as_plain_object)
            .filter(|d| {
                let w = py_text_or_empty(d.get("wire_model_id"))
                    .trim()
                    .to_ascii_lowercase();
                live_confirmed_wires.contains(&w)
            })
            .map(|d| py_text_or_empty(d.get("offering_id")))
            .filter(|oid| offering_ids.contains(oid))
            .collect();
        if !unstale_offering_ids.is_empty() {
            if let Some(offerings) = document
                .as_object_mut()
                .and_then(|d| d.get_mut("offerings"))
                .and_then(Value::as_array_mut)
            {
                for off in offerings.iter_mut().filter_map(Value::as_object_mut) {
                    if off.get("stale").and_then(Value::as_bool) != Some(true) {
                        continue;
                    }
                    let oid = py_text_or_empty(off.get("offering_id"));
                    if unstale_offering_ids.contains(&oid) {
                        off.insert("stale".to_owned(), Value::Bool(false));
                        report.changed = true;
                    }
                }
            }
        }
    }

    // Non-destructively backfill newly available upstream reasoning ladders,
    // context limits, and pricing onto existing `pending_metadata` models and
    // their offerings when `public_registry` is available.
    if let Some(reg) = public_registry {
        let backfilled = backfill_pending_models_from_public_registry(document, reg);
        if backfilled > 0 {
            report.enriched_upstream += backfilled;
            report.changed = true;
        }
    }

    // Reconcile any remaining pending offerings that now match newly added models.
    let extra_confirmed = reconcile_catalog_identities(document, Some(provider_access_id))?;
    if extra_confirmed > 0 {
        report.upgraded_official += extra_confirmed;
        report.changed = true;
    }

    Ok(report)
}

fn mclone_val(v: &Value) -> Value {
    v.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registration::{prepare_registration_document, public_projection_document};
    use std::path::Path;

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repo root")
    }

    fn load_repo_authorities() -> (
        Vec<Value>,
        ModelDefaultsTable,
        Map<String, Value>,
        BTreeMap<(String, String), Value>,
    ) {
        let root = repo_root();
        let defaults_text =
            std::fs::read_to_string(root.join("lib/model_info/model_inference_defaults.json"))
                .expect("read defaults");
        let defaults = ModelDefaultsTable::parse(&defaults_text).expect("parse defaults");

        let pricing_text = std::fs::read_to_string(
            root.join("packages/tofu-core-utils/src/pricing/pricing_tables.json"),
        )
        .expect("read pricing_tables.json");
        let pricing_doc: Value = serde_json::from_str(&pricing_text).expect("parse pricing");
        let pricing_rows = pricing_doc["model_pricing"]
            .as_object()
            .cloned()
            .expect("model_pricing object");

        let mut templates = Vec::new();
        for file in ["openai.json", "deepseek.json", "opencode_go.json"] {
            let text =
                std::fs::read_to_string(root.join("lib/model_info/data").join(file)).expect(file);
            templates.push(serde_json::from_str::<Value>(&text).expect("parse template"));
        }

        (templates, defaults, pricing_rows, BTreeMap::new())
    }

    /// Verification Gate 1:
    /// `gpt-6.3-astra` & `deepseek-v4.1-flash-1214` admit as `ready` with exact
    /// verified pricing, context, output limits, capabilities, and reasoning
    /// ladders, and appear in curated projections.
    #[test]
    fn gpt_6_3_astra_and_deepseek_v4_1_flash_1214_admit_as_ready_with_verified_facts() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );

        // Verify both models exist in built-in snapshot with exact verified facts.
        let astra = snapshot
            .overlay
            .lookup_model("openai", "gpt-6.3-astra")
            .expect("gpt-6.3-astra in snapshot");
        assert_eq!(astra["context_window"], json!(1_050_000));
        assert_eq!(astra["max_output_tokens"], json!(128_000));
        assert_eq!(astra["list_pricing"]["input"], json!(8.0));
        assert_eq!(astra["list_pricing"]["output"], json!(40.0));
        assert_eq!(astra["list_pricing"]["cache_read"], json!(0.4));
        assert_eq!(
            astra["inference_profile"]["features"]["responses_persistent_reasoning"],
            "supported"
        );
        let astra_caps: BTreeSet<&str> = astra["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for cap in ["text", "vision", "audio_chat", "video", "thinking"] {
            assert!(astra_caps.contains(cap), "gpt-6.3-astra missing cap {cap}");
        }
        assert_eq!(
            astra["inference_profile"]["reasoning"]["can_disable"],
            json!(false)
        );
        assert_eq!(
            astra["inference_profile"]["reasoning"]["default_effort"],
            json!("medium")
        );
        assert_eq!(
            astra["inference_profile"]["reasoning"]["supported_efforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(
            op_release_date(&json!({"model": "gpt-6.3-astra"})).unwrap(),
            json!("2026-12-11")
        );

        let ds1214 = snapshot
            .overlay
            .lookup_model("deepseek", "deepseek-v4.1-flash-1214")
            .expect("deepseek-v4.1-flash-1214 in snapshot");
        assert_eq!(ds1214["context_window"], json!(1_048_576));
        assert_eq!(ds1214["max_output_tokens"], json!(384_192));
        assert_eq!(ds1214["list_pricing"]["input"], json!(0.15));
        assert_eq!(ds1214["list_pricing"]["output"], json!(0.6));
        assert_eq!(ds1214["list_pricing"]["cache_read"], json!(0.003));
        let ds_caps: BTreeSet<&str> = ds1214["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for cap in ["text", "vision", "thinking"] {
            assert!(
                ds_caps.contains(cap),
                "deepseek-v4.1-flash-1214 missing cap {cap}"
            );
        }
        assert_eq!(
            ds1214["inference_profile"]["reasoning"]["wire_format"],
            json!("thinking_type")
        );
        assert_eq!(
            op_release_date(&json!({"model": "deepseek-v4.1-flash-1214"})).unwrap(),
            json!("2026-12-14")
        );

        // Verify curated recipes contain both models on their official providers
        // (and `opencode_go` does NOT falsely claim `gpt-6.3-astra`).
        assert!(snapshot
            .curated_recipes
            .get("openai")
            .unwrap()
            .iter()
            .any(|s| s.model_id == "gpt-6.3-astra"));
        assert!(snapshot
            .curated_recipes
            .get("deepseek")
            .unwrap()
            .iter()
            .any(|s| s.model_id == "deepseek-v4.1-flash-1214"));
        assert!(!snapshot
            .curated_recipes
            .get("opencode_go")
            .unwrap()
            .iter()
            .any(|s| s.model_id == "gpt-6.3-astra"));

        // Verify admission through `prepare_registration_document` marks both `ready`!
        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [],
            "models": [],
            "providers": [
                {"provider_id": "openai", "name": "OpenAI", "brand": "openai", "scope": "owner"},
                {"provider_id": "deepseek", "name": "DeepSeek", "brand": "deepseek", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oa", "provider_id": "openai", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_ds", "provider_id": "deepseek", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oa", "provider_access_id": "pa_oa", "base_url": "https://api.openai.com/v1", "protocol": "responses", "enabled": true, "priority": 0, "extra_headers": {}},
                {"connection_id": "c_ds", "provider_access_id": "pa_ds", "base_url": "https://api.deepseek.com", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_oa", "provider_access_id": "pa_oa", "kind": "api_key", "secret_reference": "mrs_oa", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oa"], "models": []}},
                {"credential_id": "k_ds", "provider_access_id": "pa_ds", "kind": "api_key", "secret_reference": "mrs_ds", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_ds"], "models": []}}
            ],
            "offerings": [],
            "deployments": []
        });
        let empty_prev = doc.clone();
        let report = reconcile_document_with_builtin_and_curated(
            &mut doc,
            &snapshot,
            &[],
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("reconcile");
        assert!(report.changed);
        assert!(report.surfaced_curated_offerings >= 2);

        let pricing_ids: BTreeSet<String> = pricing_rows.keys().cloned().collect();
        let admitted = prepare_registration_document(
            &doc,
            &empty_prev,
            &defaults,
            &[],
            &snapshot.overlay.release_dates,
            &pricing_rows,
            &pricing_ids,
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("admit");
        let projected = public_projection_document(
            &admitted,
            &defaults,
            &[],
            &snapshot.overlay.release_dates,
            &pricing_rows,
            &media_facts,
        )
        .expect("project");

        for (cid, mid, expected_date) in [
            ("openai", "gpt-6.3-astra", "2026-12-11"),
            ("deepseek", "deepseek-v4.1-flash-1214", "2026-12-14"),
        ] {
            let m = projected["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["creator_id"] == cid && m["model_id"] == mid)
                .unwrap_or_else(|| panic!("{cid}/{mid} missing from projected models"));
            assert_eq!(
                m["registration_state"],
                json!("ready"),
                "{cid}/{mid} not ready: {m}"
            );
            assert_eq!(m["release_date"], json!(expected_date));
            assert!(
                projected["offerings"].as_array().unwrap().iter().any(|o| {
                    o["identity_state"] == "confirmed"
                        && o["enabled"] == true
                        && o["model"]["creator_id"] == cid
                        && o["model"]["model_id"] == mid
                }),
                "{cid}/{mid} missing from curated offerings"
            );
        }
    }

    /// Verification Gate 2:
    /// Startup built-in catalog reconciliation upgrades existing `pending_identity`
    /// offerings (`hy4-flash`, `step-5`, `minimax-m4`, `glm-5.4`) to `confirmed`/`ready`
    /// while preserving explicit `enabled: false` revocations and tombstones.
    #[test]
    fn startup_builtin_reconcile_upgrades_pending_offerings_and_preserves_owner_revocations() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 5,
            "creators": [],
            "models": [],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"},
                {"provider_id": "oauth_codex", "name": "Codex", "brand": "openai", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c_codex", "provider_access_id": "pa_codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "mrs_oc", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oc"], "models": []}},
                {"credential_id": "k_codex", "provider_access_id": "pa_codex", "kind": "oauth", "secret_reference": "mrs_codex", "key_hint": "oauth", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_codex"], "models": []}}
            ],
            "revocation_history": [
                {
                    "credential_id": "k_codex",
                    "creator_id": "openai",
                    "model_id": "gpt-6.2-sol",
                    "model_revoked": true,
                    "excluded_wire_model_ids": []
                }
            ],
            "offerings": [
                {"offering_id": "o_hy4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "hy4-flash", "enabled": false, "priority": 77, "capabilities": ["text"], "context_window": 32768},
                {"offering_id": "o_step5", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "step-5", "enabled": false, "priority": 88, "capabilities": ["text"], "context_window": 32768},
                {"offering_id": "o_mm4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "minimax-m4", "enabled": false, "priority": 55, "capabilities": ["text"], "context_window": 32768},
                {"offering_id": "o_glm54", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "glm-5.4", "enabled": true, "priority": 44, "capabilities": ["text"], "context_window": 32768}
            ],
            "deployments": [
                {"deployment_id": "d_hy4", "offering_id": "o_hy4", "connection_id": "c_oc", "wire_model_id": "hy4-flash", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
                {"deployment_id": "d_step5", "offering_id": "o_step5", "connection_id": "c_oc", "wire_model_id": "step-5", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
                {"deployment_id": "d_mm4", "offering_id": "o_mm4", "connection_id": "c_oc", "wire_model_id": "minimax-m4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
                {"deployment_id": "d_glm54", "offering_id": "o_glm54", "connection_id": "c_oc", "wire_model_id": "glm-5.4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0}
            ]
        });

        let codex_curated = vec![
            // Must be ignored even when handed in: the Codex ChatGPT-account
            // endpoint rejects gpt-6.3-astra (400 model_not_found).
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6.3-astra".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                display_name: Some("GPT-6.3 Astra".into()),
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: Some(1_050_000),
                max_output_tokens: Some(128_000),
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6-luna".into(),
                wire_model_id: "gpt-6-luna".into(),
                display_name: Some("GPT-6 Luna".into()),
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: Some(1_050_000),
                max_output_tokens: Some(128_000),
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6.2-sol".into(),
                wire_model_id: "gpt-6.2-sol".into(),
                display_name: Some("GPT-6.2 Sol".into()),
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: Some(1_050_000),
                max_output_tokens: Some(128_000),
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
        ];

        let report = reconcile_document_with_builtin_and_curated(
            &mut doc,
            &snapshot,
            &codex_curated,
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("reconcile");
        assert!(report.changed);
        assert_eq!(report.confirmed_offerings, 4);

        // Verify all 4 pending_identity offerings upgraded to confirmed with real
        // contexts while preserving explicit `enabled: false` and priorities!
        for (oid, expected_model, expected_enabled, expected_prio, expected_ctx) in [
            ("o_hy4", "hy4-flash", false, 77, 1_048_576),
            ("o_step5", "step-5", false, 88, 1_000_000),
            ("o_mm4", "MiniMax-M4", false, 55, 1_000_000),
            ("o_glm54", "glm-5.4", true, 44, 1_000_000),
        ] {
            let off = doc["offerings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["offering_id"] == oid)
                .unwrap_or_else(|| panic!("missing offering {oid}"));
            assert_eq!(off["identity_state"], json!("confirmed"), "{oid}");
            assert_eq!(off["model"]["model_id"], json!(expected_model), "{oid}");
            assert_eq!(off["enabled"], json!(expected_enabled), "{oid}");
            assert_eq!(off["priority"], json!(expected_prio), "{oid}");
            assert_eq!(off["context_window"], json!(expected_ctx), "{oid}");
            assert_eq!(
                off["metadata_provenance"],
                json!("official_catalog"),
                "{oid}"
            );
        }

        // Live-catalog `gpt-6.3-astra` and `gpt-6-luna` surface on `oauth_codex`,
        // while explicitly revoked `gpt-6.2-sol` is NEVER resurrected.
        let codex_offerings: Vec<&Value> = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["provider_access_id"] == "pa_codex")
            .collect();
        assert!(codex_offerings
            .iter()
            .any(|o| o["model"]["model_id"] == "gpt-6-luna" && o["enabled"] == true));
        assert!(codex_offerings
            .iter()
            .any(|o| o["model"]["model_id"] == "gpt-6.3-astra" && o["enabled"] == true));
        assert!(!codex_offerings
            .iter()
            .any(|o| o["model"]["model_id"] == "gpt-6.2-sol"));
        assert!(doc["credentials"][1]["authorization"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["model_id"] == "gpt-6.3-astra"));

        // Idempotent second run changes nothing.
        let report2 = reconcile_document_with_builtin_and_curated(
            &mut doc,
            &snapshot,
            &codex_curated,
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("reconcile 2");
        assert!(!report2.changed);
        assert_eq!(report2.confirmed_offerings, 0);
        assert_eq!(report2.surfaced_curated_offerings, 0);
    }

    /// Verification Gate 3:
    /// Live provider discovery + `models.dev`/OpenRouter fallback enrichment admits
    /// an unseen brand-new future model (`openai/gpt-6.9-future`) with honest
    /// `upstream_reported` provenance (never fabricating `official_catalog`/`ready`)
    /// and cleanly excludes `tts`/`embedding`/`moderation`/`whisper`/`realtime`
    /// from the chat picker.
    #[test]
    fn live_discovery_enriches_unseen_future_model_truthfully_and_excludes_non_chat() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );

        let mut registry = PublicModelMetadataIndex::default();
        let models_dev_json = json!({
            "openai": {
                "id": "openai",
                "models": {
                    "gpt-6.9-future": {
                        "id": "gpt-6.9-future",
                        "name": "GPT-6.9 Future",
                        "reasoning": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "cost": { "input": 10.0, "output": 50.0, "cache_read": 0.5 },
                        "limit": { "context": 2_000_000, "output": 256_000 }
                    }
                }
            }
        });
        assert_eq!(registry.ingest_models_dev_payload(&models_dev_json), 1);

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [],
            "providers": [
                {"provider_id": "openai", "name": "OpenAI", "brand": "openai", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oa", "provider_id": "openai", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oa", "provider_access_id": "pa_oa", "base_url": "https://api.openai.com/v1", "protocol": "responses", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_oa", "provider_access_id": "pa_oa", "kind": "api_key", "secret_reference": "mrs_oa", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oa"], "models": []}}
            ],
            "offerings": [],
            "deployments": []
        });

        // Bare OpenAI `/v1/models` payload containing a brand-new future model plus
        // non-chat endpoints (tts, embedding, moderation, whisper, realtime).
        let live_models = vec![
            json!({"id": "gpt-6.9-future"}),
            json!({"id": "tts-1-hd"}),
            json!({"id": "text-embedding-3-large"}),
            json!({"id": "omni-moderation-latest"}),
            json!({"id": "whisper-1"}),
            json!({"id": "gpt-4o-realtime-preview"}),
        ];

        let report = apply_live_discovered_models(
            &mut doc,
            "openai",
            "pa_oa",
            "c_oa",
            Some("openai"),
            &live_models,
            &snapshot,
            Some(&registry),
            true,
        )
        .expect("live discovery");

        assert!(report.changed);
        assert_eq!(report.listed_count, 6);
        assert_eq!(report.enriched_upstream, 1);
        assert!(report.skipped_non_chat >= 4);

        // `gpt-6.9-future` admitted as callable `pending_metadata` + honest `upstream_reported`!
        let future_model = doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6.9-future")
            .expect("gpt-6.9-future model added");
        assert_eq!(
            future_model["registration_state"],
            json!("pending_metadata")
        );
        assert_eq!(
            future_model["metadata_provenance"],
            json!("upstream_reported")
        );
        assert_eq!(future_model["context_window"], json!(2_000_000));
        assert_eq!(future_model["max_output_tokens"], json!(256_000));
        assert_eq!(future_model["display_name"], json!("GPT-6.9 Future"));

        let future_off = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["model"]["model_id"] == "gpt-6.9-future")
            .expect("gpt-6.9-future offering admitted");
        assert_eq!(future_off["enabled"], json!(true));
        assert_eq!(
            future_off["metadata_provenance"],
            json!("upstream_reported")
        );
        assert_eq!(future_off["actual_pricing"]["input"], json!(10.0));
        assert_eq!(future_off["actual_pricing"]["output"], json!(50.0));
        assert_eq!(future_off["actual_pricing"]["cache_read"], json!(0.5));
        assert!(is_chat_picker_eligible_offering(
            future_off,
            Some(future_model)
        ));

        // Credential granted for immediate callability.
        let grants = doc["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap();
        assert!(grants
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.9-future"));

        // Non-chat endpoints MUST NOT be chat-picker eligible!
        for off in doc["offerings"].as_array().unwrap() {
            let mid = off["model"]["model_id"].as_str().unwrap_or("");
            if matches!(
                mid,
                "tts-1-hd"
                    | "text-embedding-3-large"
                    | "omni-moderation-latest"
                    | "whisper-1"
                    | "gpt-4o-realtime-preview"
            ) {
                assert!(
                    !is_chat_picker_eligible_offering(off, None),
                    "non-chat model {mid} must never be chat-picker eligible!"
                );
            }
        }
        assert!(!doc["offerings"].as_array().unwrap().iter().any(|o| {
            matches!(
                o["model"]["model_id"].as_str(),
                Some(
                    "omni-moderation-latest" | "gpt-4o-realtime-preview" | "tts-1-hd" | "whisper-1"
                )
            )
        }));
    }

    #[test]
    fn codex_scoped_credential_grants_gpt_6_3_astra_repairs_orphans_and_respects_revocations() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );
        let prior_doc = json!({
            "contract_version": "2026-04-04",
            "revision": 5,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "display_name": "GPT-6.3 Astra",
                    "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                    "context_window": 1_050_000,
                    "max_output_tokens": 128_000,
                    "registration_state": "ready"
                },
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.2-sol",
                    "display_name": "GPT-6.2 Sol",
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_050_000,
                    "registration_state": "ready"
                },
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.2-astra",
                    "display_name": "GPT-6.2 Astra",
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_050_000,
                    "registration_state": "ready"
                }
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {
                    "connection_id": "c_codex",
                    "provider_access_id": "pa_codex",
                    "base_url": "https://chatgpt.com/backend-api/codex",
                    "protocol": "openai_responses",
                    "enabled": true,
                    "priority": 10,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "cred_codex",
                    "provider_access_id": "pa_codex",
                    "kind": "oauth",
                    "secret_reference": "oauth_codex",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c_codex"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.2-sol"}],
                        "codex_account_grants": {
                            "acct_fp_1": [
                                {"creator_id": "openai", "model_id": "gpt-6.2-sol", "wire_model_id": "gpt-6.2-sol"}
                            ]
                        }
                    }
                }
            ],
            "offerings": [
                // Orphaned enabled `gpt-6.3-astra` offering (exact state produced when `!has_scoped` skipped grants).
                {
                    "offering_id": "off_cur_astra",
                    "provider_access_id": "pa_codex",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_050_000,
                    "enabled": true,
                    "priority": 100
                },
                // Explicitly disabled offering must NOT be granted or re-enabled.
                {
                    "offering_id": "off_disabled_62a",
                    "provider_access_id": "pa_codex",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-6.2-astra"},
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_050_000,
                    "enabled": false,
                    "priority": 100
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep_cur_astra",
                    "offering_id": "off_cur_astra",
                    "connection_id": "c_codex",
                    "wire_model_id": "gpt-6.3-astra",
                    "identity_confidence": "high",
                    "probe_status": "unprobed",
                    "enabled": true,
                    "priority": 100
                },
                {
                    "deployment_id": "dep_disabled_62a",
                    "offering_id": "off_disabled_62a",
                    "connection_id": "c_codex",
                    "wire_model_id": "gpt-6.2-astra",
                    "identity_confidence": "high",
                    "probe_status": "unprobed",
                    "enabled": true,
                    "priority": 100
                }
            ],
            "revocation_history": [
                {
                    "credential_id": "cred_codex",
                    "creator_id": "openai",
                    "model_id": "gpt-6.1-sol",
                    "model_revoked": true,
                    "excluded_wire_model_ids": []
                }
            ]
        });

        let codex_curated = vec![
            // Endpoint-unsupported on oauth_codex: must be staled/never granted.
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6.3-astra".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                display_name: Some("GPT-6.3 Astra".into()),
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: Some(1_050_000),
                max_output_tokens: Some(128_000),
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6.2-astra".into(),
                wire_model_id: "gpt-6.2-astra".into(),
                display_name: None,
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: None,
                max_output_tokens: None,
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6.1-sol".into(),
                wire_model_id: "gpt-6.1-sol".into(),
                display_name: None,
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: None,
                max_output_tokens: None,
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-6-luna".into(),
                wire_model_id: "gpt-6-luna".into(),
                display_name: None,
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: None,
                max_output_tokens: None,
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
            CuratedOfferingSpec {
                creator_id: "openai".into(),
                model_id: "gpt-5.6-terra".into(),
                wire_model_id: "gpt-5.6-terra".into(),
                display_name: None,
                capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
                context_window: None,
                max_output_tokens: None,
                inference_profile: None,
                metadata_provenance: Some("official_catalog".into()),
            },
        ];

        let mut doc = prior_doc.clone();
        let report = reconcile_document_with_builtin_and_curated(
            &mut doc,
            &snapshot,
            &codex_curated,
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("reconcile codex");
        assert!(
            report.changed,
            "must stale orphaned gpt-6.3-astra and surface reachable gpt-6-luna/gpt-5.6-terra"
        );

        // Must pass `record_explicit_revocations` cleanly (narrow-only codex_account_grants preserved!).
        crate::revocation::record_explicit_revocations(&prior_doc, &mut doc)
            .expect("revocation policy accepts non-revoked authorization.models grants");

        let grants = doc["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap();
        assert!(
            grants
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.3-astra"),
            "live-catalog gpt-6.3-astra must be granted on scoped Codex credential"
        );
        let astra_off = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["offering_id"] == "off_cur_astra")
            .expect("astra offering retained");
        assert_ne!(
            astra_off["stale"],
            json!(true),
            "live-catalog astra offering must stay callable (not stale)"
        );
        assert!(
            grants
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6-luna"),
            "newly surfaced gpt-6-luna must be granted on scoped Codex credential"
        );
        assert!(
            grants
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-5.6-terra"),
            "newly surfaced gpt-5.6-terra must be granted on scoped Codex credential"
        );
        assert!(
            !grants
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.2-astra"),
            "disabled offering must NOT be granted"
        );
        assert!(
            !grants
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.1-sol"),
            "revoked model must NEVER be granted"
        );

        // Verify live discovery also grants a brand-new model on a scoped Codex credential
        // and repairs any orphaned enabled wire cleanly.
        let disc = apply_live_discovered_models(
            &mut doc,
            "oauth_codex",
            "pa_codex",
            "c_codex",
            Some("openai"),
            &[
                json!({"slug": "gpt-6.3-astra", "visibility": "list", "supported_in_api": true}),
                json!({"slug": "gpt-6.4-nova", "visibility": "list", "supported_in_api": true, "context_window": 1_050_000}),
            ],
            &snapshot,
            None,
            true,
        )
        .expect("live codex discovery");
        assert!(disc.changed);
        let grants_after = doc["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap();
        assert!(
            grants_after
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.4-nova"),
            "live discovered Codex model must be granted on scoped Codex credential"
        );
        assert!(
            grants_after
                .iter()
                .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.3-astra"),
            "live discovery must grant live-listed gpt-6.3-astra on oauth_codex"
        );

        // Second reconcile is idempotent.
        let report2 = reconcile_document_with_builtin_and_curated(
            &mut doc,
            &snapshot,
            &codex_curated,
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("reconcile idempotent");
        assert!(!report2.changed);
    }

    #[test]
    fn phase15_promotes_models_prefix_filters_non_chat_and_repairs_ready_capabilities() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 7,
            "creators": [
                {"creator_id": "meta", "name": "Meta"}
            ],
            "models": [
                {
                    "creator_id": "meta",
                    "model_id": "muse-ember-1.1",
                    "display_name": "Muse Ember 1.1",
                    "capabilities": ["text"],
                    "context_window": 128_000,
                    "quality_rank": 0.5,
                    "registration_state": "ready",
                    "inference_profile": {
                        "reasoning": {
                            "support": "supported",
                            "wire_format": "reasoning_effort",
                            "can_disable": true,
                            "supported_efforts": ["low", "high"],
                            "default_effort": "high"
                        }
                    }
                }
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "public"},
                {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "brand": "google", "scope": "owner"},
                {"provider_id": "sub_credit_codex", "name": "Codex Credit", "brand": "openai", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_cx", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/zen/go/v1", "protocol": "openai", "enabled": true, "priority": 100, "extra_headers": {}},
                {"connection_id": "c_ag", "provider_access_id": "pa_ag", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "openai", "enabled": true, "priority": 100, "extra_headers": {}},
                {"connection_id": "c_cx", "provider_access_id": "pa_cx", "base_url": "https://api.openai.com/v1", "protocol": "openai", "enabled": true, "priority": 100, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "sec_oc", "key_hint": "sk-o", "enabled": true, "authorization": {"connection_ids": ["c_oc"], "models": [{"creator_id": "meta", "model_id": "muse-ember-1.1"}]}, "quota_policy": {}},
                {"credential_id": "k_ag", "provider_access_id": "pa_ag", "kind": "api_key", "secret_reference": "sec_ag", "key_hint": "sk-a", "enabled": true, "authorization": {"connection_ids": ["c_ag"], "models": []}, "quota_policy": {}},
                {"credential_id": "k_cx", "provider_access_id": "pa_cx", "kind": "api_key", "secret_reference": "sec_cx", "key_hint": "sk-c", "enabled": true, "authorization": {"connection_ids": ["c_cx"], "models": []}, "quota_policy": {}}
            ],
            "offerings": [
                {
                    "offering_id": "o_muse",
                    "provider_access_id": "pa_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"},
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 128_000,
                    "priority": 100
                },
                {
                    "offering_id": "o_ag_flash",
                    "provider_access_id": "pa_ag",
                    "identity_state": "pending_identity",
                    "pending_model_id": "models/gemini-2.5-flash-lite",
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                },
                {
                    "offering_id": "o_ag_banana",
                    "provider_access_id": "pa_ag",
                    "identity_state": "pending_identity",
                    "pending_model_id": "models/nano-banana-pro-preview",
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                },
                {
                    "offering_id": "o_ag_audio",
                    "provider_access_id": "pa_ag",
                    "identity_state": "pending_identity",
                    "pending_model_id": "models/gemini-2.5-flash-native-audio-latest",
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                },
                {
                    "offering_id": "o_ag_aqa",
                    "provider_access_id": "pa_ag",
                    "identity_state": "pending_identity",
                    "pending_model_id": "models/aqa",
                    "enabled": false,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                },
                {
                    "offering_id": "o_cx_rt",
                    "provider_access_id": "pa_cx",
                    "identity_state": "pending_identity",
                    "pending_model_id": "gpt-realtime-mini",
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                },
                {
                    "offering_id": "o_cx_tts",
                    "provider_access_id": "pa_cx",
                    "identity_state": "pending_identity",
                    "pending_model_id": "tts-1-hd",
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                },
                {
                    "offering_id": "o_cx_mod",
                    "provider_access_id": "pa_cx",
                    "identity_state": "pending_identity",
                    "pending_model_id": "omni-moderation-latest",
                    "enabled": true,
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "priority": 100
                }
            ],
            "deployments": [
                {"deployment_id": "d_muse", "offering_id": "o_muse", "connection_id": "c_oc", "wire_model_id": "muse-ember-1.1", "identity_confidence": "high", "probe_status": "passed", "priority": 100},
                {"deployment_id": "d_ag_flash", "offering_id": "o_ag_flash", "connection_id": "c_ag", "wire_model_id": "models/gemini-2.5-flash-lite", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_ag_banana", "offering_id": "o_ag_banana", "connection_id": "c_ag", "wire_model_id": "models/nano-banana-pro-preview", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_ag_audio", "offering_id": "o_ag_audio", "connection_id": "c_ag", "wire_model_id": "models/gemini-2.5-flash-native-audio-latest", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_ag_aqa", "offering_id": "o_ag_aqa", "connection_id": "c_ag", "wire_model_id": "models/aqa", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_cx_rt", "offering_id": "o_cx_rt", "connection_id": "c_cx", "wire_model_id": "gpt-realtime-mini", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_cx_tts", "offering_id": "o_cx_tts", "connection_id": "c_cx", "wire_model_id": "tts-1-hd", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_cx_mod", "offering_id": "o_cx_mod", "connection_id": "c_cx", "wire_model_id": "omni-moderation-latest", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100}
            ]
        });

        let report = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &[],
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("targeted reconcile");
        assert!(report.changed);

        // Must normalize and project cleanly with exact model_kind & service_tier!
        let projected = crate::registration::public_projection_document(
            &doc,
            &defaults,
            &[],
            &snapshot.overlay.release_dates,
            &pricing_rows,
            &media_facts,
        )
        .expect("public projection");

        let find_off = |oid: &str| {
            projected["offerings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["offering_id"] == oid)
                .unwrap_or_else(|| panic!("missing offering {oid}"))
        };
        let find_model = |mid: &str| {
            projected["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["model_id"] == mid)
                .unwrap_or_else(|| panic!("missing model {mid}"))
        };

        // 1. Already-ready `meta::muse-ember-1.1` & its confirmed offering repaired!
        let muse_m = find_model("muse-ember-1.1");
        assert!(
            muse_m["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == "thinking"),
            "muse model must include thinking: {}",
            muse_m["capabilities"]
        );
        assert_eq!(muse_m["context_window"], json!(1_048_576));
        assert!(muse_m["quality_rank"].as_f64().unwrap() > 0.5);
        let muse_o = find_off("o_muse");
        assert!(muse_o["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "thinking"));
        assert_eq!(muse_o["context_window"], json!(1_048_576));
        assert_eq!(muse_o["service_tier"], json!("subscription"));

        // 2. `models/` prefix stripped & canonical creator assigned cleanly!
        let flash_o = find_off("o_ag_flash");
        assert_eq!(flash_o["identity_state"], json!("confirmed"));
        assert_eq!(flash_o["model"]["creator_id"], json!("google"));
        assert_eq!(flash_o["model"]["model_id"], json!("gemini-2.5-flash-lite"));
        assert_eq!(flash_o["model_kind"], json!("chat"));

        // 3. Non-chat endpoints cleanly typed so they never pollute chat picker!
        let banana_o = find_off("o_ag_banana");
        assert_eq!(banana_o["identity_state"], json!("confirmed"));
        assert_eq!(banana_o["model"]["creator_id"], json!("google"));
        assert_eq!(
            banana_o["model"]["model_id"],
            json!("nano-banana-pro-preview")
        );
        assert_eq!(banana_o["model_kind"], json!("image_generation"));
        assert_eq!(banana_o["capabilities"], json!(["image_gen"]));

        let audio_o = find_off("o_ag_audio");
        assert_eq!(audio_o["identity_state"], json!("confirmed"));
        assert_eq!(audio_o["model"]["creator_id"], json!("google"));
        assert_eq!(audio_o["model_kind"], json!("realtime"));

        let aqa_o = find_off("o_ag_aqa");
        assert_eq!(aqa_o["identity_state"], json!("confirmed"));
        assert_eq!(aqa_o["model"]["creator_id"], json!("google"));
        assert_eq!(aqa_o["model_kind"], json!("auxiliary"));
        assert_eq!(
            aqa_o["enabled"],
            json!(false),
            "explicit disabled switch preserved"
        );

        let rt_o = find_off("o_cx_rt");
        assert_eq!(rt_o["model"]["creator_id"], json!("openai"));
        assert_eq!(rt_o["model_kind"], json!("realtime"));
        assert_eq!(
            find_model("gpt-realtime-mini")["registration_state"],
            json!("pending_metadata")
        );

        let tts_o = find_off("o_cx_tts");
        assert_eq!(tts_o["model"]["creator_id"], json!("openai"));
        assert_eq!(tts_o["model_kind"], json!("speech_synthesis"));
        assert_eq!(tts_o["capabilities"], json!(["tts"]));

        let mod_o = find_off("o_cx_mod");
        assert_eq!(mod_o["model"]["creator_id"], json!("openai"));
        assert_eq!(mod_o["model_kind"], json!("moderation"));

        // 4. Second run is 100% idempotent.
        let report2 = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &[],
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("reconcile idempotent");
        assert!(!report2.changed);
    }

    #[test]
    fn oauth_codex_unsupported_model_is_never_surfaced_and_existing_offering_is_staled() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );
        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 9,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "display_name": "GPT-6.3 Astra",
                    "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                    "context_window": 1_050_000,
                    "max_output_tokens": 128_000,
                    "registration_state": "ready",
                    "quality_rank": 90.0
                }
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "owner"},
                {"provider_id": "sub_credit_codex", "name": "ChatGPT (Codex) API", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_credit", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_codex", "provider_access_id": "pa_codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c_credit", "provider_access_id": "pa_credit", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred_codex",
                    "provider_access_id": "pa_codex",
                    "kind": "oauth",
                    "secret_reference": "oauth_codex",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c_codex"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}],
                        "codex_account_grants": {
                            "fp-account": [
                                {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                            ]
                        }
                    }
                },
                {
                    "credential_id": "cred_credit",
                    "provider_access_id": "pa_credit",
                    "kind": "api_key",
                    "secret_reference": "mrs_credit",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c_credit"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off_codex_astra", "provider_access_id": "pa_codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "vision", "thinking"], "context_window": 1_050_000, "enabled": true, "stale": false, "priority": 100},
                {"offering_id": "off_credit_astra", "provider_access_id": "pa_credit", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "vision", "thinking"], "context_window": 1_050_000, "enabled": true, "stale": false, "priority": 100}
            ],
            "deployments": [
                {"deployment_id": "dep_codex_astra", "offering_id": "off_codex_astra", "connection_id": "c_codex", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "unprobed", "enabled": true, "priority": 100},
                {"deployment_id": "dep_credit_astra", "offering_id": "off_credit_astra", "connection_id": "c_credit", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "unprobed", "enabled": true, "priority": 100}
            ]
        });
        let curated = vec![CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
            wire_model_id: "gpt-6.3-astra".into(),
            display_name: Some("GPT-6.3 Astra".into()),
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: Some(1_050_000),
            max_output_tokens: Some(128_000),
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        }];
        // Mark `off_codex_astra` stale first to verify reconciliation un-stales it
        // once live `codex_curated` lists `gpt-6.3-astra`.
        doc["offerings"][0]["stale"] = json!(true);
        let report = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &curated,
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("reconcile");
        assert!(report.changed);
        let codex_off = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["offering_id"] == "off_codex_astra")
            .unwrap();
        assert_eq!(
            codex_off["stale"],
            json!(false),
            "oauth_codex offering confirmed by live catalog must be un-staled"
        );
        let credit_off = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["offering_id"] == "off_credit_astra")
            .unwrap();
        assert_ne!(
            credit_off["stale"],
            json!(true),
            "API-key route must stay callable"
        );
        assert_eq!(
            doc["offerings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|o| o["provider_access_id"] == "pa_codex"
                    && o["model"]["model_id"] == "gpt-6.3-astra")
                .count(),
            1,
            "reconcile must not duplicate existing oauth_codex offering for gpt-6.3-astra"
        );
        let report2 = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &curated,
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("reconcile idempotent");
        assert!(!report2.changed);
    }

    #[test]
    fn curated_access_opt_out_prevents_silent_auto_enable_of_disabled_variants_and_creators() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );

        let mut registry = PublicModelMetadataIndex::default();
        registry.ingest_openrouter_payload(&json!({
            "data": [
                {
                    "id": "zhipu/glm-5.3-fast",
                    "name": "GLM-5.3 Fast",
                    "context_length": 200_000,
                    "top_provider": {"max_completion_tokens": 32_768}
                },
                {
                    "id": "moonshot/kimi-k3.1-pro-fast",
                    "name": "Kimi K3.1 Pro Fast",
                    "context_length": 256_000,
                    "top_provider": {"max_completion_tokens": 32_768}
                },
                {
                    "id": "zhipu/glm-6-preview",
                    "name": "GLM-6 Preview",
                    "context_length": 256_000,
                    "top_provider": {"max_completion_tokens": 32_768}
                },
                {
                    "id": "opencode/jev-1.16",
                    "name": "Jev 1.16",
                    "context_length": 128_000,
                    "top_provider": {"max_completion_tokens": 16_384}
                },
                {
                    "id": "deepseek/deepseek-v4.2-flash",
                    "name": "DeepSeek V4.2 Flash",
                    "context_length": 1_000_000,
                    "top_provider": {"max_completion_tokens": 64_000}
                }
            ]
        }));

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 12,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "moonshot", "name": "Moonshot"},
                {"creator_id": "stepfun", "name": "StepFun"},
                {"creator_id": "zhipu", "name": "Zhipu"}
            ],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash", "capabilities": ["text"], "context_window": 1_048_576, "registration_state": "ready"},
                {"creator_id": "moonshot", "model_id": "kimi-k2.7-code", "display_name": "Kimi K2.7 Code", "capabilities": ["text"], "context_window": 256_000, "registration_state": "ready"},
                {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro", "display_name": "Kimi K3.1 Pro", "capabilities": ["text"], "context_window": 256_000, "registration_state": "ready"},
                {"creator_id": "stepfun", "model_id": "step-5", "display_name": "Step-5", "capabilities": ["text"], "context_window": 1_000_000, "registration_state": "ready"},
                {"creator_id": "zhipu", "model_id": "glm-5.3", "display_name": "GLM-5.3", "capabilities": ["text"], "context_window": 200_000, "registration_state": "ready"}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/zen/go/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "mrs_oc", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oc"], "models": []}}
            ],
            "offerings": [
                {"offering_id": "off_ds", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "enabled": true, "priority": 100},
                {"offering_id": "off_k27", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k2.7-code"}, "capabilities": ["text"], "enabled": true, "priority": 100},
                {"offering_id": "off_k31", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro"}, "capabilities": ["text"], "enabled": false, "priority": 100},
                {"offering_id": "off_step5", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "stepfun", "model_id": "step-5"}, "capabilities": ["text"], "enabled": false, "priority": 100},
                {"offering_id": "off_glm53", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "glm-5.3"}, "capabilities": ["text"], "enabled": false, "priority": 100}
            ],
            "deployments": []
        });

        let report = apply_live_discovered_models(
            &mut doc,
            "opencode_go",
            "pa_oc",
            "c_oc",
            None,
            &[
                json!({"id": "glm-5.3-fast"}),
                json!({"id": "kimi-k3.1-pro-fast"}),
                json!({"id": "deepseek-v4.1-flash-fast"}),
                json!({"id": "kimi-k2.7-code-highspeed"}),
                json!({"id": "glm-6-preview"}),
                json!({"id": "jev-1.16"}),
                json!({"id": "mystery-unverified-x"}),
                json!({"id": "deepseek-v4.2-flash"}),
            ],
            &snapshot,
            Some(&registry),
            true,
        )
        .expect("live discovery");
        assert!(report.changed);

        let find_off = |mid: &str| {
            doc["offerings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["model"]["model_id"] == mid)
                .unwrap_or_else(|| panic!("expected offering for {mid}"))
                .clone()
        };
        for blocked in [
            "glm-5.3-fast",
            "kimi-k3.1-pro-fast",
            "deepseek-v4.1-flash-fast",
            "kimi-k2.7-code-highspeed",
            "glm-6-preview",
            "jev-1.16",
            "mystery-unverified-x",
        ] {
            let off = find_off(blocked);
            assert_eq!(
                off["enabled"],
                json!(false),
                "{blocked} must stay disabled under owner opt-out / speed-premium policy: {off}"
            );
            assert_eq!(off["enablement_source"], json!("catalog_default"));
        }
        // Creator `deepseek` IS enabled on `pa_oc`, and `deepseek-v4.2-flash` is
        // upstream-reported (not unverified, not a speed-premium `-fast` clone).
        let ds_new = find_off("deepseek-v4.2-flash");
        assert_eq!(ds_new["enabled"], json!(true));
        assert_eq!(ds_new["enablement_source"], json!("auto_admitted"));

        let grants = doc["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap();
        assert!(!grants.iter().any(|g| g["model_id"] == "glm-5.3-fast"));
        assert!(!grants.iter().any(|g| g["model_id"] == "kimi-k3.1-pro-fast"));
        assert!(!grants
            .iter()
            .any(|g| g["model_id"] == "deepseek-v4.1-flash-fast"));
        assert!(!grants
            .iter()
            .any(|g| g["model_id"] == "kimi-k2.7-code-highspeed"));
        assert!(!grants.iter().any(|g| g["model_id"] == "jev-1.16"));
        assert!(grants
            .iter()
            .any(|g| g["model_id"] == "deepseek-v4.2-flash"));
    }

    #[test]
    fn gemini_helium_is_in_builtin_catalog_and_upgrades_pending_model_to_ready() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );
        let helium = snapshot
            .overlay
            .models
            .get(&("google".to_owned(), "gemini-helium".to_owned()))
            .expect("google/gemini-helium in built-in catalog");
        assert_eq!(helium["context_window"], json!(1_048_576));
        assert_eq!(helium["list_pricing"]["input"], json!(1.5));
        assert_eq!(helium["list_pricing"]["output"], json!(7.5));
        assert_eq!(
            helium["inference_profile"]["reasoning"]["supported_efforts"],
            json!(["minimal", "low", "medium", "high", "xhigh"])
        );
        assert_eq!(
            helium["inference_profile"]["reasoning"]["default_effort"],
            json!("high")
        );
        assert_eq!(
            snapshot.overlay.release_dates.get("gemini-helium"),
            Some(&json!("2026-12-18"))
        );

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "google", "name": "Google"}],
            "models": [{
                "creator_id": "google",
                "model_id": "gemini-helium",
                "display_name": "Gemini Helium",
                "quality_rank": 0.5,
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "registration_state": "pending_metadata",
                "metadata_provenance": "upstream_reported"
            }],
            "providers": [
                {"provider_id": "gemini", "name": "Google Gemini", "brand": "gemini", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_g", "provider_id": "gemini", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_g", "provider_access_id": "pa_g", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "gemini", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_g", "provider_access_id": "pa_g", "kind": "api_key", "secret_reference": "mrs_g", "key_hint": "AIza...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_g"], "models": [{"creator_id": "google", "model_id": "gemini-helium"}]}}
            ],
            "offerings": [{
                "offering_id": "off_helium",
                "provider_access_id": "pa_g",
                "identity_state": "confirmed",
                "model": {"creator_id": "google", "model_id": "gemini-helium"},
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "metadata_provenance": "upstream_reported",
                "enabled": true,
                "priority": 100
            }],
            "deployments": [{
                "deployment_id": "dep_helium",
                "offering_id": "off_helium",
                "connection_id": "c_g",
                "wire_model_id": "models/gemini-helium",
                "identity_confidence": "high",
                "probe_status": "unprobed",
                "enabled": true,
                "priority": 100
            }]
        });

        let report = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &[],
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("reconcile");
        assert!(report.changed);
        let m = &doc["models"][0];
        assert_eq!(m["registration_state"], json!("ready"));
        assert_eq!(m["metadata_provenance"], json!("official_catalog"));
        assert_eq!(
            doc["offerings"][0]["metadata_provenance"],
            json!("official_catalog")
        );

        let (controls, _) =
            crate::controls::reasoning_controls(&doc, &defaults, &[], &BTreeSet::new(), false, 0.0)
                .expect("reasoning_controls");
        let row = controls
            .iter()
            .find(|r| r["model_id"] == "gemini-helium" && r["provider_id"] == "")
            .expect("auto control row");
        assert_eq!(row["support"], json!("supported"));
        assert_eq!(
            row["depths"],
            json!(["default", "minimal", "low", "medium", "high", "xhigh"])
        );
        assert_eq!(row["default_depth"], json!("high"));
        assert_eq!(row["restoration"]["replacements"]["max"], json!("xhigh"));
    }

    #[test]
    fn unseen_model_with_complete_upstream_metadata_auto_registers_ready_with_reasoning_controls() {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );

        let mut registry = PublicModelMetadataIndex::default();
        let models_dev = json!({
            "google": {
                "id": "google",
                "models": {
                    "gemini-5-krypton": {
                        "id": "gemini-5-krypton",
                        "name": "Gemini 5 Krypton",
                        "reasoning": true,
                        "reasoning_options": [
                            {"type": "effort", "values": ["minimal", "low", "medium", "high", "xhigh"]}
                        ],
                        "release_date": "2026-12-20",
                        "modalities": {"input": ["text", "image", "video"], "output": ["text"]},
                        "cost": {"input": 2.0, "output": 10.0, "cache_read": 0.1},
                        "limit": {"context": 2_097_152, "output": 131_072}
                    }
                }
            }
        });
        assert_eq!(registry.ingest_models_dev_payload(&models_dev), 1);

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "google", "name": "Google"}],
            "models": [],
            "providers": [
                {"provider_id": "openrouter", "name": "OpenRouter", "brand": "openrouter", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_or", "provider_access_id": "pa_or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai_chat", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_or", "provider_access_id": "pa_or", "kind": "api_key", "secret_reference": "mrs_or", "key_hint": "sk-or-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_or"], "models": []}}
            ],
            "offerings": [],
            "deployments": []
        });

        let report = apply_live_discovered_models(
            &mut doc,
            "openrouter",
            "pa_or",
            "c_or",
            None,
            &[json!({"id": "google/gemini-5-krypton"})],
            &snapshot,
            Some(&registry),
            true,
        )
        .expect("live discovery");
        assert!(report.changed);

        let m = doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model_id"] == "gemini-5-krypton")
            .expect("auto-registered model");
        assert_eq!(m["registration_state"], json!("ready"));
        assert_eq!(m["metadata_provenance"], json!("upstream_reported"));
        assert_eq!(
            m["registration_metadata"]["release_date"],
            json!("2026-12-20")
        );
        assert_eq!(
            m["registration_metadata"]["source_urls"],
            json!(["https://models.dev/api.json"])
        );
        assert_eq!(m["list_pricing"]["input"], json!(2.0));
        assert_eq!(m["list_pricing"]["output"], json!(10.0));

        let prepared = crate::registration::prepare_registration_document(
            &doc,
            &doc,
            &defaults,
            &[],
            &Map::new(),
            &pricing_rows,
            &BTreeSet::new(),
            &media_facts,
            &BTreeSet::new(),
        )
        .expect("prepare_registration_document accepts auto-registered upstream model");
        let pm = prepared["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model_id"] == "gemini-5-krypton")
            .unwrap();
        assert_eq!(pm["registration_state"], json!("ready"));
        assert_eq!(pm["registration_issues"], json!([]));

        let (controls, _) = crate::controls::reasoning_controls(
            &prepared,
            &defaults,
            &[],
            &BTreeSet::new(),
            false,
            0.0,
        )
        .expect("reasoning_controls");
        let row = controls
            .iter()
            .find(|r| r["model_id"] == "gemini-5-krypton" && r["provider_id"] == "")
            .expect("krypton auto reasoning row");
        assert_eq!(row["support"], json!("supported"));
        assert_eq!(
            row["depths"],
            json!(["default", "minimal", "low", "medium", "high", "xhigh"])
        );
        assert_eq!(row["restoration"]["replacements"]["max"], json!("xhigh"));
    }

    #[test]
    fn backfill_pending_models_populates_reasoning_and_promotes_complete_upstream_model() {
        let mut registry = PublicModelMetadataIndex::default();
        let models_dev = json!({
            "google": {
                "id": "google",
                "models": {
                    "gemini-future-ultra": {
                        "id": "gemini-future-ultra",
                        "name": "Gemini Future Ultra",
                        "reasoning": true,
                        "reasoning_options": [
                            {"type": "effort", "values": ["low", "medium", "high", "xhigh"]}
                        ],
                        "release_date": "2026-12-21",
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "cost": {"input": 3.0, "output": 15.0},
                        "limit": {"context": 1_048_576, "output": 65_536}
                    }
                }
            }
        });
        assert_eq!(registry.ingest_models_dev_payload(&models_dev), 1);

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "google", "name": "Google"}],
            "models": [{
                "creator_id": "google",
                "model_id": "gemini-future-ultra",
                "display_name": "Gemini Future Ultra",
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "registration_state": "pending_metadata",
                "metadata_provenance": "upstream_reported"
            }],
            "providers": [
                {"provider_id": "openrouter", "name": "OpenRouter", "brand": "openrouter", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_or", "provider_access_id": "pa_or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai_chat", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [],
            "offerings": [{
                "offering_id": "off_fu",
                "provider_access_id": "pa_or",
                "identity_state": "confirmed",
                "model": {"creator_id": "google", "model_id": "gemini-future-ultra"},
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "metadata_provenance": "upstream_reported",
                "enabled": true,
                "priority": 100
            }],
            "deployments": []
        });

        let updated = backfill_pending_models_from_public_registry(&mut doc, &registry);
        assert!(updated >= 1);
        assert_eq!(doc["models"][0]["registration_state"], json!("ready"));
        assert_eq!(
            doc["models"][0]["inference_profile"]["reasoning"]["supported_efforts"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(
            doc["offerings"][0]["inference_profile"]["reasoning"]["supported_efforts"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(
            doc["models"][0]["metadata_provenance"],
            json!("upstream_reported")
        );
    }

    #[test]
    fn backfill_pending_models_clamps_offering_context_and_capabilities_to_model_bounds() {
        // Reproduces the real-world failure where `custom::deepseek-v4.1-flash-fast`
        // had `model.context_window = 1_000_000`, `offering.context_window = 128_000`,
        // and `models.dev` reported `1_048_576`, previously triggering
        // `offering_context_expansion` during `normalize_document`, as well as
        // a non-reasoning model whose offering previously carried `"thinking"`.
        let mut registry = PublicModelMetadataIndex::default();
        let models_dev = json!({
            "baseten": {
                "id": "baseten",
                "models": {
                    "deepseek-ai/DeepSeek-V4.1-Flash-Fast": {
                        "id": "deepseek-ai/DeepSeek-V4.1-Flash-Fast",
                        "name": "DeepSeek V4.1 Flash Fast",
                        "reasoning": true,
                        "reasoning_options": [
                            {"type": "effort", "values": ["low", "high", "max"]}
                        ],
                        "release_date": "2026-12-14",
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "cost": {"input": 0.3, "output": 1.2},
                        "limit": {"context": 1_048_576, "output": 131_072}
                    },
                    "plain-chat-model": {
                        "id": "plain-chat-model",
                        "name": "Plain Chat Model",
                        "reasoning": false,
                        "release_date": "2026-12-10",
                        "modalities": {"input": ["text"], "output": ["text"]},
                        "cost": {"input": 0.1, "output": 0.2},
                        "limit": {"context": 65_536, "output": 8_192}
                    }
                }
            }
        });
        assert_eq!(registry.ingest_models_dev_payload(&models_dev), 2);

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "custom", "name": "Custom"}],
            "models": [
                {
                    "creator_id": "custom",
                    "model_id": "deepseek-v4.1-flash-fast",
                    "display_name": "DeepSeek V4.1 Flash Fast",
                    "capabilities": ["text", "thinking"],
                    "context_window": 1_000_000,
                    "quality_rank": 0.5,
                    "registration_state": "pending_metadata",
                    "metadata_provenance": "upstream_reported"
                },
                {
                    "creator_id": "custom",
                    "model_id": "plain-chat-model",
                    "display_name": "Plain Chat Model",
                    "capabilities": ["text", "thinking"],
                    "context_window": 32_768,
                    "quality_rank": 0.5,
                    "registration_state": "pending_metadata",
                    "metadata_provenance": "unverified"
                }
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/v1", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [],
            "offerings": [
                {
                    "offering_id": "off_fast",
                    "provider_access_id": "pa_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "custom", "model_id": "deepseek-v4.1-flash-fast"},
                    "capabilities": ["text", "thinking"],
                    "context_window": 128_000,
                    "metadata_provenance": "upstream_reported",
                    "enabled": true,
                    "priority": 100
                },
                {
                    "offering_id": "off_plain",
                    "provider_access_id": "pa_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "custom", "model_id": "plain-chat-model"},
                    "capabilities": ["text", "thinking"],
                    "context_window": 32_768,
                    "metadata_provenance": "unverified",
                    "enabled": true,
                    "priority": 100
                }
            ],
            "deployments": []
        });

        let updated = backfill_pending_models_from_public_registry(&mut doc, &registry);
        assert!(updated >= 2);
        // Offering context must clamp to its bound model's 1_000_000 (never 1_048_576).
        assert_eq!(doc["offerings"][0]["context_window"], json!(1_000_000));
        // Non-reasoning model's offering must drop `"thinking"` in lockstep with the model.
        assert_eq!(doc["models"][1]["capabilities"], json!(["text"]));
        assert_eq!(doc["offerings"][1]["capabilities"], json!(["text"]));

        // Must pass strict domain normalization without `offering_context_expansion`
        // or `offering_capability_expansion`.
        crate::domain::normalize_document(&doc, Some(2), &ModelDefaultsTable::default(), &[])
            .expect("backfilled document passes normalize_document");
    }

    #[test]
    fn curated_offering_reconciliation_propagates_provider_inference_profile_to_ready_and_wire_matched_offerings(
    ) {
        let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
        let snapshot = build_builtin_catalog_snapshot(
            &templates,
            &defaults,
            &pricing_rows,
            &media_facts,
            None,
        );
        let ds1214_model = snapshot
            .overlay
            .lookup_model("deepseek", "deepseek-v4.1-flash-1214")
            .expect("ds1214")
            .clone();
        assert_eq!(
            ds1214_model["inference_profile"]["reasoning"]["wire_format"],
            json!("thinking_type")
        );
        assert_eq!(
            ds1214_model["inference_profile"]["reasoning"]["can_disable"],
            json!(true)
        );

        // Existing `opencode_go` offering binds canonical `deepseek-v4.1-flash-1214`
        // behind deployment wire `deepseek-v4.1-flash` without an offering-level
        // `inference_profile`. Reconciliation must attach OpenCode Go's always-on
        // `reasoning_effort` profile via the wire match AND attach offering-level
        // profiles to newly surfaced `ready` offerings (`deepseek-v4-pro`, etc.).
        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "deepseek", "name": "DeepSeek"}],
            "models": [ds1214_model],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "cred_oc", "provider_access_id": "pa_oc", "kind": "api_key", "enabled": true, "authorization": {"mode": "all"}}
            ],
            "offerings": [
                {
                    "offering_id": "off_ds1214",
                    "provider_access_id": "pa_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_000_000,
                    "max_output_tokens": 384_000,
                    "metadata_provenance": "official_catalog",
                    "enabled": true,
                    "priority": 100
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep_ds1214",
                    "offering_id": "off_ds1214",
                    "connection_id": "c_oc",
                    "wire_model_id": "deepseek-v4.1-flash",
                    "identity_confidence": "high",
                    "probe_status": "passed",
                    "enabled": true,
                    "priority": 100
                }
            ]
        });

        let report = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &[],
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("reconcile opencode_go");
        assert!(report.changed);

        let offerings = doc["offerings"].as_array().expect("offerings");
        let off_ds1214 = offerings
            .iter()
            .find(|o| o["offering_id"] == "off_ds1214")
            .expect("existing ds1214 offering");
        assert_eq!(
            off_ds1214["inference_profile"]["reasoning"]["wire_format"],
            json!("reasoning_effort"),
            "existing wire-matched offering must receive opencode_go reasoning_effort profile"
        );
        assert_eq!(
            off_ds1214["inference_profile"]["reasoning"]["can_disable"],
            json!(false)
        );
        assert_eq!(
            off_ds1214["inference_profile"]["reasoning"]["supported_efforts"],
            json!(["low", "high", "max"])
        );

        // Merging model (can_disable: true, thinking_type) -> offering (can_disable: false, reasoning_effort)
        // must validate cleanly and report can_disable: false.
        let model_row = doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model_id"] == "deepseek-v4.1-flash-1214")
            .expect("model row");
        let merged = crate::inference::resolve_inference_profile(
            Some(model_row),
            Some(off_ds1214),
            None,
            None,
        )
        .expect("merged model->offering profile must validate");
        assert_eq!(merged["reasoning"]["can_disable"], json!(false));
        assert_eq!(
            merged["reasoning"]["wire_format"],
            json!("reasoning_effort")
        );

        // Newly surfaced `ready` offering on `opencode_go` (e.g. `deepseek-v4-pro`)
        // must also carry its curated provider offering `inference_profile`.
        if let Some(off_v4_pro) = offerings
            .iter()
            .find(|o| o["model"]["model_id"] == "deepseek-v4-pro")
        {
            assert_eq!(
                off_v4_pro["inference_profile"]["reasoning"]["can_disable"],
                json!(false)
            );
            assert_eq!(
                off_v4_pro["inference_profile"]["reasoning"]["wire_format"],
                json!("reasoning_effort")
            );
        }

        // Second pass must be idempotent.
        let report2 = reconcile_document_with_builtin_and_curated_scoped(
            &mut doc,
            &snapshot,
            &[],
            &defaults,
            &pricing_rows,
            &media_facts,
            &BTreeSet::new(),
            ReconcileScope::Targeted,
        )
        .expect("second reconcile");
        assert!(
            !report2.changed,
            "curated profile reconciliation must be idempotent"
        );
    }
}
