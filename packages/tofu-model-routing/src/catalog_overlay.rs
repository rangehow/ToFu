//! Runtime hot-swappable cloud model catalog overlay (`tofu.model-catalog-bundle/v1`)
//! and idempotent owner document reconciliation.
//!
//! Signature verification happens fail-closed in `tofu_core_utils::catalog_bundle`
//! before any bundle enters `install_catalog_overlay`. Reconciliation upgrades
//! matching `pending_identity` Offerings and `pending_metadata` Models cleanly
//! without ever overwriting owner switches, credentials, priorities, or revocations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Map, Value};

use crate::catalog::{merge_missing_catalog_entities, reconcile_catalog_identities};
use crate::creator_identity::{strip_channel_tier_suffix, strip_routing_decoration};
use crate::domain::MANAGED_TIER_TAGS;
use crate::error::RoutingError;
use crate::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS;
use crate::inference::validate_inference_profile;
use crate::json_util::{as_exact_i64, as_finite_f64, as_plain_object, json_f64, py_text_or_empty};
use crate::model_defaults::{spelling_identity, ModelDefaultsEntry, ModelDefaultsTable};
use crate::offering::UNKNOWN_CONTEXT_ADMISSION_BUDGET;
use crate::registration::{
    caps_set, model_kind_for_model, project_normalized_document, registration_missing_fields,
};

const COMPILED_APP_VERSION: &str = include_str!("../../../VERSION");

fn parse_app_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let core = trimmed.split('-').next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn item_compatible_with_app(obj: &Map<String, Value>, current_app: Option<&str>) -> bool {
    let Some(required) = obj
        .get("min_app_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    let Some(current) = current_app.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    match (parse_app_semver(current), parse_app_semver(required)) {
        (Some(cur), Some(req)) => cur >= req,
        _ => false,
    }
}

fn is_supported_template_protocol(protocol: Option<&str>) -> bool {
    let Some(raw) = protocol.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let lower = raw.to_ascii_lowercase();
    lower == "responses"
        || lower == "local_cli"
        || SUPPORTED_NATIVE_WIRE_PROTOCOLS.contains(&lower.as_str())
}

#[derive(Clone, Debug)]
pub struct CatalogOverlay {
    pub catalog_version: String,
    pub published_at: String,
    pub verified_key_id: String,
    pub creators: BTreeMap<String, Value>,
    pub models: BTreeMap<(String, String), Value>,
    pub models_by_lower: BTreeMap<String, Vec<(String, String)>>,
    pub inference_defaults: ModelDefaultsTable,
    pub release_dates: Map<String, Value>,
    pub context_windows: BTreeMap<String, i64>,
    pub media_facts: BTreeMap<(String, String), Value>,
    /// Lowercased wire id -> (creator_id, model_id, optional provider_id).
    pub wire_mappings: BTreeMap<String, (String, String, Option<String>)>,
    /// Lowercased deprecated alias -> (creator_id, model_id).
    pub deprecated_aliases: BTreeMap<String, (String, String)>,
    pub pricing_rows: Map<String, Value>,
    /// Full hot-swappable provider onboarding templates keyed by template `key`.
    pub provider_templates: BTreeMap<String, Value>,
    /// Template keys explicitly retired/hidden by the signed overlay.
    pub retired_template_keys: BTreeSet<String>,
    /// Curated MCP catalog entries keyed by server `id`.
    pub mcp_catalog: BTreeMap<String, Value>,
    /// Curated MCP catalog `id`s retired by the signed overlay.
    pub retired_mcp_ids: BTreeSet<String>,
    /// Curated skill catalog entries keyed by skill `id`.
    pub skills_catalog: BTreeMap<String, Value>,
    /// Curated skill catalog `id`s retired by the signed overlay.
    pub retired_skill_ids: BTreeSet<String>,
    /// Count of bundle items skipped because they require a newer app version
    /// or unsupported wire protocol (keeps older binaries safe on a single feed).
    pub skipped_incompatible_items: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogReconcileStats {
    pub added_models: usize,
    pub upgraded_models: usize,
    pub confirmed_offerings: usize,
    pub changed: bool,
}

fn overlay_lock() -> &'static RwLock<Option<Arc<CatalogOverlay>>> {
    static LOCK: OnceLock<RwLock<Option<Arc<CatalogOverlay>>>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(None))
}

static OVERLAY_SKIPPED_STALE: AtomicBool = AtomicBool::new(false);

pub fn overlay_skipped_stale() -> bool {
    OVERLAY_SKIPPED_STALE.load(Ordering::Acquire)
}

pub fn set_overlay_skipped_stale(skipped: bool) {
    OVERLAY_SKIPPED_STALE.store(skipped, Ordering::Release);
}

pub fn active_catalog_overlay() -> Option<Arc<CatalogOverlay>> {
    overlay_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn clear_catalog_overlay() {
    *overlay_lock().write().unwrap_or_else(|e| e.into_inner()) = None;
    set_overlay_skipped_stale(false);
}

impl CatalogOverlay {
    pub fn from_verified_bundle(
        bundle: &Value,
        catalog_version: &str,
        published_at: &str,
        verified_key_id: &str,
    ) -> Result<Self, RoutingError> {
        Self::from_verified_bundle_for_app(
            bundle,
            catalog_version,
            published_at,
            verified_key_id,
            Some(COMPILED_APP_VERSION.trim()),
        )
    }

    pub fn from_verified_bundle_for_app(
        bundle: &Value,
        catalog_version: &str,
        published_at: &str,
        verified_key_id: &str,
        current_app_version: Option<&str>,
    ) -> Result<Self, RoutingError> {
        let Some(obj) = as_plain_object(bundle) else {
            return Err(RoutingError::routing(
                "catalog bundle must be a JSON object",
            ));
        };
        let mut skipped_incompatible_items = 0usize;
        let mut creators = BTreeMap::new();
        if let Some(arr) = obj.get("creators").and_then(Value::as_array) {
            for row in arr {
                if let Some(cobj) = as_plain_object(row) {
                    let cid = py_text_or_empty(cobj.get("creator_id"));
                    if !cid.is_empty() {
                        creators.insert(cid, row.clone());
                    }
                }
            }
        }

        let mut models = BTreeMap::new();
        let mut models_by_lower: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut exact_defaults: BTreeMap<(String, String), ModelDefaultsEntry> = BTreeMap::new();
        let mut release_dates = Map::new();
        let mut context_windows = BTreeMap::new();
        let mut media_facts = BTreeMap::new();

        if let Some(arr) = obj.get("models").and_then(Value::as_array) {
            for row in arr {
                let Some(mobj) = as_plain_object(row) else {
                    continue;
                };
                if !item_compatible_with_app(mobj, current_app_version) {
                    skipped_incompatible_items += 1;
                    continue;
                }
                let cid = py_text_or_empty(mobj.get("creator_id"));
                let mid = py_text_or_empty(mobj.get("model_id"));
                if cid.is_empty() || mid.is_empty() {
                    continue;
                }
                let key = (cid.clone(), mid.clone());
                let lower_mid = mid.to_ascii_lowercase();
                let bucket = models_by_lower.entry(lower_mid.clone()).or_default();
                if !bucket.contains(&key) {
                    bucket.push(key.clone());
                }
                if let Some(ctx) = mobj.get("context_window").and_then(as_exact_i64) {
                    if ctx > 0 {
                        context_windows.insert(lower_mid.clone(), ctx);
                    }
                }
                if let Some(rd) = mobj
                    .get("release_date")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        mobj.get("registration_metadata")
                            .and_then(as_plain_object)
                            .and_then(|rm| rm.get("release_date"))
                            .and_then(Value::as_str)
                    })
                    .filter(|s| !s.is_empty())
                {
                    release_dates.insert(mid.clone(), Value::String(rd.to_owned()));
                    release_dates.insert(lower_mid.clone(), Value::String(rd.to_owned()));
                }
                if let Some(ip) = mobj.get("inference_profile") {
                    if let Ok(validated) = validate_inference_profile(ip, "inference_profile") {
                        exact_defaults.insert(
                            key.clone(),
                            ModelDefaultsEntry {
                                profile: Value::Object(validated),
                                previous: Vec::new(),
                            },
                        );
                    }
                }
                let mut mfacts = Map::new();
                if let Some(mp) = mobj.get("media_pricing").filter(|v| !v.is_null()) {
                    mfacts.insert("media_pricing".into(), mp.clone());
                }
                if let Some(mp) = mobj.get("media_profile").filter(|v| !v.is_null()) {
                    mfacts.insert("media_profile".into(), mp.clone());
                }
                if !mfacts.is_empty() {
                    media_facts.insert(key.clone(), Value::Object(mfacts));
                }
                models.insert(key, row.clone());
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

        let mut wire_mappings = BTreeMap::new();
        if let Some(wm) = obj.get("wire_mappings").and_then(as_plain_object) {
            for (wire, target) in wm {
                if let Some(tobj) = as_plain_object(target) {
                    let cid = py_text_or_empty(tobj.get("creator_id"));
                    let mid = py_text_or_empty(tobj.get("model_id"));
                    let pid = tobj
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if !cid.is_empty() && !mid.is_empty() {
                        wire_mappings.insert(wire.trim().to_ascii_lowercase(), (cid, mid, pid));
                    }
                }
            }
        }

        let mut deprecated_aliases = BTreeMap::new();
        if let Some(aliases) = obj.get("deprecated_aliases").and_then(as_plain_object) {
            for (alias, target) in aliases {
                if let Some(tobj) = as_plain_object(target) {
                    let cid = py_text_or_empty(tobj.get("creator_id"));
                    let mid = py_text_or_empty(tobj.get("model_id"));
                    if !cid.is_empty() && !mid.is_empty() {
                        deprecated_aliases.insert(alias.trim().to_ascii_lowercase(), (cid, mid));
                    }
                }
            }
        }

        let pricing_rows = obj
            .get("pricing_tables")
            .and_then(as_plain_object)
            .and_then(|pt| pt.get("model_pricing"))
            .and_then(as_plain_object)
            .cloned()
            .unwrap_or_default();

        // Provider onboarding templates: prefer rich `provider_templates` rows,
        // falling back to `providers` entries that carry a `base_url` or
        // `offering_recipes` when `provider_templates` is absent.
        let mut provider_templates = BTreeMap::new();
        if let Some(arr) = obj.get("provider_templates").and_then(Value::as_array) {
            for row in arr {
                let Some(tobj) = as_plain_object(row) else {
                    continue;
                };
                let key = py_text_or_empty(tobj.get("key"));
                let name = py_text_or_empty(tobj.get("name"));
                if key.is_empty() || name.is_empty() {
                    continue;
                }
                if !item_compatible_with_app(tobj, current_app_version)
                    || !is_supported_template_protocol(tobj.get("protocol").and_then(Value::as_str))
                {
                    skipped_incompatible_items += 1;
                    continue;
                }
                let mut clean = tobj.clone();
                clean.remove("min_app_version");
                provider_templates.insert(key, Value::Object(clean));
            }
        }
        if let Some(arr) = obj.get("providers").and_then(Value::as_array) {
            for row in arr {
                let Some(pobj) = as_plain_object(row) else {
                    continue;
                };
                let key = py_text_or_empty(pobj.get("provider_id"));
                let name = py_text_or_empty(pobj.get("name"));
                if key.is_empty() || name.is_empty() || provider_templates.contains_key(&key) {
                    continue;
                }
                let has_useful_template_data = pobj
                    .get("base_url")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                    || pobj
                        .get("offering_recipes")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                if !has_useful_template_data {
                    continue;
                }
                if !item_compatible_with_app(pobj, current_app_version)
                    || !is_supported_template_protocol(pobj.get("protocol").and_then(Value::as_str))
                {
                    skipped_incompatible_items += 1;
                    continue;
                }
                let mut tpl = Map::new();
                tpl.insert("key".into(), Value::String(key.clone()));
                tpl.insert("name".into(), Value::String(name));
                for field in ["brand", "website", "base_url", "protocol"] {
                    if let Some(v) = pobj.get(field) {
                        tpl.insert(field.into(), v.clone());
                    }
                }
                if let Some(recipes) = pobj.get("offering_recipes") {
                    tpl.insert("offering_recipes".into(), recipes.clone());
                }
                tpl.insert("catalog_mode".into(), Value::String("curated".into()));
                provider_templates.insert(key, Value::Object(tpl));
            }
        }

        let mut retired_template_keys = BTreeSet::new();
        if let Some(arr) = obj.get("retired_template_keys").and_then(Value::as_array) {
            for item in arr {
                if let Some(k) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    retired_template_keys.insert(k.to_owned());
                }
            }
        }

        let mut mcp_catalog = BTreeMap::new();
        if let Some(arr) = obj.get("mcp_catalog").and_then(Value::as_array) {
            for row in arr {
                let Some(eobj) = as_plain_object(row) else {
                    continue;
                };
                let id = py_text_or_empty(eobj.get("id"));
                if id.is_empty() {
                    continue;
                }
                if !item_compatible_with_app(eobj, current_app_version) {
                    skipped_incompatible_items += 1;
                    continue;
                }
                let mut clean = eobj.clone();
                clean.remove("min_app_version");
                mcp_catalog.insert(id, Value::Object(clean));
            }
        }

        let mut retired_mcp_ids = BTreeSet::new();
        if let Some(arr) = obj.get("retired_mcp_ids").and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    retired_mcp_ids.insert(id.to_owned());
                }
            }
        }

        let mut skills_catalog = BTreeMap::new();
        if let Some(arr) = obj.get("skills_catalog").and_then(Value::as_array) {
            for row in arr {
                let Some(eobj) = as_plain_object(row) else {
                    continue;
                };
                let id = py_text_or_empty(eobj.get("id"));
                if id.is_empty() {
                    continue;
                }
                if !item_compatible_with_app(eobj, current_app_version) {
                    skipped_incompatible_items += 1;
                    continue;
                }
                let mut clean = eobj.clone();
                clean.remove("min_app_version");
                skills_catalog.insert(id, Value::Object(clean));
            }
        }

        let mut retired_skill_ids = BTreeSet::new();
        if let Some(arr) = obj.get("retired_skill_ids").and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    retired_skill_ids.insert(id.to_owned());
                }
            }
        }

        Ok(Self {
            catalog_version: catalog_version.to_owned(),
            published_at: published_at.to_owned(),
            verified_key_id: verified_key_id.to_owned(),
            creators,
            models,
            models_by_lower,
            inference_defaults,
            release_dates,
            context_windows,
            media_facts,
            wire_mappings,
            deprecated_aliases,
            pricing_rows,
            provider_templates,
            retired_template_keys,
            mcp_catalog,
            retired_mcp_ids,
            skills_catalog,
            retired_skill_ids,
            skipped_incompatible_items,
        })
    }

    /// Resolve a wire or pending model id via explicit `wire_mappings` or
    /// `deprecated_aliases` in the active cloud catalog overlay.
    pub fn resolve_mapped_identity(
        &self,
        raw_id: &str,
        provider_id: Option<&str>,
    ) -> Option<(String, String)> {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let candidates = [
            lower.clone(),
            strip_routing_decoration(trimmed).to_ascii_lowercase(),
            strip_channel_tier_suffix(&strip_routing_decoration(trimmed)).to_ascii_lowercase(),
        ];
        for cand in candidates {
            if let Some((cid, mid, scoped_pid)) = self.wire_mappings.get(&cand) {
                if scoped_pid.is_none()
                    || provider_id.is_some_and(|p| scoped_pid.as_deref() == Some(p))
                {
                    return Some((cid.clone(), mid.clone()));
                }
            }
            if let Some((cid, mid)) = self.deprecated_aliases.get(&cand) {
                return Some((cid.clone(), mid.clone()));
            }
        }
        None
    }

    pub fn lookup_model(&self, creator_id: &str, model_id: &str) -> Option<&Value> {
        if let Some(exact) = self
            .models
            .get(&(creator_id.to_owned(), model_id.to_owned()))
        {
            return Some(exact);
        }
        let lower = model_id.trim().to_ascii_lowercase();
        let matches = self.models_by_lower.get(&lower)?;
        if matches.len() == 1 {
            return self.models.get(&matches[0]);
        }
        matches
            .iter()
            .find(|(c, _)| c == creator_id)
            .and_then(|k| self.models.get(k))
    }

    pub fn merged_defaults(&self, base: &ModelDefaultsTable) -> ModelDefaultsTable {
        let mut exact = base.exact.clone();
        for (k, v) in &self.inference_defaults.exact {
            exact.insert(k.clone(), v.clone());
        }
        let mut spelling: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for key in exact.keys() {
            spelling
                .entry(spelling_identity(&key.0, &key.1))
                .or_default()
                .push(key.clone());
        }
        ModelDefaultsTable { exact, spelling }
    }

    pub fn merged_media_facts(
        &self,
        base: &BTreeMap<(String, String), Value>,
    ) -> BTreeMap<(String, String), Value> {
        let mut out = base.clone();
        for (k, v) in &self.media_facts {
            out.insert(k.clone(), v.clone());
        }
        out
    }
}

/// Atomically install a verified cloud catalog overlay into process memory.
pub fn install_catalog_overlay(
    bundle: &Value,
    catalog_version: &str,
    published_at: &str,
    verified_key_id: &str,
) -> Result<Arc<CatalogOverlay>, RoutingError> {
    install_catalog_overlay_for_app(
        bundle,
        catalog_version,
        published_at,
        verified_key_id,
        Some(COMPILED_APP_VERSION.trim()),
    )
}

/// Atomically install a verified cloud catalog overlay filtered against an
/// explicit application semver string.
pub fn install_catalog_overlay_for_app(
    bundle: &Value,
    catalog_version: &str,
    published_at: &str,
    verified_key_id: &str,
    current_app_version: Option<&str>,
) -> Result<Arc<CatalogOverlay>, RoutingError> {
    let overlay = Arc::new(CatalogOverlay::from_verified_bundle_for_app(
        bundle,
        catalog_version,
        published_at,
        verified_key_id,
        current_app_version,
    )?);
    *overlay_lock().write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&overlay));
    set_overlay_skipped_stale(false);
    Ok(overlay)
}

/// Merge compiled-in `provider_templates_static.json` (`{"items": [...]}`) with
/// an active verified `CatalogOverlay`, replacing matching keys, appending new
/// templates, and omitting `retired_template_keys`. When a bundle carries a
/// minimal `providers[]` entry (lacking `category` or `balance_url`), preserve
/// richer compiled-in fields from the base template while overlaying updated
/// `base_url`, `name`, `protocol`, and `offering_recipes`.
pub fn merge_provider_templates_with_overlay(
    base_doc: &Value,
    overlay: Option<&CatalogOverlay>,
) -> Value {
    let Some(ov) = overlay else {
        return base_doc.clone();
    };
    if ov.provider_templates.is_empty() && ov.retired_template_keys.is_empty() {
        return base_doc.clone();
    }
    let mut out = base_doc.as_object().cloned().unwrap_or_default();
    let base_items = out
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut merged_items: Vec<Value> =
        Vec::with_capacity(base_items.len() + ov.provider_templates.len());
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();

    for item in base_items {
        let Some(key) = item
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            merged_items.push(item);
            continue;
        };
        if ov.retired_template_keys.contains(&key) {
            seen_keys.insert(key);
            continue;
        }
        seen_keys.insert(key.clone());
        if let Some(ov_item) = ov.provider_templates.get(&key) {
            if let (Some(base_obj), Some(ov_obj)) = (item.as_object(), ov_item.as_object()) {
                let mut combined = base_obj.clone();
                for (k, v) in ov_obj {
                    combined.insert(k.clone(), v.clone());
                }
                merged_items.push(Value::Object(combined));
            } else {
                merged_items.push(ov_item.clone());
            }
        } else {
            merged_items.push(item);
        }
    }

    for (key, ov_item) in &ov.provider_templates {
        if seen_keys.contains(key) || ov.retired_template_keys.contains(key) {
            continue;
        }
        merged_items.push(ov_item.clone());
    }
    out.insert("items".into(), Value::Array(merged_items));
    Value::Object(out)
}

/// Merge compiled-in `mcp_catalog.json` (`{"catalog": [...]}`) with an active
/// verified `CatalogOverlay` by `id`.
pub fn merge_mcp_catalog_with_overlay(base_doc: &Value, overlay: Option<&CatalogOverlay>) -> Value {
    let Some(ov) = overlay else {
        return base_doc.clone();
    };
    if ov.mcp_catalog.is_empty() && ov.retired_mcp_ids.is_empty() {
        return base_doc.clone();
    }
    let mut out = base_doc.as_object().cloned().unwrap_or_default();
    let base_entries = out
        .get("catalog")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut merged = Vec::with_capacity(base_entries.len() + ov.mcp_catalog.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for entry in base_entries {
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            merged.push(entry);
            continue;
        };
        if ov.retired_mcp_ids.contains(&id) {
            seen.insert(id);
            continue;
        }
        seen.insert(id.clone());
        if let Some(ov_entry) = ov.mcp_catalog.get(&id) {
            merged.push(ov_entry.clone());
        } else {
            merged.push(entry);
        }
    }
    for (id, ov_entry) in &ov.mcp_catalog {
        if seen.contains(id) || ov.retired_mcp_ids.contains(id) {
            continue;
        }
        merged.push(ov_entry.clone());
    }
    out.insert("catalog".into(), Value::Array(merged));
    Value::Object(out)
}

/// Merge compiled-in `skills_catalog.json` entries with an active verified
/// `CatalogOverlay` by `id`.
pub fn merge_skills_catalog_with_overlay(
    base_items: &[Value],
    overlay: Option<&CatalogOverlay>,
) -> Vec<Value> {
    let Some(ov) = overlay else {
        return base_items.to_vec();
    };
    if ov.skills_catalog.is_empty() && ov.retired_skill_ids.is_empty() {
        return base_items.to_vec();
    }
    let mut merged = Vec::with_capacity(base_items.len() + ov.skills_catalog.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for entry in base_items {
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            merged.push(entry.clone());
            continue;
        };
        if ov.retired_skill_ids.contains(&id) {
            seen.insert(id);
            continue;
        }
        seen.insert(id.clone());
        if let Some(ov_entry) = ov.skills_catalog.get(&id) {
            merged.push(ov_entry.clone());
        } else {
            merged.push(entry.clone());
        }
    }
    for (id, ov_entry) in &ov.skills_catalog {
        if seen.contains(id) || ov.retired_skill_ids.contains(id) {
            continue;
        }
        merged.push(ov_entry.clone());
    }
    merged
}

fn prepare_model_row_for_v2(raw: &Value, overlay_ready: bool) -> Option<Value> {
    let mut obj = as_plain_object(raw)?.clone();
    // Strip read-only fields that domain.normalize_document forbids or regenerates.
    obj.remove("release_date");
    obj.insert(
        "metadata_provenance".into(),
        Value::String("official_catalog".into()),
    );
    if overlay_ready {
        obj.insert("registration_state".into(), Value::String("ready".into()));
        obj.insert("registration_issues".into(), Value::Array(Vec::new()));
    } else {
        obj.insert(
            "registration_state".into(),
            Value::String("pending_metadata".into()),
        );
    }
    Some(Value::Object(obj))
}

/// Idempotently reconcile an owner's `tofu.model-routing/v2` document against a
/// verified `CatalogOverlay`:
/// 1. Adds absent official creators & models from `overlay` (supply evidence
///    only; never creates unauthorized offerings or credential grants).
/// 2. Upgrades existing `pending_metadata` / `pending_validation` models whose
///    official facts are now complete in `overlay` to `ready`, preserving every
///    owner switch, credential, priority, and explicit `disabled` state.
/// 3. Re-runs `reconcile_catalog_identities` so `pending_identity` Offerings
///    matching newly available official models automatically bind to `confirmed`.
pub fn reconcile_document_with_catalog_overlay(
    document: &mut Value,
    overlay: &CatalogOverlay,
    base_defaults: &ModelDefaultsTable,
    official_pricing_rows: &Map<String, Value>,
    base_media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Result<CatalogReconcileStats, RoutingError> {
    let Some(_) = document.as_object() else {
        return Ok(CatalogReconcileStats::default());
    };
    let merged_defaults = overlay.merged_defaults(base_defaults);
    let merged_media = overlay.merged_media_facts(base_media_facts);

    let mut merged_pricing = official_pricing_rows.clone();
    for (k, v) in &overlay.pricing_rows {
        merged_pricing.insert(k.clone(), v.clone());
    }
    let pricing_ids: BTreeSet<String> = merged_pricing.keys().cloned().collect();

    let mut stats = CatalogReconcileStats::default();

    // Step 1: Collect absent creators & complete official models to merge in.
    let existing_model_keys: BTreeSet<(String, String)> = document
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .map(|m| {
                    (
                        py_text_or_empty(m.get("creator_id")),
                        py_text_or_empty(m.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let mut incoming_creators: Vec<Value> = overlay.creators.values().cloned().collect();
    let mut incoming_models: Vec<Value> = Vec::new();
    for (key, raw_model) in &overlay.models {
        if existing_model_keys.contains(key) {
            continue;
        }
        // Assess completeness against official catalog facts before adding.
        let probe_doc = json!({
            "models": [raw_model],
        });
        let projected = project_normalized_document(
            probe_doc,
            &overlay.release_dates,
            &merged_pricing,
            &merged_media,
        );
        let proj_model = projected
            .get("models")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .unwrap_or(raw_model);
        let missing = registration_missing_fields(
            proj_model,
            &merged_defaults,
            &pricing_ids,
            &merged_media,
            registered_dialects,
        );
        if let Some(prepared) = prepare_model_row_for_v2(raw_model, missing.is_empty()) {
            if !overlay.creators.contains_key(&key.0) {
                incoming_creators.push(json!({
                    "creator_id": key.0,
                    "name": key.0,
                }));
            }
            incoming_models.push(prepared);
        }
    }

    if !incoming_models.is_empty() {
        let before_count = document
            .get("models")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        merge_missing_catalog_entities(
            document,
            &json!({
                "creators": incoming_creators,
                "models": incoming_models,
            }),
        )?;
        let after_count = document
            .get("models")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if after_count > before_count {
            stats.added_models = after_count - before_count;
            stats.changed = true;
        }
    }

    // Step 2: Upgrade existing `pending_metadata` / `pending_validation` models
    // using newly available verified overlay facts AND repair capability /
    // placeholder-context / placeholder-rank drift on already-`ready` models
    // (never touching `disabled` models or clobbering real owner overrides).
    let info_state = crate::model_info::ModelInfoState::default();
    if let Some(models_arr) = document.get_mut("models").and_then(Value::as_array_mut) {
        for model in models_arr.iter_mut() {
            let Some(mobj) = model.as_object_mut() else {
                continue;
            };
            let current_state = mobj
                .get("registration_state")
                .and_then(Value::as_str)
                .unwrap_or("ready")
                .to_owned();
            if current_state == "disabled" {
                continue;
            }
            let cid = py_text_or_empty(mobj.get("creator_id"));
            let mid = py_text_or_empty(mobj.get("model_id"));
            let ov_model_opt = overlay.lookup_model(&cid, &mid).and_then(as_plain_object);

            let mut touched = false;

            // 2a. Capability/reasoning consistency: confirmed/ready chat models whose
            //     inference_profile (or official defaults) marks reasoning as supported
            //     must consistently carry `"thinking"` in capabilities.
            let mut caps = caps_set(mobj.get("capabilities"));
            let kind = model_kind_for_model(&mid, &caps);
            if kind == "chat" {
                let model_reasoning_supported = mobj
                    .get("inference_profile")
                    .and_then(as_plain_object)
                    .and_then(|ip| ip.get("reasoning"))
                    .and_then(as_plain_object)
                    .and_then(|r| r.get("support"))
                    .and_then(Value::as_str)
                    == Some("supported");
                let default_reasoning_supported = merged_defaults
                    .resolve(&cid, &mid)
                    .and_then(|entry| as_plain_object(&entry.profile))
                    .and_then(|ip| ip.get("reasoning"))
                    .and_then(as_plain_object)
                    .and_then(|r| r.get("support"))
                    .and_then(Value::as_str)
                    == Some("supported");
                let explicit_unsupported = mobj
                    .get("inference_profile")
                    .and_then(as_plain_object)
                    .and_then(|ip| ip.get("reasoning"))
                    .and_then(as_plain_object)
                    .and_then(|r| r.get("support"))
                    .and_then(Value::as_str)
                    == Some("unsupported");
                if (model_reasoning_supported
                    || (default_reasoning_supported && !explicit_unsupported))
                    && caps.insert("thinking".to_owned())
                {
                    mobj.insert(
                        "capabilities".into(),
                        Value::Array(caps.iter().cloned().map(Value::String).collect()),
                    );
                    touched = true;
                }
            }

            // 2b. Repair placeholder context windows (0, 32768, 128000) using verified
            //     official overlay context or exact static `model_info` profile.
            let cur_ctx = mobj
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            if matches!(cur_ctx, 0 | UNKNOWN_CONTEXT_ADMISSION_BUDGET | 128_000) {
                let verified_ctx = ov_model_opt
                    .and_then(|ov| ov.get("context_window").and_then(as_exact_i64))
                    .or_else(|| {
                        crate::model_info::op_static_context_profile(
                            &info_state,
                            &json!({"model": mid}),
                        )
                        .ok()
                        .filter(|p| p.get("exact").and_then(Value::as_bool) == Some(true))
                        .and_then(|p| p.get("window").and_then(as_exact_i64))
                    });
                if let Some(ov_ctx) = verified_ctx {
                    if ov_ctx > cur_ctx {
                        mobj.insert("context_window".into(), Value::from(ov_ctx));
                        touched = true;
                    }
                }
            }

            // 2c. Backfill richer official overlay metadata (for both pending models
            //     and ready models that still hold bare placeholder `["text"]` / `0.5` rank).
            if let Some(ov_model) = ov_model_opt {
                let cur_rank = mobj.get("quality_rank").and_then(as_finite_f64);
                if cur_rank.is_some_and(|r| (r - 0.5).abs() < 1e-6) {
                    if let Some(ov_rank) = ov_model.get("quality_rank").and_then(as_finite_f64) {
                        if (ov_rank - 0.5).abs() >= 1e-6 {
                            mobj.insert("quality_rank".into(), json_f64(ov_rank));
                            touched = true;
                        }
                    }
                }
                if !mobj.contains_key("max_output_tokens") {
                    if let Some(mot) = ov_model.get("max_output_tokens").and_then(as_exact_i64) {
                        if mot > 0 {
                            mobj.insert("max_output_tokens".into(), Value::from(mot));
                            touched = true;
                        }
                    }
                }
                let is_bare_text_caps = {
                    let cur_caps = caps_set(mobj.get("capabilities"));
                    cur_caps.is_empty()
                        || (cur_caps.len() == 1 && cur_caps.contains("text"))
                        || (cur_caps.len() == 2
                            && cur_caps.contains("text")
                            && cur_caps.contains("thinking")
                            && current_state != "ready")
                };
                if is_bare_text_caps {
                    let ov_caps = caps_set(ov_model.get("capabilities"));
                    if ov_caps.len() > caps_set(mobj.get("capabilities")).len() {
                        let mut merged = ov_caps;
                        if caps_set(mobj.get("capabilities")).contains("thinking")
                            && model_kind_for_model(&mid, &merged) == "chat"
                        {
                            merged.insert("thinking".to_owned());
                        }
                        mobj.insert(
                            "capabilities".into(),
                            Value::Array(merged.into_iter().map(Value::String).collect()),
                        );
                        touched = true;
                    }
                }

                let prov_str = mobj
                    .get("metadata_provenance")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_owner_override = prov_str == "owner_override";
                let is_upstream_auto =
                    !is_owner_override && !prov_str.is_empty() && prov_str != "official_catalog";
                if !is_owner_override && (current_state != "ready" || is_upstream_auto) {
                    if !mobj.contains_key("registration_metadata") || is_upstream_auto {
                        if let Some(rm) = ov_model.get("registration_metadata") {
                            if mobj.get("registration_metadata") != Some(rm) {
                                mobj.insert("registration_metadata".into(), rm.clone());
                                touched = true;
                            }
                        }
                    }
                    if !mobj.contains_key("list_pricing") || is_upstream_auto {
                        if let Some(lp) = ov_model.get("list_pricing") {
                            if mobj.get("list_pricing") != Some(lp) {
                                mobj.insert("list_pricing".into(), lp.clone());
                                touched = true;
                            }
                        }
                    }
                    let ip_is_missing_or_upstream = !mobj.contains_key("inference_profile")
                        || mobj
                            .get("inference_profile")
                            .and_then(as_plain_object)
                            .is_some_and(|ip| {
                                ip.is_empty()
                                    || ip.get("source").and_then(Value::as_str)
                                        == Some("upstream_reported")
                            });
                    if ip_is_missing_or_upstream {
                        if let Some(ip) = ov_model.get("inference_profile") {
                            if mobj.get("inference_profile") != Some(ip) {
                                mobj.insert("inference_profile".into(), ip.clone());
                                touched = true;
                            }
                        }
                    }
                    if !mobj.contains_key("media_pricing") {
                        if let Some(mp) = ov_model.get("media_pricing") {
                            mobj.insert("media_pricing".into(), mp.clone());
                            touched = true;
                        }
                    }
                    if !mobj.contains_key("media_profile") {
                        if let Some(mp) = ov_model.get("media_profile") {
                            mobj.insert("media_profile".into(), mp.clone());
                            touched = true;
                        }
                    }
                    if current_state == "ready" && is_upstream_auto {
                        mobj.insert(
                            "metadata_provenance".into(),
                            Value::String("official_catalog".into()),
                        );
                        stats.upgraded_models += 1;
                        touched = true;
                    }
                }
            }

            if current_state == "ready" {
                if touched {
                    stats.changed = true;
                }
                continue;
            }

            if !touched && ov_model_opt.is_none() {
                continue;
            }

            // Re-evaluate readiness after backfilling.
            let probe_doc = json!({"models": [Value::Object(mobj.clone())]});
            let projected = project_normalized_document(
                probe_doc,
                &overlay.release_dates,
                &merged_pricing,
                &merged_media,
            );
            let proj_model = projected
                .get("models")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or_else(|| Value::Object(mobj.clone()));
            let missing = registration_missing_fields(
                &proj_model,
                &merged_defaults,
                &pricing_ids,
                &merged_media,
                registered_dialects,
            );
            if missing.is_empty() {
                mobj.insert("registration_state".into(), Value::String("ready".into()));
                mobj.insert("registration_issues".into(), Value::Array(Vec::new()));
                mobj.insert(
                    "metadata_provenance".into(),
                    Value::String("official_catalog".into()),
                );
                stats.upgraded_models += 1;
                stats.changed = true;
            } else if touched {
                mobj.insert(
                    "registration_issues".into(),
                    Value::Array(missing.into_iter().map(Value::String).collect()),
                );
                stats.changed = true;
            }
        }
    }

    // Step 3: Reconcile any `pending_identity` Offerings against the now-enriched
    // models table + overlay wire_mappings/deprecated_aliases.
    let confirmed = reconcile_catalog_identities(document, None)?;
    if confirmed > 0 {
        stats.confirmed_offerings = confirmed;
        stats.changed = true;
    }

    // Step 4: Repair confirmed Offerings whose placeholder capabilities (`["text"]`)
    // or placeholder context_window drifted behind their bound official Model
    // (without overriding explicit `catalog_capabilities` or `reasoning.support=unsupported`).
    let mut model_lookup: BTreeMap<(String, String), (BTreeSet<String>, i64, String, bool, bool)> =
        BTreeMap::new();
    if let Some(models_arr) = document.get("models").and_then(Value::as_array) {
        for m in models_arr.iter().filter_map(as_plain_object) {
            let cid = py_text_or_empty(m.get("creator_id"));
            let mid = py_text_or_empty(m.get("model_id"));
            if cid.is_empty() || mid.is_empty() {
                continue;
            }
            let mcaps = caps_set(m.get("capabilities"));
            let mctx = m
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(UNKNOWN_CONTEXT_ADMISSION_BUDGET);
            let mkind = m
                .get("model_kind")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| model_kind_for_model(&mid, &mcaps).to_owned());
            let is_ready = m.get("registration_state").and_then(Value::as_str) == Some("ready");
            let is_official = is_ready
                && m.get("metadata_provenance").and_then(Value::as_str) == Some("official_catalog");
            model_lookup.insert((cid, mid), (mcaps, mctx, mkind, is_ready, is_official));
        }
    }
    if let Some(offs_arr) = document.get_mut("offerings").and_then(Value::as_array_mut) {
        for off in offs_arr.iter_mut() {
            let Some(oobj) = off.as_object_mut() else {
                continue;
            };
            if oobj.get("identity_state").and_then(Value::as_str) != Some("confirmed") {
                continue;
            }
            if oobj.contains_key("catalog_capabilities") {
                continue;
            }
            let Some(mref) = oobj.get("model").and_then(as_plain_object) else {
                continue;
            };
            let cid = py_text_or_empty(mref.get("creator_id"));
            let mid = py_text_or_empty(mref.get("model_id"));
            let Some((model_caps, model_ctx, model_kind, model_ready, model_official)) =
                model_lookup.get(&(cid, mid))
            else {
                continue;
            };
            if *model_official {
                let off_ip_is_upstream = oobj
                    .get("inference_profile")
                    .and_then(as_plain_object)
                    .and_then(|ip| ip.get("source"))
                    .and_then(Value::as_str)
                    == Some("upstream_reported");
                if off_ip_is_upstream {
                    oobj.remove("inference_profile");
                    stats.changed = true;
                }
                if oobj
                    .get("metadata_provenance")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p != "official_catalog")
                {
                    oobj.insert(
                        "metadata_provenance".into(),
                        Value::String("official_catalog".into()),
                    );
                    stats.changed = true;
                }
            }
            let off_reasoning_disabled = oobj
                .get("inference_profile")
                .and_then(as_plain_object)
                .and_then(|ip| ip.get("reasoning"))
                .and_then(as_plain_object)
                .and_then(|r| r.get("support"))
                .and_then(Value::as_str)
                == Some("unsupported");

            let mut off_caps = caps_set(oobj.get("capabilities"));
            let original_caps = off_caps.clone();
            let is_bare_placeholder =
                off_caps.is_empty() || (off_caps.len() == 1 && off_caps.contains("text"));
            if is_bare_placeholder && !model_caps.is_empty() {
                if model_kind != "chat" {
                    off_caps = model_caps.clone();
                } else if model_caps.len() > 1 {
                    let mut next = model_caps.clone();
                    if off_reasoning_disabled {
                        next.remove("thinking");
                    }
                    off_caps = next;
                }
            } else if model_kind == "chat"
                && model_caps.contains("thinking")
                && !off_reasoning_disabled
                && off_caps.contains("text")
            {
                off_caps.insert("thinking".to_owned());
            }
            // Preserve any existing managed tier tags (`cheap`).
            for &tag in MANAGED_TIER_TAGS {
                if original_caps.contains(tag) {
                    off_caps.insert(tag.to_owned());
                }
            }
            if off_caps != original_caps && !off_caps.is_empty() {
                oobj.insert(
                    "capabilities".into(),
                    Value::Array(off_caps.into_iter().map(Value::String).collect()),
                );
                stats.changed = true;
            }

            let off_ctx = oobj
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            if *model_ready
                && matches!(off_ctx, 0 | UNKNOWN_CONTEXT_ADMISSION_BUDGET | 128_000)
                && *model_ctx > off_ctx
            {
                oobj.insert("context_window".into(), Value::from(*model_ctx));
                stats.changed = true;
            }
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_reconciles_pending_identity_and_pending_metadata_while_preserving_owner_switches() {
        let bundle = json!({
            "contract_version": "tofu.model-catalog-bundle/v1",
            "catalog_version": "2026.12.15.1",
            "published_at": "2026-12-15T06:00:00Z",
            "min_schema_version": 1,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"}
            ],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "display_name": "GPT-6.3 Astra",
                    "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                    "context_window": 1050000,
                    "max_output_tokens": 128000,
                    "quality_rank": 99.0,
                    "lifecycle": "stable",
                    "release_date": "2026-12-11",
                    "list_pricing": {
                        "input": 8.0,
                        "output": 40.0,
                        "cache_read": 0.4,
                        "cache_write": 10.0,
                        "currency": "USD",
                        "unit": "per_million_tokens"
                    },
                    "inference_profile": {
                        "source": "official",
                        "reasoning": {
                            "support": "supported",
                            "wire_format": "reasoning_effort",
                            "can_disable": false,
                            "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
                            "default_effort": "medium"
                        }
                    },
                    "registration_metadata": {
                        "release_date": "2026-12-11",
                        "checked_at": "2026-12-15",
                        "source_urls": ["https://developers.openai.com/api/docs/models/gpt-6.3-astra"]
                    }
                }
            ],
            "wire_mappings": {
                "openai/gpt-6.3-astra": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}
            }
        });
        let overlay = CatalogOverlay::from_verified_bundle(
            &bundle,
            "2026.12.15.1",
            "2026-12-15T06:00:00Z",
            "key1",
        )
        .expect("overlay");

        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 3,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "display_name": "My Custom Astra Label",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "quality_rank": 0.5,
                    "registration_state": "pending_metadata"
                }
            ],
            "providers": [
                {"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn-or", "provider_access_id": "pa-or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-or",
                    "provider_access_id": "pa-or",
                    "kind": "api_key",
                    "secret_reference": "mrs_1",
                    "key_hint": "sk-or-...",
                    "enabled": true,
                    "quota_policy": {},
                    "authorization": {"connection_ids": ["conn-or"], "models": []}
                }
            ],
            "offerings": [
                {
                    "offering_id": "off-astra",
                    "provider_access_id": "pa-or",
                    "identity_state": "pending_identity",
                    "pending_model_id": "openai/gpt-6.3-astra",
                    "enabled": false,
                    "priority": 42,
                    "capabilities": ["text"],
                    "context_window": 32768
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep-astra",
                    "offering_id": "off-astra",
                    "connection_id": "conn-or",
                    "wire_model_id": "openai/gpt-6.3-astra",
                    "identity_confidence": "pending",
                    "probe_status": "unprobed",
                    "priority": 0
                }
            ]
        });

        let mut dialects = BTreeSet::new();
        dialects.insert("reasoning_effort".to_owned());
        let stats = reconcile_document_with_catalog_overlay(
            &mut doc,
            &overlay,
            &ModelDefaultsTable::default(),
            &Map::new(),
            &BTreeMap::new(),
            &dialects,
        )
        .expect("reconcile");

        assert!(stats.changed);
        assert_eq!(stats.upgraded_models, 1);
        assert_eq!(stats.confirmed_offerings, 1);

        // Model upgraded to ready, owner custom display_name preserved!
        assert_eq!(doc["models"][0]["registration_state"], json!("ready"));
        assert_eq!(
            doc["models"][0]["display_name"],
            json!("My Custom Astra Label")
        );
        assert_eq!(doc["models"][0]["context_window"], json!(1_050_000));
        assert_eq!(
            doc["models"][0]["metadata_provenance"],
            json!("official_catalog")
        );

        // Offering upgraded to confirmed, owner `enabled: false` and `priority: 42` strictly preserved!
        assert_eq!(doc["offerings"][0]["identity_state"], json!("confirmed"));
        assert_eq!(doc["offerings"][0]["enabled"], json!(false));
        assert_eq!(doc["offerings"][0]["priority"], json!(42));
        assert_eq!(doc["offerings"][0]["context_window"], json!(1_050_000));
        assert_eq!(
            doc["offerings"][0]["model"],
            json!({"creator_id": "openai", "model_id": "gpt-6.3-astra"})
        );
        assert_eq!(doc["deployments"][0]["identity_confidence"], json!("high"));

        // Idempotent second run produces zero mutations.
        let stats2 = reconcile_document_with_catalog_overlay(
            &mut doc,
            &overlay,
            &ModelDefaultsTable::default(),
            &Map::new(),
            &BTreeMap::new(),
            &dialects,
        )
        .expect("reconcile 2");
        assert!(!stats2.changed);
        assert_eq!(stats2.upgraded_models, 0);
        assert_eq!(stats2.confirmed_offerings, 0);
    }

    #[test]
    fn overlay_filters_min_app_version_and_unknown_protocols_and_merges_templates_mcp_skills() {
        let bundle = json!({
            "contract_version": "tofu.model-catalog-bundle/v1",
            "catalog_version": "2026.12.24.1",
            "published_at": "2026-12-24T00:00:00Z",
            "min_schema_version": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "compat-model",
                    "display_name": "Compat Model",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "quality_rank": 80.0,
                    "min_app_version": "0.19.0"
                },
                {
                    "creator_id": "openai",
                    "model_id": "future-model",
                    "display_name": "Future Model",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "quality_rank": 99.0,
                    "min_app_version": "9.0.0"
                }
            ],
            "provider_templates": [
                {
                    "key": "openai",
                    "name": "OpenAI (Hot Updated)",
                    "base_url": "https://api.openai.com/v1",
                    "protocol": "responses",
                    "offering_recipes": [{"model_id": "compat-model", "capabilities": ["text"]}]
                },
                {
                    "key": "brand_new",
                    "name": "Brand New Cloud",
                    "brand": "generic",
                    "category": "official",
                    "base_url": "https://api.brandnew.example/v1",
                    "protocol": "openai",
                    "catalog_mode": "curated",
                    "offering_recipes": [{"model_id": "compat-model", "capabilities": ["text"]}]
                },
                {
                    "key": "future_proto",
                    "name": "Future Wire Vendor",
                    "base_url": "https://api.future.example/v1",
                    "protocol": "quantum_stream_v9",
                    "offering_recipes": [{"model_id": "compat-model", "capabilities": ["text"]}]
                },
                {
                    "key": "future_app",
                    "name": "Needs Newer Tofu",
                    "base_url": "https://api.newer.example/v1",
                    "protocol": "openai",
                    "min_app_version": "2.0.0",
                    "offering_recipes": [{"model_id": "compat-model", "capabilities": ["text"]}]
                }
            ],
            "retired_template_keys": ["legacy_dead"],
            "mcp_catalog": [
                {"id": "hot-mcp", "name": "Hot MCP", "min_app_version": "0.19.0"},
                {"id": "future-mcp", "name": "Future MCP", "min_app_version": "3.0.0"}
            ],
            "retired_mcp_ids": ["old-mcp"],
            "skills_catalog": [
                {"id": "hot-skill", "name": "Hot Skill"},
                {"id": "future-skill", "name": "Future Skill", "min_app_version": "3.0.0"}
            ],
            "retired_skill_ids": ["old-skill"]
        });

        let overlay = CatalogOverlay::from_verified_bundle_for_app(
            &bundle,
            "2026.12.24.1",
            "2026-12-24T00:00:00Z",
            "key1",
            Some("0.19.4"),
        )
        .expect("overlay");

        // Incompatible entries skipped safely without failing the bundle.
        assert!(overlay.lookup_model("openai", "compat-model").is_some());
        assert!(overlay.lookup_model("openai", "future-model").is_none());
        assert!(overlay.provider_templates.contains_key("openai"));
        assert!(overlay.provider_templates.contains_key("brand_new"));
        assert!(!overlay.provider_templates.contains_key("future_proto"));
        assert!(!overlay.provider_templates.contains_key("future_app"));
        assert!(overlay.mcp_catalog.contains_key("hot-mcp"));
        assert!(!overlay.mcp_catalog.contains_key("future-mcp"));
        assert!(overlay.skills_catalog.contains_key("hot-skill"));
        assert!(!overlay.skills_catalog.contains_key("future-skill"));
        assert_eq!(overlay.skipped_incompatible_items, 5);

        // Merging provider templates preserves base fields, applies override, adds new, drops retired.
        let base_templates = json!({
            "items": [
                {"key": "openai", "name": "OpenAI", "category": "official", "balance_url": "https://platform.openai.com/billing"},
                {"key": "legacy_dead", "name": "Legacy Dead", "category": "relay"}
            ]
        });
        let merged_tpls = merge_provider_templates_with_overlay(&base_templates, Some(&overlay));
        let items = merged_tpls["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        let openai = items.iter().find(|i| i["key"] == "openai").unwrap();
        assert_eq!(openai["name"], "OpenAI (Hot Updated)");
        assert_eq!(openai["category"], "official");
        assert_eq!(openai["balance_url"], "https://platform.openai.com/billing");
        assert!(items.iter().any(|i| i["key"] == "brand_new"));
        assert!(!items.iter().any(|i| i["key"] == "legacy_dead"));

        // Merging MCP & skills catalogs applies additions and retirements.
        let base_mcp = json!({"catalog": [{"id": "keep-mcp"}, {"id": "old-mcp"}]});
        let merged_mcp = merge_mcp_catalog_with_overlay(&base_mcp, Some(&overlay));
        let mcp_ids: Vec<&str> = merged_mcp["catalog"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["id"].as_str())
            .collect();
        assert_eq!(mcp_ids, vec!["keep-mcp", "hot-mcp"]);

        let base_skills = vec![json!({"id": "keep-skill"}), json!({"id": "old-skill"})];
        let merged_skills = merge_skills_catalog_with_overlay(&base_skills, Some(&overlay));
        let skill_ids: Vec<&str> = merged_skills
            .iter()
            .filter_map(|e| e["id"].as_str())
            .collect();
        assert_eq!(skill_ids, vec!["keep-skill", "hot-skill"]);
    }
}
