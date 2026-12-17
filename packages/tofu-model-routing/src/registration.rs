//! Model registration metadata validation, public read-boundary projection,
//! missing-fact assessment, and aggregate admission — ported from
//! `packages/tofu-model-routing/src` and `packages/tofu-model-routing/src`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{Map, Value};
use url::Url;

use crate::controls::verify_reasoning_compiles;
use crate::domain::normalize_document;
use crate::error::RoutingError;
use crate::inference::resolve_inference_profile;
use crate::json_util::{
    as_finite_f64, as_plain_object, canonical_json_string, is_valid_iso_date, json_f64,
    py_float_or_zero, py_text_or_empty, py_truthy,
};
use crate::model_defaults::ModelDefaultsTable;

pub const REGISTRATION_FACT_FIELDS: &[&str] = &[
    "release_date",
    "list_pricing",
    "inference_profile",
    "capabilities",
    "context_window",
    "media_pricing",
    "media_profile",
];

struct ModelKindSpec {
    id: &'static str,
    capabilities: &'static [&'static str],
    media_price_units: &'static [&'static str],
}

const MODEL_KINDS: &[ModelKindSpec] = &[
    ModelKindSpec {
        id: "chat",
        capabilities: &[],
        media_price_units: &[],
    },
    ModelKindSpec {
        id: "image_generation",
        capabilities: &["image_gen"],
        media_price_units: &["per_image"],
    },
    ModelKindSpec {
        id: "video_generation",
        capabilities: &["video_gen"],
        media_price_units: &["per_second", "per_request"],
    },
    ModelKindSpec {
        id: "audio_generation",
        capabilities: &["audio_gen"],
        media_price_units: &["per_second", "per_request"],
    },
    ModelKindSpec {
        id: "speech_synthesis",
        capabilities: &["tts"],
        media_price_units: &["per_million_characters", "per_second"],
    },
    ModelKindSpec {
        id: "speech_recognition",
        capabilities: &["transcription"],
        media_price_units: &["per_minute"],
    },
    ModelKindSpec {
        id: "embedding",
        capabilities: &["embedding"],
        media_price_units: &[],
    },
    ModelKindSpec {
        id: "reranking",
        capabilities: &["reranking"],
        media_price_units: &[],
    },
];

pub fn caps_set(val: Option<&Value>) -> BTreeSet<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub fn model_kind_for_caps(caps: &BTreeSet<String>) -> &'static str {
    for kind in MODEL_KINDS {
        if kind.capabilities.iter().any(|&c| caps.contains(c)) {
            return kind.id;
        }
    }
    "chat"
}

/// Canonical `model_kind` for a Model or Offering: checks explicit non-chat task
/// capabilities first, then falls back to the authoritative ID classifier
/// (`creator_identity::infer_model_kind_from_id`) so legacy rows tagged `["text"]`
/// for realtime/moderation/auxiliary/media endpoints still carry their exact kind.
pub fn model_kind_for_model(model_id: &str, caps: &BTreeSet<String>) -> &'static str {
    let by_caps = model_kind_for_caps(caps);
    if by_caps != "chat" {
        return by_caps;
    }
    crate::creator_identity::infer_model_kind_from_id(model_id)
}

pub fn is_media_kind(kind_id: &str) -> bool {
    MODEL_KINDS
        .iter()
        .find(|k| k.id == kind_id)
        .is_some_and(|k| !k.media_price_units.is_empty())
}

pub fn task_capabilities_for_kind(kind_id: &str) -> Option<&'static [&'static str]> {
    MODEL_KINDS
        .iter()
        .find(|k| k.id == kind_id)
        .map(|k| k.capabilities)
}

pub fn media_price_units_for_caps(caps: &BTreeSet<String>) -> Vec<String> {
    let mut units: BTreeSet<String> = BTreeSet::new();
    for kind in MODEL_KINDS {
        if kind.capabilities.iter().any(|&c| caps.contains(c)) {
            for &u in kind.media_price_units {
                units.insert(u.to_owned());
            }
        }
    }
    units.into_iter().collect()
}

pub fn media_pricing_unit_issues(pricing: Option<&Value>, caps: &BTreeSet<String>) -> Vec<String> {
    let Some(pobj) = pricing.and_then(as_plain_object) else {
        return Vec::new();
    };
    if pobj.is_empty() {
        return Vec::new();
    }
    let allowed: BTreeSet<String> = media_price_units_for_caps(caps).into_iter().collect();
    let mut stray: BTreeSet<String> = BTreeSet::new();
    if let Some(rates) = pobj.get("rates").and_then(Value::as_array) {
        for rate in rates {
            if let Some(u) = rate
                .as_object()
                .and_then(|r| r.get("unit"))
                .and_then(Value::as_str)
            {
                if !allowed.contains(u) {
                    stray.insert(u.to_owned());
                }
            }
        }
    }
    stray.into_iter().collect()
}

pub fn validate_registration_metadata(model: &Value) -> Result<(), RoutingError> {
    let Some(obj) = as_plain_object(model) else {
        return Ok(());
    };
    let Some(metadata_val) = obj.get("registration_metadata") else {
        return Ok(());
    };
    let err = || {
        RoutingError::routing(
            "registration_metadata requires a valid release date, checked date, and 1–8 HTTPS evidence URLs",
        )
        .with_field("registration_metadata")
    };
    let Some(metadata) = as_plain_object(metadata_val) else {
        return Err(err());
    };
    for required in ["release_date", "checked_at", "source_urls"] {
        if !metadata.contains_key(required) {
            return Err(err());
        }
    }
    for key in metadata.keys() {
        if !matches!(
            key.as_str(),
            "release_date" | "checked_at" | "source_urls" | "field_sources"
        ) {
            return Err(err());
        }
    }
    let Some(released) = metadata.get("release_date").and_then(Value::as_str) else {
        return Err(err());
    };
    let released_iso = if released.len() == 7 {
        format!("{released}-01")
    } else if released.len() == 10 {
        released.to_owned()
    } else {
        return Err(err());
    };
    if !is_valid_iso_date(&released_iso) {
        return Err(err());
    }
    let Some(checked_at) = metadata.get("checked_at").and_then(Value::as_str) else {
        return Err(err());
    };
    if checked_at.len() != 10 || !is_valid_iso_date(checked_at) {
        return Err(err());
    }
    let Some(urls_arr) = metadata.get("source_urls").and_then(Value::as_array) else {
        return Err(err());
    };
    if urls_arr.is_empty() || urls_arr.len() > 8 {
        return Err(err());
    }
    let mut urls_set: BTreeSet<&str> = BTreeSet::new();
    for url_val in urls_arr {
        let Some(url_str) = url_val.as_str() else {
            return Err(err());
        };
        if url_str.chars().count() > 2048 {
            return Err(err());
        }
        let Ok(parsed) = Url::parse(url_str) else {
            return Err(err());
        };
        if parsed.scheme() != "https"
            || parsed.host_str().is_none_or(str::is_empty)
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(err());
        }
        if !urls_set.insert(url_str) {
            return Err(err());
        }
    }
    if let Some(sources_val) = metadata.get("field_sources") {
        let Some(sources) = as_plain_object(sources_val) else {
            return Err(err());
        };
        for (k, v) in sources {
            if !REGISTRATION_FACT_FIELDS.contains(&k.as_str()) {
                return Err(err());
            }
            let Some(arr) = v.as_array() else {
                return Err(err());
            };
            if arr.is_empty() || arr.len() > 8 {
                return Err(err());
            }
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(err());
                };
                if !urls_set.contains(s) {
                    return Err(err());
                }
            }
        }
    }
    Ok(())
}

pub fn valid_price(price: Option<&Value>) -> bool {
    let Some(obj) = price.and_then(as_plain_object) else {
        return false;
    };
    if !matches!(
        obj.get("currency").and_then(Value::as_str),
        Some("USD" | "CNY")
    ) {
        return false;
    }
    if obj.get("unit").and_then(Value::as_str) != Some("per_million_tokens") {
        return false;
    }
    let mut keys = vec!["input", "output"];
    for extra in ["cache_read", "cache_write"] {
        if obj.contains_key(extra) {
            keys.push(extra);
        }
    }
    keys.into_iter()
        .all(|k| obj.get(k).and_then(as_finite_f64).is_some_and(|n| n >= 0.0))
}

pub fn model_registration_ready(model: &Value) -> bool {
    let Some(obj) = as_plain_object(model) else {
        return true;
    };
    match obj.get("registration_state") {
        None => true,
        Some(v) => v.as_str() == Some("ready"),
    }
}

/// Decouples catalog metadata completeness from route callability:
/// `ready`, `pending_metadata`, `pending_validation`, and legacy unmarked
/// models are all callable; only an explicit `disabled` state blocks routing.
pub fn model_registration_callable(model: &Value) -> bool {
    let Some(obj) = as_plain_object(model) else {
        return true;
    };
    obj.get("registration_state").and_then(Value::as_str) != Some("disabled")
}

fn positive_list_pricing(pricing: Option<&Value>) -> bool {
    let Some(obj) = pricing.and_then(as_plain_object) else {
        return false;
    };
    for field in ["input", "output"] {
        if let Ok(v) = py_float_or_zero(obj.get(field)) {
            if v > 0.0 {
                return true;
            }
        }
    }
    false
}

fn build_official_pricing(row: Option<&Value>) -> Option<Value> {
    let obj = row.and_then(as_plain_object)?;
    let input_price = py_float_or_zero(obj.get("input")).ok()?;
    let output_price = py_float_or_zero(obj.get("output")).ok()?;
    if input_price <= 0.0 && output_price <= 0.0 {
        return None;
    }
    let mut pricing = Map::new();
    pricing.insert("input".into(), json_f64(input_price));
    pricing.insert("output".into(), json_f64(output_price));
    pricing.insert("currency".into(), Value::String("USD".to_owned()));
    pricing.insert(
        "unit".into(),
        Value::String("per_million_tokens".to_owned()),
    );
    let cache_read_mul = py_float_or_zero(obj.get("cacheReadMul")).unwrap_or(0.0);
    if input_price > 0.0 && cache_read_mul > 0.0 {
        let rounded = (input_price * cache_read_mul * 1_000_000.0).round() / 1_000_000.0;
        pricing.insert("cache_read".into(), json_f64(rounded));
    }
    Some(Value::Object(pricing))
}

fn lookup_pricing_row_case_insensitive<'a>(
    rows: &'a Map<String, Value>,
    rows_lower: &mut Option<HashMap<String, &'a Value>>,
    model_id: &str,
) -> Option<&'a Value> {
    if let Some(exact) = rows.get(model_id) {
        return Some(exact);
    }
    let lower_index = rows_lower.get_or_insert_with(|| {
        let mut index = HashMap::with_capacity(rows.len());
        for (k, v) in rows {
            index.entry(k.to_ascii_lowercase()).or_insert(v);
        }
        index
    });
    let lower = model_id.to_ascii_lowercase();
    if let Some(found) = lower_index.get(&lower).copied() {
        return Some(found);
    }
    // Fold ISO `-YYYY-MM-DD`, `-YYYYMMDD`, or `-MMDD` dated snapshot suffix for pricing lookup.
    let bytes = model_id.as_bytes();
    let folded = if bytes.len() > 11
        && bytes[bytes.len() - 11] == b'-'
        && bytes[bytes.len() - 6] == b'-'
        && bytes[bytes.len() - 3] == b'-'
        && bytes[bytes.len() - 10..bytes.len() - 6]
            .iter()
            .all(u8::is_ascii_digit)
        && bytes[bytes.len() - 5..bytes.len() - 3]
            .iter()
            .all(u8::is_ascii_digit)
        && bytes[bytes.len() - 2..].iter().all(u8::is_ascii_digit)
    {
        &model_id[..bytes.len() - 11]
    } else if let Some((prefix, suffix)) = model_id.rsplit_once('-') {
        if (suffix.len() == 4 || suffix.len() == 8) && suffix.bytes().all(|b| b.is_ascii_digit()) {
            prefix
        } else {
            model_id
        }
    } else {
        model_id
    };
    if folded != model_id {
        if let Some(exact) = rows.get(folded) {
            return Some(exact);
        }
        let lower_folded = folded.to_ascii_lowercase();
        if let Some(found) = lower_index.get(&lower_folded).copied() {
            return Some(found);
        }
    }
    None
}

/// Pre-lowercase pricing model identifiers once so batch callers avoid O(N·M)
/// case-folding scans across every model.
pub fn lowercased_pricing_model_ids(pricing_model_ids: &BTreeSet<String>) -> HashSet<String> {
    let mut lower = HashSet::with_capacity(pricing_model_ids.len());
    for id in pricing_model_ids {
        lower.insert(id.to_ascii_lowercase());
    }
    lower
}

fn pricing_ids_contains_case_insensitive(
    pricing_model_ids_lower: &HashSet<String>,
    model_id: &str,
) -> bool {
    if model_id.bytes().all(|b| !b.is_ascii_uppercase()) {
        pricing_model_ids_lower.contains(model_id)
    } else {
        pricing_model_ids_lower.contains(&model_id.to_ascii_lowercase())
    }
}

/// Apply read-boundary projections to an already-normalized document.
pub fn project_normalized_document(
    mut projected: Value,
    release_dates: &Map<String, Value>,
    official_pricing_rows: &Map<String, Value>,
    media_facts: &BTreeMap<(String, String), Value>,
) -> Value {
    let Some(doc) = projected.as_object_mut() else {
        return projected;
    };
    let overlay = crate::catalog_overlay::active_catalog_overlay();
    doc.remove("subscription_accounts");
    doc.remove("subscription_tiers");
    let mut ready_model_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut model_kinds: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut pricing_rows_lower: Option<HashMap<String, &Value>> = None;
    if let Some(models) = doc.get_mut("models").and_then(Value::as_array_mut) {
        for model in models.iter_mut() {
            let Some(mobj) = model.as_object_mut() else {
                continue;
            };
            let creator_id = py_text_or_empty(mobj.get("creator_id"));
            let model_id = py_text_or_empty(mobj.get("model_id"));
            let reg_date = mobj
                .get("registration_metadata")
                .and_then(as_plain_object)
                .and_then(|rm| rm.get("release_date"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let date = reg_date
                .or_else(|| {
                    release_dates
                        .get(&model_id)
                        .or_else(|| release_dates.get(&model_id.to_ascii_lowercase()))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    overlay.as_ref().and_then(|ov| {
                        ov.release_dates
                            .get(&model_id)
                            .or_else(|| ov.release_dates.get(&model_id.to_ascii_lowercase()))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                });
            if let Some(d) = date {
                mobj.insert("release_date".into(), Value::String(d));
            }
            if !positive_list_pricing(mobj.get("list_pricing")) {
                if let Some(official) = build_official_pricing(lookup_pricing_row_case_insensitive(
                    official_pricing_rows,
                    &mut pricing_rows_lower,
                    &model_id,
                )) {
                    mobj.insert("official_pricing".into(), official);
                }
            }
            let is_ready = model_registration_ready(&Value::Object(mobj.clone()));
            if is_ready {
                ready_model_keys.insert((creator_id.clone(), model_id.clone()));
            }
            if !mobj.contains_key("metadata_provenance") {
                let prov = if is_ready {
                    "official_catalog"
                } else {
                    "unverified"
                };
                mobj.insert("metadata_provenance".into(), Value::String(prov.to_owned()));
            }
            let caps = caps_set(mobj.get("capabilities"));
            let kind_str = mobj
                .get("model_kind")
                .and_then(Value::as_str)
                .filter(|s| crate::creator_identity::VALID_MODEL_KINDS.contains(s))
                .map(str::to_owned)
                .unwrap_or_else(|| model_kind_for_model(&model_id, &caps).to_owned());
            mobj.insert("model_kind".into(), Value::String(kind_str.clone()));
            model_kinds.insert((creator_id.clone(), model_id.clone()), kind_str);
            if !is_media_kind(model_kind_for_caps(&caps)) {
                continue;
            }
            let Some(media) = media_facts
                .get(&(creator_id, model_id))
                .and_then(as_plain_object)
            else {
                continue;
            };
            if let Some(pricing) = media.get("media_pricing").filter(|v| !v.is_null()) {
                if !mobj.contains_key("media_pricing")
                    && media_pricing_unit_issues(Some(pricing), &caps).is_empty()
                {
                    mobj.insert("official_media_pricing".into(), pricing.clone());
                }
            }
            if !mobj.contains_key("media_profile") {
                if let Some(mp) = media.get("media_profile") {
                    mobj.insert("official_media_profile".into(), mp.clone());
                }
            }
        }
    }

    // Build access metadata maps for read-only service_tier / model_kind projection.
    let mut access_provider_id: BTreeMap<String, String> = BTreeMap::new();
    if let Some(accesses) = doc.get("provider_accesses").and_then(Value::as_array) {
        for acc in accesses.iter().filter_map(as_plain_object) {
            let aid = py_text_or_empty(acc.get("provider_access_id"));
            let pid = py_text_or_empty(acc.get("provider_id"));
            if !aid.is_empty() && !pid.is_empty() {
                access_provider_id.insert(aid, pid);
            }
        }
    }
    let mut access_protocol: BTreeMap<String, String> = BTreeMap::new();
    let mut conn_protocol: BTreeMap<String, String> = BTreeMap::new();
    if let Some(conns) = doc.get("connections").and_then(Value::as_array) {
        for conn in conns.iter().filter_map(as_plain_object) {
            let cid = py_text_or_empty(conn.get("connection_id"));
            let aid = py_text_or_empty(conn.get("provider_access_id"));
            let proto = py_text_or_empty(conn.get("protocol"));
            if !cid.is_empty() && !proto.is_empty() {
                conn_protocol.insert(cid, proto.clone());
            }
            if !aid.is_empty() && !proto.is_empty() {
                access_protocol.entry(aid).or_insert(proto);
            }
        }
    }
    let mut access_cred_kind: BTreeMap<String, String> = BTreeMap::new();
    if let Some(creds) = doc.get("credentials").and_then(Value::as_array) {
        for cred in creds.iter().filter_map(as_plain_object) {
            let aid = py_text_or_empty(cred.get("provider_access_id"));
            let kind = py_text_or_empty(cred.get("kind"));
            if !aid.is_empty() && !kind.is_empty() {
                access_cred_kind.entry(aid).or_insert(kind);
            }
        }
    }
    let mut wire_by_offering: BTreeMap<String, String> = BTreeMap::new();
    if let Some(deps) = doc.get("deployments").and_then(Value::as_array) {
        for dep in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(dep.get("offering_id"));
            let wire = py_text_or_empty(dep.get("wire_model_id"));
            if !oid.is_empty() && !wire.is_empty() {
                wire_by_offering.entry(oid).or_insert(wire);
            }
        }
    }

    // Stamp honest read-only provenance, model_kind, and service_tier on offerings.
    let mut offering_service_tier: BTreeMap<String, String> = BTreeMap::new();
    let mut offering_access_id: BTreeMap<String, String> = BTreeMap::new();
    if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        for offering in offerings.iter_mut() {
            let Some(oobj) = offering.as_object_mut() else {
                continue;
            };
            let oid = py_text_or_empty(oobj.get("offering_id"));
            let aid = py_text_or_empty(oobj.get("provider_access_id"));
            if !oid.is_empty() && !aid.is_empty() {
                offering_access_id.insert(oid.clone(), aid.clone());
            }
            let pid = access_provider_id
                .get(&aid)
                .map(String::as_str)
                .unwrap_or("");
            let proto = access_protocol.get(&aid).map(String::as_str);
            let cred_kind = access_cred_kind.get(&aid).map(String::as_str);

            if !oobj.contains_key("model_kind") {
                let off_caps = caps_set(oobj.get("capabilities"));
                let kind = oobj
                    .get("model")
                    .and_then(as_plain_object)
                    .and_then(|m| {
                        model_kinds.get(&(
                            py_text_or_empty(m.get("creator_id")),
                            py_text_or_empty(m.get("model_id")),
                        ))
                    })
                    .cloned()
                    .unwrap_or_else(|| {
                        let ref_id = oobj
                            .get("pending_model_id")
                            .and_then(Value::as_str)
                            .or_else(|| wire_by_offering.get(&oid).map(String::as_str))
                            .unwrap_or("");
                        model_kind_for_model(ref_id, &off_caps).to_owned()
                    });
                oobj.insert("model_kind".into(), Value::String(kind));
            }

            let tier = oobj
                .get("service_tier")
                .and_then(Value::as_str)
                .filter(|s| crate::creator_identity::VALID_SERVICE_TIERS.contains(s))
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let is_free = oobj.get("free_tier").and_then(Value::as_bool) == Some(true);
                    crate::creator_identity::infer_service_tier(pid, proto, cred_kind, is_free)
                        .to_owned()
                });
            oobj.insert("service_tier".into(), Value::String(tier.clone()));
            if !oid.is_empty() {
                offering_service_tier.insert(oid, tier);
            }

            if oobj.contains_key("metadata_provenance") {
                continue;
            }
            let bound_ready = oobj.get("identity_state").and_then(Value::as_str)
                == Some("confirmed")
                && oobj
                    .get("model")
                    .and_then(as_plain_object)
                    .is_some_and(|m| {
                        ready_model_keys.contains(&(
                            py_text_or_empty(m.get("creator_id")),
                            py_text_or_empty(m.get("model_id")),
                        ))
                    });
            let prov = if bound_ready {
                "official_catalog"
            } else {
                let has_real_ctx = oobj
                    .get("context_window")
                    .and_then(crate::json_util::as_exact_i64)
                    .is_some_and(|c| {
                        c > 0 && c != crate::offering::UNKNOWN_CONTEXT_ADMISSION_BUDGET
                    });
                let has_pricing = oobj.get("actual_pricing").is_some_and(|v| !v.is_null());
                let has_max_out = oobj
                    .get("max_output_tokens")
                    .and_then(crate::json_util::as_exact_i64)
                    .is_some_and(|v| v > 0);
                let has_reasoning = oobj
                    .get("inference_profile")
                    .and_then(as_plain_object)
                    .and_then(|ip| ip.get("reasoning"))
                    .and_then(as_plain_object)
                    .is_some_and(|r| !r.is_empty());
                if has_real_ctx || has_pricing || has_max_out || has_reasoning {
                    "upstream_reported"
                } else {
                    "unverified"
                }
            };
            oobj.insert("metadata_provenance".into(), Value::String(prov.to_owned()));
        }
    }

    // Stamp read-only service_tier on deployments without ever tainting paid routes.
    if let Some(deps) = doc.get_mut("deployments").and_then(Value::as_array_mut) {
        for dep in deps.iter_mut() {
            let Some(dobj) = dep.as_object_mut() else {
                continue;
            };
            if dobj.contains_key("service_tier") {
                continue;
            }
            let oid = py_text_or_empty(dobj.get("offering_id"));
            let cid = py_text_or_empty(dobj.get("connection_id"));
            let dep_free = dobj.get("free_tier").and_then(Value::as_bool);
            let tier = if dep_free == Some(true) {
                "free".to_owned()
            } else if dep_free == Some(false) {
                let aid = offering_access_id.get(&oid).cloned().unwrap_or_default();
                let pid = access_provider_id
                    .get(&aid)
                    .map(String::as_str)
                    .unwrap_or("");
                let proto = conn_protocol
                    .get(&cid)
                    .or_else(|| access_protocol.get(&aid))
                    .map(String::as_str);
                let cred_kind = access_cred_kind.get(&aid).map(String::as_str);
                crate::creator_identity::infer_service_tier(pid, proto, cred_kind, false).to_owned()
            } else if let Some(off_tier) = offering_service_tier.get(&oid) {
                off_tier.clone()
            } else {
                let aid = offering_access_id.get(&oid).cloned().unwrap_or_default();
                let pid = access_provider_id
                    .get(&aid)
                    .map(String::as_str)
                    .unwrap_or("");
                let proto = conn_protocol
                    .get(&cid)
                    .or_else(|| access_protocol.get(&aid))
                    .map(String::as_str);
                let cred_kind = access_cred_kind.get(&aid).map(String::as_str);
                crate::creator_identity::infer_service_tier(pid, proto, cred_kind, false).to_owned()
            };
            dobj.insert("service_tier".into(), Value::String(tier));
        }
    }
    projected
}

/// Full `domain.public_projection(document)`: normalize then project.
pub fn public_projection_document(
    document: &Value,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    release_dates: &Map<String, Value>,
    official_pricing_rows: &Map<String, Value>,
    media_facts: &BTreeMap<(String, String), Value>,
) -> Result<Value, RoutingError> {
    let normalized = normalize_document(document, None, defaults, extra_thinking_formats)?;
    Ok(project_normalized_document(
        normalized,
        release_dates,
        official_pricing_rows,
        media_facts,
    ))
}

/// Port of `registration.registration_missing_fields(model)`.
pub fn registration_missing_fields(
    model: &Value,
    defaults: &ModelDefaultsTable,
    pricing_model_ids: &BTreeSet<String>,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Vec<String> {
    let Some(mobj) = as_plain_object(model) else {
        return Vec::new();
    };
    let model_id = py_text_or_empty(mobj.get("model_id"));
    let has_pricing_id = pricing_model_ids.contains(&model_id)
        || pricing_model_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&model_id));
    registration_missing_fields_inner(
        mobj,
        defaults,
        has_pricing_id,
        media_facts,
        registered_dialects,
    )
}

/// Variant of [`registration_missing_fields`] using a pre-lowercased pricing
/// model-id set built via [`lowercased_pricing_model_ids`] for O(1) lookups.
pub fn registration_missing_fields_with_lower_pricing_ids(
    model: &Value,
    defaults: &ModelDefaultsTable,
    pricing_model_ids_lower: &HashSet<String>,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Vec<String> {
    let Some(mobj) = as_plain_object(model) else {
        return Vec::new();
    };
    let model_id = py_text_or_empty(mobj.get("model_id"));
    let has_pricing_id = pricing_ids_contains_case_insensitive(pricing_model_ids_lower, &model_id);
    registration_missing_fields_inner(
        mobj,
        defaults,
        has_pricing_id,
        media_facts,
        registered_dialects,
    )
}

fn registration_missing_fields_inner(
    mobj: &Map<String, Value>,
    defaults: &ModelDefaultsTable,
    has_pricing_id: bool,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Vec<String> {
    let mut missing = Vec::new();
    let creator_id = py_text_or_empty(mobj.get("creator_id"));
    let model_id = py_text_or_empty(mobj.get("model_id"));
    let exact_knowledge = defaults.resolve(&creator_id, &model_id).is_some()
        || has_pricing_id
        || media_facts.contains_key(&(creator_id.clone(), model_id.clone()));

    if !py_truthy(mobj.get("release_date"))
        || (!py_truthy(mobj.get("registration_metadata")) && !exact_knowledge)
    {
        missing.push("registration_metadata.release_date + checked_at + source_urls".to_owned());
    }

    let price = match mobj.get("list_pricing") {
        Some(v) if !v.is_null() => Some(v),
        _ => mobj.get("official_pricing"),
    };
    let caps = caps_set(mobj.get("capabilities"));
    let media_units = media_price_units_for_caps(&caps);
    let media_price = if py_truthy(mobj.get("media_pricing")) {
        mobj.get("media_pricing")
    } else {
        mobj.get("official_media_pricing")
    };
    let media_priced = !media_units.is_empty()
        && py_truthy(media_price)
        && media_pricing_unit_issues(media_price, &caps).is_empty();

    if !valid_price(price) && !has_pricing_id && !media_priced {
        if media_units.is_empty() {
            missing.push("list_pricing.input/output/currency/unit".to_owned());
        } else {
            missing.push(format!(
                "list_pricing.input/output/currency/unit or media_pricing ({})",
                media_units.join("/")
            ));
        }
    }

    let stray_units = media_pricing_unit_issues(mobj.get("media_pricing"), &caps);
    if !stray_units.is_empty() {
        missing.push(format!(
            "media_pricing units do not apply to this model kind: {}",
            stray_units.join(", ")
        ));
    }

    if !py_truthy(mobj.get("capabilities")) {
        missing.push("capabilities".to_owned());
    }

    let empty = Map::new();
    let reasoning = mobj
        .get("inference_profile")
        .and_then(as_plain_object)
        .and_then(|ip| ip.get("reasoning"))
        .and_then(as_plain_object)
        .unwrap_or(&empty);
    let support = reasoning.get("support").and_then(Value::as_str);
    match support {
        Some("supported") => {
            let wf = reasoning.get("wire_format").and_then(Value::as_str);
            if wf.is_none_or(|s| s.is_empty() || s == "none") {
                missing.push("inference_profile.reasoning.wire_format".to_owned());
            }
            if !reasoning.get("can_disable").is_some_and(Value::is_boolean) {
                missing.push("inference_profile.reasoning.can_disable".to_owned());
            }
            if reasoning.get("effort_knowledge").and_then(Value::as_str) != Some("undocumented") {
                if !reasoning.contains_key("supported_efforts") {
                    missing.push(
                        "inference_profile.reasoning.supported_efforts (use [] for no effort control)"
                            .to_owned(),
                    );
                } else if py_truthy(reasoning.get("supported_efforts"))
                    && !py_truthy(reasoning.get("default_effort"))
                {
                    missing.push("inference_profile.reasoning.default_effort".to_owned());
                }
            }
        }
        Some("unsupported") => {}
        _ => {
            // Reasoning dialects only exist for text-inference models.
            // A media-only model (no text/thinking capability) legitimately
            // carries no inference profile — template-seeded and listed
            // media models never stamp one. An absent profile on those is
            // not missing metadata; an explicitly invalid support still is.
            let media_only =
                !caps.is_empty() && !caps.contains("text") && !caps.contains("thinking");
            if support.is_some() || !media_only {
                missing.push("inference_profile.reasoning.support".to_owned());
            }
        }
    }
    if support == Some("unsupported") && caps.contains("thinking") {
        missing.push("capabilities.thinking contradicts unsupported reasoning".to_owned());
    }
    if support == Some("supported") && missing.is_empty() {
        let profile_val = mobj.get("inference_profile").unwrap_or(&Value::Null);
        if !verify_reasoning_compiles(profile_val, registered_dialects) {
            missing.push(
                "inference_profile.reasoning controls cannot compile to the declared wire format"
                    .to_owned(),
            );
        }
    }
    missing
}

/// Port of `registration.prepare_registration_document(document, previous=previous)`.
pub fn prepare_registration_document(
    document: &Value,
    previous: &Value,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    release_dates: &Map<String, Value>,
    official_pricing_rows: &Map<String, Value>,
    pricing_model_ids: &BTreeSet<String>,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Result<Value, RoutingError> {
    let mut candidate = normalize_document(document, None, defaults, extra_thinking_formats)?;
    let previous_normalized = normalize_document(previous, None, defaults, extra_thinking_formats)?;

    let mut prior: BTreeMap<(String, String), &Value> = BTreeMap::new();
    if let Some(arr) = previous_normalized.get("models").and_then(Value::as_array) {
        for m in arr {
            if let Some(obj) = as_plain_object(m) {
                prior.insert(
                    (
                        py_text_or_empty(obj.get("creator_id")),
                        py_text_or_empty(obj.get("model_id")),
                    ),
                    m,
                );
            }
        }
    }

    let public = project_normalized_document(
        candidate.clone(),
        release_dates,
        official_pricing_rows,
        media_facts,
    );
    let public_models = public
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let pricing_model_ids_lower = lowercased_pricing_model_ids(pricing_model_ids);
    if let Some(models) = candidate.get_mut("models").and_then(Value::as_array_mut) {
        for (index, (model, projected)) in models.iter_mut().zip(public_models.iter()).enumerate() {
            let Some(mobj) = model.as_object_mut() else {
                continue;
            };
            if let Some(lp) = mobj.get("list_pricing") {
                if !lp.is_null() && !valid_price(Some(lp)) {
                    return Err(RoutingError::routing(
                        "list_pricing must contain finite nonnegative input/output prices with currency and unit",
                    )
                    .with_field(format!("models[{index}].list_pricing")));
                }
            }
            let key = (
                py_text_or_empty(mobj.get("creator_id")),
                py_text_or_empty(mobj.get("model_id")),
            );
            let old = prior.get(&key).copied();
            if old.is_some_and(|o| o.as_object() == Some(mobj))
                && !mobj.contains_key("registration_state")
            {
                continue;
            }
            let missing = registration_missing_fields_with_lower_pricing_ids(
                projected,
                defaults,
                &pricing_model_ids_lower,
                media_facts,
                registered_dialects,
            );
            let requested = mobj.get("registration_state").and_then(Value::as_str);
            if requested == Some("disabled") {
                mobj.insert(
                    "registration_issues".into(),
                    Value::Array(missing.into_iter().map(Value::String).collect()),
                );
                continue;
            }
            if !missing.is_empty() && requested == Some("ready") {
                return Err(RoutingError::routing(format!(
                    "Cannot mark incomplete model {}/{} as ready: {}. Leave registration_state unset or pending_metadata to use it without verified official metadata.",
                    key.0,
                    key.1,
                    missing.join("; ")
                ))
                .with_kind("model_registration_incomplete")
                .with_field(format!("models[{index}]")));
            }
            let invalid_wire = missing.iter().any(|f| f.contains("cannot compile"));
            let next_state = if !missing.is_empty() {
                if invalid_wire {
                    "pending_validation"
                } else {
                    "pending_metadata"
                }
            } else {
                "ready"
            };
            mobj.insert(
                "registration_state".into(),
                Value::String(next_state.to_owned()),
            );
            mobj.insert(
                "registration_issues".into(),
                Value::Array(missing.into_iter().map(Value::String).collect()),
            );
        }
    }

    let public_after = project_normalized_document(
        candidate.clone(),
        release_dates,
        official_pricing_rows,
        media_facts,
    );
    let mut models_by_key: BTreeMap<(String, String), Value> = BTreeMap::new();
    if let Some(arr) = public_after.get("models").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                models_by_key.insert(
                    (
                        py_text_or_empty(obj.get("creator_id")),
                        py_text_or_empty(obj.get("model_id")),
                    ),
                    row.clone(),
                );
            }
        }
    }
    let mut offerings: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(arr) = candidate.get("offerings").and_then(Value::as_array) {
        for row in arr {
            if let Some(oid) = row.get("offering_id").and_then(Value::as_str) {
                offerings.insert(oid.to_owned(), row.clone());
            }
        }
    }
    let mut connections: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(arr) = candidate.get("connections").and_then(Value::as_array) {
        for row in arr {
            if let Some(cid) = row.get("connection_id").and_then(Value::as_str) {
                connections.insert(cid.to_owned(), row.clone());
            }
        }
    }
    let mut prior_deployments: BTreeMap<String, &Value> = BTreeMap::new();
    if let Some(arr) = previous_normalized
        .get("deployments")
        .and_then(Value::as_array)
    {
        for row in arr {
            if let Some(did) = row.get("deployment_id").and_then(Value::as_str) {
                prior_deployments.insert(did.to_owned(), row);
            }
        }
    }

    let mut profile_checks: BTreeMap<((String, String), String), Vec<String>> = BTreeMap::new();
    if let Some(deps) = candidate
        .get_mut("deployments")
        .and_then(Value::as_array_mut)
    {
        for deployment in deps.iter_mut() {
            let Some(dep_obj) = deployment.as_object_mut() else {
                continue;
            };
            let oid = py_text_or_empty(dep_obj.get("offering_id"));
            let cid = py_text_or_empty(dep_obj.get("connection_id"));
            let dep_id = py_text_or_empty(dep_obj.get("deployment_id"));
            dep_obj.remove("registration_issues");

            let Some(offering) = offerings.get(&oid) else {
                continue;
            };
            let model_key = offering.get("model").and_then(as_plain_object).map(|m| {
                (
                    py_text_or_empty(m.get("creator_id")),
                    py_text_or_empty(m.get("model_id")),
                )
            });
            let Some(mkey) = model_key else {
                continue;
            };
            let Some(model) = models_by_key.get(&mkey) else {
                continue;
            };
            if model.get("registration_state").and_then(Value::as_str) != Some("ready") {
                continue;
            }
            let dep_val = Value::Object(dep_obj.clone());
            let profile = Value::Object(resolve_inference_profile(
                Some(model),
                Some(offering),
                connections.get(&cid),
                Some(&dep_val),
            )?);
            let mut scoped_obj = model.as_object().cloned().unwrap_or_default();
            if profile
                .get("reasoning")
                .and_then(as_plain_object)
                .and_then(|r| r.get("support"))
                .and_then(Value::as_str)
                == Some("unsupported")
            {
                if let Some(caps) = scoped_obj
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .cloned()
                {
                    let filtered: Vec<Value> = caps
                        .into_iter()
                        .filter(|c| c.as_str() != Some("thinking"))
                        .collect();
                    scoped_obj.insert("capabilities".into(), Value::Array(filtered));
                }
            }
            scoped_obj.insert("inference_profile".into(), profile.clone());

            let profile_json = canonical_json_string(&profile);
            let cache_key = (mkey.clone(), profile_json);
            let issues = if let Some(cached) = profile_checks.get(&cache_key) {
                cached.clone()
            } else {
                let computed = registration_missing_fields(
                    &Value::Object(scoped_obj),
                    defaults,
                    pricing_model_ids,
                    media_facts,
                    registered_dialects,
                );
                if profile_checks.len() < 128 && cache_key.1.len() <= 16_384 {
                    profile_checks.insert(cache_key, computed.clone());
                }
                computed
            };
            if !issues.is_empty() {
                let _ = (&prior_deployments, &dep_id, &prior, &offering);
                dep_obj.insert(
                    "registration_issues".into(),
                    Value::Array(issues.into_iter().map(Value::String).collect()),
                );
            }
        }
    }

    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn media_units_and_stray_unit_detection() {
        let img_caps: BTreeSet<String> = ["image_gen".into()].into_iter().collect();
        assert_eq!(model_kind_for_caps(&img_caps), "image_generation");
        assert!(is_media_kind("image_generation"));
        assert!(!is_media_kind("chat"));
        assert_eq!(media_price_units_for_caps(&img_caps), vec!["per_image"]);
        let pricing = json!({"currency": "USD", "rates": [{"unit": "per_image", "price": 0.04}, {"unit": "per_minute", "price": 0.01}]});
        assert_eq!(
            media_pricing_unit_issues(Some(&pricing), &img_caps),
            vec!["per_minute"]
        );
    }

    #[test]
    fn seeded_media_model_is_ready_from_maintained_facts() {
        // Template-seeded MiniMax H3 shape: no token pricing and no
        // registration_metadata; the maintained media fact plus the stamped
        // official media pricing carry readiness (as for the Veo models).
        let defaults = ModelDefaultsTable::default();
        let pricing_ids = BTreeSet::new();
        let dialects = BTreeSet::new();
        let media_pricing = json!({
            "currency": "USD",
            "rates": [
                {"unit": "per_second", "price": 0.13, "tier": "2K"},
                {"unit": "per_second", "price": 0.08, "tier": "768P"}
            ]
        });
        let mut media = BTreeMap::new();
        media.insert(
            ("minimax".to_owned(), "MiniMax-H3".to_owned()),
            json!({"media_pricing": media_pricing.clone()}),
        );
        // Real seeder output: no inference_profile is ever stamped on a
        // media model. Media-only models must not require reasoning
        // support; text models still must.
        let seeded = json!({
            "creator_id": "minimax",
            "model_id": "MiniMax-H3",
            "display_name": "MiniMax H3",
            "release_date": "2026-07-31",
            "official_media_pricing": media_pricing.clone(),
            "capabilities": ["video_gen"],
            "context_window": 128000
        });
        assert!(
            registration_missing_fields(&seeded, &defaults, &pricing_ids, &media, &dialects)
                .is_empty()
        );
        // Without the maintained fact the same row stays an incomplete draft.
        let bare = BTreeMap::new();
        let mut draft = seeded.clone();
        draft
            .as_object_mut()
            .unwrap()
            .remove("official_media_pricing");
        assert!(
            !registration_missing_fields(&draft, &defaults, &pricing_ids, &bare, &dialects)
                .is_empty()
        );
        // The same shape as a text model still requires reasoning support.
        let mut text_shaped = seeded.clone();
        text_shaped["capabilities"] = json!(["text"]);
        let text_issues =
            registration_missing_fields(&text_shaped, &defaults, &pricing_ids, &media, &dialects);
        assert!(
            text_issues
                .iter()
                .any(|s| s.contains("inference_profile.reasoning.support")),
            "{text_issues:?}"
        );
    }

    #[test]
    fn missing_fields_reports_incomplete_and_ready_models() {
        let defaults = ModelDefaultsTable::default();
        let pricing_ids = BTreeSet::new();
        let media = BTreeMap::new();
        let dialects = BTreeSet::new();
        let incomplete = json!({
            "creator_id": "acme",
            "model_id": "alpha",
            "capabilities": ["text"],
            "inference_profile": {"reasoning": {"support": "unknown"}}
        });
        let issues =
            registration_missing_fields(&incomplete, &defaults, &pricing_ids, &media, &dialects);
        assert!(issues.iter().any(|s| s.contains("release_date")));
        assert!(issues.iter().any(|s| s.contains("list_pricing")));
        assert!(issues.iter().any(|s| s.contains("reasoning.support")));

        let ready = json!({
            "creator_id": "acme",
            "model_id": "alpha",
            "release_date": "2026-01-01",
            "registration_metadata": {
                "release_date": "2026-01-01",
                "checked_at": "2026-01-02",
                "source_urls": ["https://example.com/model"]
            },
            "list_pricing": {"input": 1.0, "output": 2.0, "currency": "USD", "unit": "per_million_tokens"},
            "capabilities": ["text"],
            "inference_profile": {"reasoning": {"support": "unsupported"}}
        });
        assert!(
            registration_missing_fields(&ready, &defaults, &pricing_ids, &media, &dialects)
                .is_empty()
        );
    }

    #[test]
    fn public_projection_pops_private_fields_and_attaches_official_pricing() {
        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "acme", "name": "Acme"}],
            "models": [{
                "creator_id": "acme",
                "model_id": "alpha",
                "display_name": "Alpha",
                "capabilities": ["text"],
                "context_window": 128000,
                "quality_rank": 1,
                "lifecycle": "active"
            }],
            "providers": [],
            "provider_accesses": [],
            "connections": [],
            "credentials": [],
            "offerings": [],
            "deployments": [],
            "subscription_accounts": [],
            "subscription_tiers": []
        });
        let mut release_dates = Map::new();
        release_dates.insert("alpha".into(), json!("2026-02-01"));
        let mut pricing_rows = Map::new();
        pricing_rows.insert(
            "alpha".into(),
            json!({"input": 2.0, "output": 8.0, "cacheReadMul": 0.25}),
        );
        let projected =
            project_normalized_document(doc, &release_dates, &pricing_rows, &BTreeMap::new());
        assert!(projected.get("subscription_accounts").is_none());
        assert!(projected.get("subscription_tiers").is_none());
        let m = &projected["models"][0];
        assert_eq!(m["release_date"], "2026-02-01");
        assert_eq!(m["official_pricing"]["input"], 2.0);
        assert_eq!(m["official_pricing"]["cache_read"], 0.5);
    }

    #[test]
    fn pricing_ids_hashset_lookup_matches_case_insensitive_semantics() {
        let pricing_ids = BTreeSet::from([
            "MiniMax-M4".to_owned(),
            "gpt-6.3-astra".to_owned(),
            "CLAUDE-OPUS-4".to_owned(),
        ]);
        let lower_set = lowercased_pricing_model_ids(&pricing_ids);
        let probes = [
            "MiniMax-M4",
            "minimax-m4",
            "MINIMAX-M4",
            "Gpt-6.3-Astra",
            "claude-opus-4",
            "CLAUDE-OPUS-4",
            "missing-model",
            "",
        ];
        let defaults = ModelDefaultsTable::default();
        let media = BTreeMap::new();
        let dialects = BTreeSet::new();
        for probe in probes {
            let expected = pricing_ids.contains(probe)
                || pricing_ids
                    .iter()
                    .any(|id| id.to_ascii_lowercase() == probe.to_ascii_lowercase());
            assert_eq!(
                pricing_ids_contains_case_insensitive(&lower_set, probe),
                expected,
                "mismatch for probe {probe:?}"
            );
            let model = json!({
                "creator_id": "acme",
                "model_id": probe,
                "release_date": "2026-01-01",
                "capabilities": ["text"],
                "inference_profile": {"reasoning": {"support": "unsupported"}},
            });
            assert_eq!(
                registration_missing_fields_with_lower_pricing_ids(
                    &model, &defaults, &lower_set, &media, &dialects
                ),
                registration_missing_fields(&model, &defaults, &pricing_ids, &media, &dialects),
                "missing fields mismatch for probe {probe:?}"
            );
        }

        let mut rows = Map::new();
        rows.insert("MiniMax-M4".into(), json!({"input": 1.0, "output": 2.0}));
        let mut rows_lower = None;
        assert_eq!(
            lookup_pricing_row_case_insensitive(&rows, &mut rows_lower, "minimax-m4-2026-03-05"),
            Some(&json!({"input": 1.0, "output": 2.0}))
        );
        assert_eq!(
            lookup_pricing_row_case_insensitive(&rows, &mut rows_lower, "MINIMAX-M4-0902"),
            Some(&json!({"input": 1.0, "output": 2.0}))
        );
        assert!(lookup_pricing_row_case_insensitive(&rows, &mut rows_lower, "unknown").is_none());
    }
}
