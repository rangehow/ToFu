//! Discovered, local, and managed provider bundle builders & resource mutations,
//! ported from `discovered_provider`, `local_provider`, and `managed_provider`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::catalog::{inherit_discovered_metadata, reconcile_catalog_identities};
use crate::creator_identity::merge_keys;
use crate::error::RoutingError;
use crate::inference::profile_from_metadata;
use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty, sha256_hex};
use crate::offering::discovery_context_budget_val;
use crate::upstream_metadata::extract_upstream_model_metadata;

pub const DISCOVERY_RETAINED_MODEL_COUNT: usize = 512;

fn prefixed_stable_id(prefix: &str, kind: &str, parts: &[&str]) -> String {
    let digest = sha256_hex(parts.join("\0").as_bytes());
    format!("{prefix}-{kind}-{}", &digest[..24])
}

fn provider_identifier(
    value: Option<&Value>,
    field: &str,
    kind: &str,
) -> Result<String, RoutingError> {
    let Some(s) = value.and_then(Value::as_str) else {
        return Err(RoutingError::routing(format!("{field} must be a string"))
            .with_kind(kind)
            .with_field(field));
    };
    let result = s.trim();
    if result.is_empty() || result.chars().count() > 256 || result.chars().any(|c| (c as u32) < 32)
    {
        return Err(
            RoutingError::routing(format!("{field} must be 1..256 printable characters"))
                .with_kind(kind)
                .with_field(field),
        );
    }
    Ok(result.to_owned())
}

/// Classify raw `/models` IDs that belong to non-chat APIs (image/video/audio/
/// embedding/rerank/TTS/transcription) so provider discovery does not blindly
/// tag them as `["text"]` chat models.
pub fn infer_non_chat_capability(model_id: &str) -> Option<&'static str> {
    let lower = model_id.trim().to_ascii_lowercase();
    let tail = lower.rsplit_once('/').map_or(lower.as_str(), |(_, t)| t);
    if tail.is_empty() {
        return None;
    }
    if [
        "embedding",
        "embed-",
        "text-embedding",
        "bge-m3",
        "bge-large",
        "bge-base",
        "gte-",
    ]
    .iter()
    .any(|p| tail.contains(p))
    {
        return Some("embedding");
    }
    if tail.contains("rerank") {
        return Some("reranking");
    }
    if [
        "image-gen",
        "image_generation",
        "gpt-image",
        "dall-e",
        "imagen",
        "nano-banana",
        "qwen-image",
        "seedream",
        "doubao-seedream",
        "wanx",
        "image-01",
        "minimax-image",
        "kolors",
        "kling-image",
        "flux-",
        "midjourney",
        "stable-diffusion",
        "-image-preview",
        "-image",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || (tail.starts_with("wan") && (tail.contains("image") || tail.contains("t2i")))
    {
        return Some("image_gen");
    }
    if [
        "sora",
        "veo",
        "kling",
        "genie-",
        "seedance",
        "hailuo",
        "minimax-h3",
        "pixverse",
        "vidu",
        "grok-imagine-video",
        "gen4",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || tail.ends_with("-video")
        || tail.contains("-video-")
        || (tail.starts_with("wan")
            && (tail.contains("t2v") || tail.contains("i2v") || tail.contains("kf2v")))
    {
        return Some("video_gen");
    }
    if ["lyria", "suno", "udio", "chirp-v"]
        .iter()
        .any(|p| tail.contains(p))
        || tail.starts_with("music-")
        || tail.contains("-music")
    {
        return Some("audio_gen");
    }
    if [
        "-tts",
        "tts-",
        "text-to-speech",
        "cosyvoice",
        "fish-speech",
        "qwen-tts",
        "speech-01",
        "speech-02",
        "speech-2.",
        "minimax-speech",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || tail == "tts"
    {
        return Some("tts");
    }
    if [
        "transcribe",
        "whisper",
        "-asr",
        "speech-to-text",
        "paraformer",
    ]
    .iter()
    .any(|p| tail.contains(p))
    {
        return Some("transcription");
    }
    None
}

fn clean_capabilities_for_model(model_id: &str, value: Option<&Value>) -> Vec<String> {
    let Some(arr) = value.and_then(Value::as_array) else {
        if let Some(cap) = infer_non_chat_capability(model_id) {
            return vec![cap.to_owned()];
        }
        return vec!["text".to_owned()];
    };
    let mut caps: BTreeSet<String> = BTreeSet::new();
    for item in arr.iter().take(64) {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty()
                && trimmed.chars().count() <= 256
                && !trimmed.chars().any(|c| (c as u32) < 32)
            {
                caps.insert(trimmed.to_owned());
            }
        }
    }
    if caps.len() == 1 && caps.contains("text") {
        if let Some(cap) = infer_non_chat_capability(model_id) {
            return vec![cap.to_owned()];
        }
    }
    caps.into_iter().collect()
}

fn listed_rows(models: &[Value]) -> Vec<&Value> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for row in models {
        if let Some(obj) = as_plain_object(row) {
            let mid = py_text_or_empty(obj.get("model_id")).trim().to_owned();
            if !mid.is_empty() && seen.insert(mid) {
                out.push(row);
            }
        }
    }
    out
}

pub fn listed_model_count(models: &[Value]) -> usize {
    listed_rows(models).len()
}

pub fn retain_discovered_models(
    models: &[Value],
    official_directory: &[Value],
    keep_model_ids: &[String],
) -> Vec<Value> {
    let rows = listed_rows(models);
    if rows.len() <= DISCOVERY_RETAINED_MODEL_COUNT {
        return models.to_vec();
    }
    let identity_keys = |model_id: &str, display_name: Option<&str>| -> BTreeSet<String> {
        let mut keys = merge_keys(model_id, display_name);
        let tail = model_id.rsplit_once('/').map_or(model_id, |(_, t)| t);
        keys.extend(merge_keys(tail, None));
        keys
    };
    let mut registered: BTreeSet<String> = BTreeSet::new();
    for m in official_directory {
        if let Some(obj) = as_plain_object(m) {
            let mid = py_text_or_empty(obj.get("model_id"));
            if !mid.is_empty() {
                let dn = obj.get("display_name").and_then(Value::as_str);
                registered.extend(identity_keys(&mid, dn));
            }
        }
    }
    let requested: BTreeSet<String> = keep_model_ids.iter().map(|s| s.trim().to_owned()).collect();

    let mut ranked: Vec<(bool, bool, bool, usize)> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let mid = py_text_or_empty(row.get("model_id")).trim().to_owned();
            let caps = row.get("capabilities");
            let chat = match caps.and_then(Value::as_array) {
                None => true,
                Some(arr) => arr.iter().any(|c| c.as_str() == Some("text")),
            };
            let is_reg = identity_keys(&mid, None)
                .iter()
                .any(|k| registered.contains(k));
            (!requested.contains(&mid), !chat, !is_reg, idx)
        })
        .collect();
    let present = rows
        .iter()
        .filter(|r| {
            let mid = py_text_or_empty(r.get("model_id")).trim().to_owned();
            requested.contains(&mid)
        })
        .count();
    let keep_count = DISCOVERY_RETAINED_MODEL_COUNT.max(present);
    ranked.sort();
    let kept: BTreeSet<usize> = ranked
        .into_iter()
        .take(keep_count)
        .map(|(_, _, _, idx)| idx)
        .collect();
    rows.into_iter()
        .enumerate()
        .filter(|(idx, _)| kept.contains(idx))
        .map(|(_, r)| r.clone())
        .collect()
}

pub fn discovered_provider_id(brand: &str, base_url: &str) -> String {
    let brand_src = if brand.trim().is_empty() {
        "generic"
    } else {
        brand.trim()
    };
    let mapped: String = brand_src
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = mapped.trim_matches('-');
    let brand_text: String = trimmed.chars().take(32).collect();
    let brand_text = if brand_text.is_empty() {
        "generic".to_owned()
    } else {
        brand_text
    };
    let url = base_url.trim().trim_end_matches('/');
    let digest = sha256_hex(url.as_bytes());
    format!("byo-{brand_text}-{}", &digest[..16])
}

pub fn build_discovered_provider_bundle(
    provider_id: &Value,
    display_name: &Value,
    brand: &Value,
    base_url: &Value,
    models: &Value,
    protocol: &Value,
    official_directory: &[Value],
    keep_model_ids: &[String],
) -> Result<Value, RoutingError> {
    let kind = "discovered_provider_invalid";
    let norm_pid = provider_identifier(Some(provider_id), "provider_id", kind)?;
    let norm_name = provider_identifier(Some(display_name), "display_name", kind)?;
    let brand_or_default = match brand {
        Value::String(s) if !s.is_empty() => Value::String(s.clone()),
        Value::Null => Value::String("generic".into()),
        Value::String(_) => Value::String("generic".into()),
        other => other.clone(),
    };
    let norm_brand = provider_identifier(Some(&brand_or_default), "brand", kind)?;
    let norm_url = provider_identifier(Some(base_url), "base_url", kind)?
        .trim_end_matches('/')
        .to_owned();
    let norm_protocol = provider_identifier(Some(protocol), "protocol", kind)?;
    let Some(models_arr) = models.as_array() else {
        return Err(RoutingError::routing("models must be an array")
            .with_kind(kind)
            .with_field("models"));
    };

    let retained = retain_discovered_models(models_arr, official_directory, keep_model_ids);
    let mapping_rows: Vec<Value> = retained
        .into_iter()
        .filter(|r| as_plain_object(r).is_some())
        .collect();
    let declared = inherit_discovered_metadata(&mapping_rows, official_directory)?;

    let mut normalized_models: BTreeMap<String, Value> = BTreeMap::new();
    for (index, raw) in declared.iter().enumerate() {
        let Some(robj) = as_plain_object(raw) else {
            continue;
        };
        let mid = provider_identifier(
            robj.get("model_id"),
            &format!("models[{index}].model_id"),
            kind,
        )?;
        if normalized_models.contains_key(&mid) {
            continue;
        }
        let rpm = robj.get("rpm").and_then(as_exact_i64).filter(|&v| v >= 0);
        let upstream = extract_upstream_model_metadata(raw);
        let prof = match profile_from_metadata(raw, "provider_catalog")? {
            map if !map.is_empty() => Value::Object(map),
            _ => upstream
                .as_ref()
                .and_then(|u| u.inference_profile.clone())
                .unwrap_or_else(|| json!({})),
        };
        let caps = if robj.get("capabilities").is_some_and(|v| !v.is_null()) {
            clean_capabilities_for_model(&mid, robj.get("capabilities"))
        } else if let Some(u) = upstream.as_ref() {
            u.capabilities.clone()
        } else {
            clean_capabilities_for_model(&mid, None)
        };
        let ctx_val = upstream
            .as_ref()
            .and_then(|u| u.context_window)
            .map(Value::from)
            .unwrap_or_else(|| discovery_context_budget_val(raw));
        let max_output_tokens = upstream.as_ref().and_then(|u| u.max_output_tokens);
        let actual_pricing = upstream.as_ref().and_then(|u| u.actual_pricing.clone());
        let upstream_display_name = upstream.as_ref().and_then(|u| u.display_name.clone());
        let free_tier = upstream.as_ref().is_some_and(|u| u.free_tier);
        let provenance = upstream
            .as_ref()
            .map(|u| u.provenance())
            .unwrap_or("unverified");
        normalized_models.insert(
            mid,
            json!({
                "capabilities": caps,
                "inherited_model_fields": robj.get("inherited_model_fields").cloned().unwrap_or_else(|| json!([])),
                "inference_profile": prof,
                "context_window": ctx_val,
                "max_output_tokens": max_output_tokens,
                "actual_pricing": actual_pricing,
                "upstream_display_name": upstream_display_name,
                "free_tier": free_tier,
                "metadata_provenance": provenance,
                "rpm": rpm,
            }),
        );
    }
    if normalized_models.is_empty() {
        return Err(
            RoutingError::routing("provider probe did not expose a valid model identity")
                .with_kind("discovered_provider_models_empty")
                .with_field("models"),
        );
    }

    let access_id = prefixed_stable_id("byo", "access", &[&norm_pid]);
    let connection_id = prefixed_stable_id("byo", "connection", &[&norm_pid, &norm_url]);
    let credential_id = prefixed_stable_id("byo", "credential", &[&norm_pid]);

    let mut offerings = Vec::with_capacity(normalized_models.len());
    let mut deployments = Vec::with_capacity(normalized_models.len());
    let mut rpm_values: Vec<i64> = Vec::new();
    for (priority, (mid, facts)) in normalized_models.iter().enumerate() {
        let offering_id = prefixed_stable_id("byo", "offering", &[&norm_pid, mid]);
        if let Some(rpm) = facts.get("rpm").and_then(as_exact_i64) {
            rpm_values.push(rpm);
        }
        let mut offering = json!({
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "identity_state": "pending_identity",
            "pending_model_id": mid,
            "enabled": true,
            "stale": false,
            "capabilities": facts["capabilities"],
            "inherited_model_fields": facts["inherited_model_fields"],
            "inference_profile": facts["inference_profile"],
            "context_window": facts["context_window"],
            "metadata_provenance": facts["metadata_provenance"],
            "priority": priority,
        });
        if let Some(oobj) = offering.as_object_mut() {
            if let Some(mot) = facts.get("max_output_tokens").and_then(as_exact_i64) {
                if mot > 0 {
                    oobj.insert("max_output_tokens".into(), Value::from(mot));
                }
            }
            if let Some(ap) = facts.get("actual_pricing").filter(|v| v.is_object()) {
                oobj.insert("actual_pricing".into(), ap.clone());
            }
            if let Some(udn) = facts
                .get("upstream_display_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                oobj.insert(
                    "upstream_display_name".into(),
                    Value::String(udn.to_owned()),
                );
            }
            if facts.get("free_tier").and_then(Value::as_bool) == Some(true) {
                oobj.insert("free_tier".into(), Value::Bool(true));
            }
        }
        offerings.push(offering);
        let mut deployment = json!({
            "deployment_id": prefixed_stable_id("byo", "deployment", &[&norm_pid, &norm_url, mid]),
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": mid,
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": priority,
        });
        if let Some(dobj) = deployment.as_object_mut() {
            if let Some(mot) = facts.get("max_output_tokens").and_then(as_exact_i64) {
                if mot > 0 {
                    dobj.insert("max_output_tokens".into(), Value::from(mot));
                }
            }
            if facts.get("free_tier").and_then(Value::as_bool) == Some(true) {
                dobj.insert("free_tier".into(), Value::Bool(true));
            }
        }
        deployments.push(deployment);
    }

    let quota_policy = match rpm_values.into_iter().min() {
        Some(min_rpm) => json!({"rpm": min_rpm}),
        None => json!({}),
    };
    let mut bundle = json!({
        "provider": {
            "provider_id": norm_pid,
            "name": norm_name,
            "scope": "owner",
            "brand": norm_brand,
        },
        "provider_access": {
            "provider_access_id": access_id,
            "provider_id": norm_pid,
            "enabled": true,
            "display_name": norm_name,
            "quota_policy": quota_policy,
        },
        "connections": [{
            "connection_id": connection_id,
            "provider_access_id": access_id,
            "base_url": norm_url,
            "protocol": norm_protocol,
            "enabled": true,
            "priority": 0,
            "extra_headers": {},
        }],
        "credentials": [{
            "credential_id": credential_id,
            "provider_access_id": access_id,
            "kind": "api_key",
            "secret_reference": "",
            "key_hint": "",
            "enabled": true,
            "authorization": {
                "connection_ids": [connection_id],
                "models": [],
            },
            "quota_policy": {},
        }],
        "offerings": offerings,
        "deployments": deployments,
        "creators": [],
        "models": [],
    });

    let mut reconcile_doc = bundle.clone();
    if let Some(dobj) = reconcile_doc.as_object_mut() {
        dobj.insert("models".into(), Value::Array(official_directory.to_vec()));
    }
    reconcile_catalog_identities(&mut reconcile_doc, Some(&access_id))?;

    // Copy reconciled offerings, deployments, credentials back into bundle.
    if let Some(bobj) = bundle.as_object_mut() {
        for key in ["offerings", "deployments", "credentials"] {
            if let Some(val) = reconcile_doc.get(key).cloned() {
                bobj.insert(key.into(), val);
            }
        }
    }
    let used: BTreeSet<(String, String)> = bundle
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|o| o.get("model").and_then(as_plain_object))
                .map(|m| {
                    (
                        py_text_or_empty(m.get("creator_id")),
                        py_text_or_empty(m.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let used_models: Vec<Value> = reconcile_doc
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|m| {
                    let key = (
                        py_text_or_empty(m.get("creator_id")),
                        py_text_or_empty(m.get("model_id")),
                    );
                    used.contains(&key)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let creators: Vec<Value> = used
        .iter()
        .map(|(c, _)| c.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|c| json!({"creator_id": c, "name": c}))
        .collect();
    if let Some(bobj) = bundle.as_object_mut() {
        bobj.insert("models".into(), Value::Array(used_models));
        bobj.insert("creators".into(), Value::Array(creators));
    }
    Ok(bundle)
}

pub fn build_local_provider_bundle(
    provider_id: &Value,
    display_name: &Value,
    base_url: &Value,
    models: &Value,
) -> Result<Value, RoutingError> {
    let kind = "local_provider_invalid";
    let norm_pid = provider_identifier(Some(provider_id), "provider_id", kind)?;
    let norm_name = provider_identifier(Some(display_name), "display_name", kind)?;
    let Some(raw_url) = base_url.as_str().filter(|s| !s.trim().is_empty()) else {
        return Err(RoutingError::routing("local provider base_url is required")
            .with_kind(kind)
            .with_field("base_url"));
    };
    let norm_url = raw_url.trim().trim_end_matches('/').to_owned();
    if norm_url.chars().count() > 2048 {
        return Err(
            RoutingError::routing("local provider base_url exceeds 2048 characters")
                .with_kind(kind)
                .with_field("base_url"),
        );
    }
    let Some(models_arr) = models.as_array() else {
        return Err(
            RoutingError::routing("local provider models must be an array")
                .with_kind(kind)
                .with_field("models"),
        );
    };
    let mapping_rows: Vec<Value> = models_arr
        .iter()
        .filter(|r| as_plain_object(r).is_some())
        .cloned()
        .collect();
    let declared = inherit_discovered_metadata(&mapping_rows, &[])?;

    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    for (index, raw) in declared.iter().enumerate() {
        let Some(robj) = as_plain_object(raw) else {
            continue;
        };
        let mid = provider_identifier(
            robj.get("model_id"),
            &format!("models[{index}].model_id"),
            kind,
        )?;
        if by_id.contains_key(&mid) {
            continue;
        }
        let rpm = robj.get("rpm").and_then(as_exact_i64).filter(|&v| v >= 0);
        let prof = Value::Object(profile_from_metadata(raw, "configured")?);
        let caps = clean_capabilities_for_model(&mid, robj.get("capabilities"));
        by_id.insert(
            mid.clone(),
            json!({
                "model_id": mid,
                "capabilities": caps,
                "inherited_model_fields": robj.get("inherited_model_fields").cloned().unwrap_or_else(|| json!([])),
                "inference_profile": prof,
                "context_window": discovery_context_budget_val(raw),
                "rpm": rpm,
            }),
        );
    }
    if by_id.is_empty() {
        return Err(
            RoutingError::routing("local endpoint did not expose a valid model identity")
                .with_kind("local_provider_models_empty")
                .with_field("models"),
        );
    }

    let access_id = prefixed_stable_id("local", "access", &[&norm_pid]);
    let connection_id = prefixed_stable_id("local", "connection", &[&norm_pid, &norm_url]);
    let credential_id = prefixed_stable_id("local", "credential", &[&norm_pid]);
    let mut offerings = Vec::with_capacity(by_id.len());
    let mut deployments = Vec::with_capacity(by_id.len());
    let mut rpm_values = Vec::new();
    for (priority, (mid, model)) in by_id.iter().enumerate() {
        if let Some(rpm) = model.get("rpm").and_then(as_exact_i64) {
            rpm_values.push(rpm);
        }
        let offering_id = prefixed_stable_id("local", "offering", &[&norm_pid, mid]);
        offerings.push(json!({
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "identity_state": "pending_identity",
            "pending_model_id": mid,
            "enabled": true,
            "stale": false,
            "capabilities": model["capabilities"],
            "inherited_model_fields": model["inherited_model_fields"],
            "inference_profile": model["inference_profile"],
            "context_window": model["context_window"],
            "priority": priority,
        }));
        deployments.push(json!({
            "deployment_id": prefixed_stable_id("local", "deployment", &[&norm_pid, mid, &norm_url]),
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": mid,
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": priority,
        }));
    }
    let quota_policy = match rpm_values.into_iter().min() {
        Some(min_rpm) => json!({"rpm": min_rpm}),
        None => json!({}),
    };
    Ok(json!({
        "providers": [{
            "provider_id": norm_pid,
            "name": norm_name,
            "scope": "owner",
            "brand": "local",
        }],
        "provider_accesses": [{
            "provider_access_id": access_id,
            "provider_id": norm_pid,
            "enabled": true,
            "display_name": norm_name,
            "quota_policy": quota_policy,
        }],
        "connections": [{
            "connection_id": connection_id,
            "provider_access_id": access_id,
            "base_url": norm_url,
            "protocol": "local",
            "enabled": true,
            "priority": 0,
            "extra_headers": {},
        }],
        "credentials": [{
            "credential_id": credential_id,
            "provider_access_id": access_id,
            "kind": "local_identity",
            "secret_reference": "",
            "key_hint": "",
            "enabled": true,
            "authorization": {
                "connection_ids": [connection_id],
                "models": [],
            },
            "quota_policy": {},
        }],
        "offerings": offerings,
        "deployments": deployments,
    }))
}

pub fn connection_urls(document: &Value) -> Map<String, Value> {
    let Some(doc) = as_plain_object(document) else {
        return Map::new();
    };
    let mut access_to_provider: BTreeMap<String, String> = BTreeMap::new();
    if let Some(arr) = doc.get("provider_accesses").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                if let (Some(aid), Some(pid)) = (
                    obj.get("provider_access_id").and_then(Value::as_str),
                    obj.get("provider_id").and_then(Value::as_str),
                ) {
                    access_to_provider.insert(aid.to_owned(), pid.to_owned());
                }
            }
        }
    }
    let mut result: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(arr) = doc.get("connections").and_then(Value::as_array) {
        for r in arr {
            let Some(obj) = as_plain_object(r) else {
                continue;
            };
            let Some(aid) = obj.get("provider_access_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(pid) = access_to_provider.get(aid) else {
                continue;
            };
            if let Some(url) = obj.get("base_url").and_then(Value::as_str) {
                let trimmed = url.trim();
                if !trimmed.is_empty() {
                    result
                        .entry(pid.clone())
                        .or_default()
                        .insert(trimmed.to_owned());
                }
            }
        }
    }
    let mut out = Map::new();
    for (pid, urls) in result {
        out.insert(
            pid,
            Value::Array(urls.into_iter().map(Value::String).collect()),
        );
    }
    out
}

pub fn remove_provider_resources(document: &Value, provider_id: &str) -> (Value, Vec<String>) {
    let mut doc = document.clone();
    let refs = remove_provider_resources_in_place(&mut doc, provider_id);
    let unique: Vec<String> = refs
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    (doc, unique)
}

pub fn remove_provider_resources_in_place(document: &mut Value, provider_id: &str) -> Vec<String> {
    let Some(doc) = document.as_object_mut() else {
        return Vec::new();
    };
    let access_ids: BTreeSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some(provider_id))
                .map(|r| py_text_or_empty(r.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();
    if let Some(arr) = doc.get_mut("providers").and_then(Value::as_array_mut) {
        arr.retain(|r| r.get("provider_id").and_then(Value::as_str) != Some(provider_id));
    }
    if let Some(arr) = doc
        .get_mut("provider_accesses")
        .and_then(Value::as_array_mut)
    {
        arr.retain(|r| r.get("provider_id").and_then(Value::as_str) != Some(provider_id));
    }
    remove_access_dependents(doc, &access_ids)
}

/// Retire exact provider accesses while preserving any neighboring accesses.
pub fn remove_provider_accesses(
    doc: &mut Map<String, Value>,
    provider_id: &str,
    access_ids: &BTreeSet<String>,
) -> Vec<String> {
    let mut provider_has_access = false;
    if let Some(accesses) = doc
        .get_mut("provider_accesses")
        .and_then(Value::as_array_mut)
    {
        accesses.retain(|row| {
            if row["provider_id"] != provider_id {
                return true;
            }
            let retained = !row["provider_access_id"]
                .as_str()
                .is_some_and(|id| access_ids.contains(id));
            provider_has_access |= retained;
            retained
        });
    }
    if !provider_has_access {
        if let Some(providers) = doc.get_mut("providers").and_then(Value::as_array_mut) {
            providers.retain(|row| row["provider_id"] != provider_id);
        }
    }
    remove_access_dependents(doc, access_ids)
}

fn remove_access_dependents(
    doc: &mut Map<String, Value>,
    access_ids: &BTreeSet<String>,
) -> Vec<String> {
    let connection_ids: BTreeSet<String> = doc
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("provider_access_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| access_ids.contains(id))
                })
                .map(|r| py_text_or_empty(r.get("connection_id")))
                .collect()
        })
        .unwrap_or_default();
    let offering_ids: BTreeSet<String> = doc
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("provider_access_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| access_ids.contains(id))
                })
                .map(|r| py_text_or_empty(r.get("offering_id")))
                .collect()
        })
        .unwrap_or_default();
    let secret_references: Vec<String> = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("provider_access_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| access_ids.contains(id))
                })
                .filter_map(|r| {
                    r.get("secret_reference")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    if let Some(arr) = doc.get_mut("connections").and_then(Value::as_array_mut) {
        arr.retain(|r| {
            !r.get("connection_id")
                .and_then(Value::as_str)
                .is_some_and(|id| connection_ids.contains(id))
        });
    }
    if let Some(arr) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
        arr.retain(|r| {
            !r.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|id| access_ids.contains(id))
        });
    }
    if let Some(arr) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        arr.retain(|r| {
            !r.get("offering_id")
                .and_then(Value::as_str)
                .is_some_and(|id| offering_ids.contains(id))
        });
    }
    if let Some(arr) = doc.get_mut("deployments").and_then(Value::as_array_mut) {
        arr.retain(|r| {
            !r.get("offering_id")
                .and_then(Value::as_str)
                .is_some_and(|id| offering_ids.contains(id))
                && !r
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| connection_ids.contains(id))
        });
    }
    secret_references
}

fn offering_identity_key(row: &Map<String, Value>) -> (String, String, Vec<(String, String)>) {
    let state = row
        .get("identity_state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let pending = row
        .get("pending_model_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut model_items: Vec<(String, String)> = row
        .get("model")
        .and_then(as_plain_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.to_string())).collect())
        .unwrap_or_default();
    model_items.sort();
    (state, pending, model_items)
}

pub fn preserve_user_configuration(document: &Value, provider_id: &str, bundle: &Value) -> Value {
    let mut preserved = bundle.clone();
    let Some(doc) = as_plain_object(document) else {
        return preserved;
    };
    let Some(old_provider) = doc
        .get("providers")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .find(|r| r.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        })
    else {
        return preserved;
    };
    let old_accesses: Vec<&Map<String, Value>> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some(provider_id))
                .collect()
        })
        .unwrap_or_default();
    let old_access = if old_accesses.len() == 1 {
        Some(old_accesses[0])
    } else {
        None
    };

    let Some(pobj) = preserved.as_object_mut() else {
        return preserved;
    };
    if let Some(first_prov) = pobj
        .get_mut("providers")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.first_mut())
        .and_then(Value::as_object_mut)
    {
        if let Some(name) = old_provider.get("name") {
            first_prov.insert("name".into(), name.clone());
        }
    }
    let Some(old_access) = old_access else {
        return preserved;
    };
    let old_access_id = py_text_or_empty(old_access.get("provider_access_id"));
    if let Some(first_acc) = pobj
        .get_mut("provider_accesses")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.first_mut())
        .and_then(Value::as_object_mut)
    {
        for field in ["enabled", "display_name", "quota_policy"] {
            if let Some(v) = old_access.get(field) {
                first_acc.insert(field.into(), v.clone());
            }
        }
    }

    let mut old_connections: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = doc.get("connections").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                if py_text_or_empty(obj.get("provider_access_id")) == old_access_id {
                    let key = py_text_or_empty(obj.get("base_url"))
                        .trim_end_matches('/')
                        .to_owned();
                    old_connections.insert(key, obj);
                }
            }
        }
    }
    if let Some(conns) = pobj.get_mut("connections").and_then(Value::as_array_mut) {
        for conn in conns.iter_mut() {
            let Some(cobj) = conn.as_object_mut() else {
                continue;
            };
            let key = py_text_or_empty(cobj.get("base_url"))
                .trim_end_matches('/')
                .to_owned();
            if let Some(old_c) = old_connections.get(&key) {
                for field in [
                    "enabled",
                    "priority",
                    "extra_headers",
                    "thinking_format",
                    "responses_profile",
                    "inference_profile",
                ] {
                    if let Some(v) = old_c.get(field) {
                        cobj.insert(field.into(), v.clone());
                    }
                }
            }
        }
    }

    let mut old_credentials: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = doc.get("credentials").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                if py_text_or_empty(obj.get("provider_access_id")) == old_access_id {
                    old_credentials.insert(py_text_or_empty(obj.get("credential_id")), obj);
                }
            }
        }
    }
    if let Some(creds) = pobj.get_mut("credentials").and_then(Value::as_array_mut) {
        for cred in creds.iter_mut() {
            let Some(cobj) = cred.as_object_mut() else {
                continue;
            };
            let cid = py_text_or_empty(cobj.get("credential_id"));
            if let Some(old_c) = old_credentials.get(&cid) {
                for field in ["enabled", "quota_policy"] {
                    if let Some(v) = old_c.get(field) {
                        cobj.insert(field.into(), v.clone());
                    }
                }
            }
        }
    }

    type OfferingIdentityKey = (String, String, Vec<(String, String)>);
    let mut old_offerings: BTreeMap<OfferingIdentityKey, &Map<String, Value>> = BTreeMap::new();
    let mut old_by_id: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = doc.get("offerings").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                if py_text_or_empty(obj.get("provider_access_id")) == old_access_id {
                    old_offerings.insert(offering_identity_key(obj), obj);
                }
            }
        }
    }
    for obj in old_offerings.values() {
        old_by_id.insert(py_text_or_empty(obj.get("offering_id")), *obj);
    }

    let mut old_by_wire: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(arr) = doc.get("deployments").and_then(Value::as_array) {
        for dep in arr {
            if let Some(dobj) = as_plain_object(dep) {
                let oid = py_text_or_empty(dobj.get("offering_id"));
                if old_by_id.contains_key(&oid) {
                    old_by_wire
                        .entry(py_text_or_empty(dobj.get("wire_model_id")))
                        .or_default()
                        .insert(oid);
                }
            }
        }
    }

    let mut new_dep_idxs_by_off: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let new_deps_snapshot = pobj
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (idx, dep) in new_deps_snapshot.iter().enumerate() {
        if let Some(oid) = dep.get("offering_id").and_then(Value::as_str) {
            new_dep_idxs_by_off
                .entry(oid.to_owned())
                .or_default()
                .push(idx);
        }
    }

    let mut high_conf_deps: Vec<usize> = Vec::new();
    if let Some(offs) = pobj.get_mut("offerings").and_then(Value::as_array_mut) {
        for off in offs.iter_mut() {
            let Some(oobj) = off.as_object_mut() else {
                continue;
            };
            let oid = py_text_or_empty(oobj.get("offering_id"));
            let dep_idxs = new_dep_idxs_by_off.get(&oid).cloned().unwrap_or_default();
            let mut matches: BTreeSet<String> = BTreeSet::new();
            for &idx in &dep_idxs {
                let wire = py_text_or_empty(new_deps_snapshot[idx].get("wire_model_id"));
                if let Some(set) = old_by_wire.get(&wire) {
                    matches.extend(set.iter().cloned());
                }
            }
            if matches.len() != 1 {
                continue;
            }
            let Some(old) = matches
                .into_iter()
                .next()
                .and_then(|id| old_by_id.get(&id).copied())
            else {
                continue;
            };
            if old.get("identity_state").and_then(Value::as_str) != Some("confirmed") {
                continue;
            }
            oobj.insert("identity_state".into(), Value::String("confirmed".into()));
            if let Some(m) = old.get("model") {
                oobj.insert("model".into(), m.clone());
            }
            oobj.shift_remove("pending_model_id");
            for field in ["capabilities", "context_window", "inherited_model_fields"] {
                if let Some(v) = old.get(field) {
                    oobj.insert(field.into(), v.clone());
                } else if field == "inherited_model_fields" {
                    oobj.shift_remove(field);
                }
            }
            high_conf_deps.extend(dep_idxs);
        }
    }
    if let Some(deps) = pobj.get_mut("deployments").and_then(Value::as_array_mut) {
        for idx in high_conf_deps {
            if let Some(dobj) = deps.get_mut(idx).and_then(Value::as_object_mut) {
                dobj.insert("identity_confidence".into(), Value::String("high".into()));
            }
        }
    }

    let had_confirmed = old_by_id
        .values()
        .any(|r| r.get("identity_state").and_then(Value::as_str) == Some("confirmed"));
    let available_conns: BTreeSet<String> = pobj
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    r.get("connection_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    if had_confirmed {
        if let Some(creds) = pobj.get_mut("credentials").and_then(Value::as_array_mut) {
            for cred in creds.iter_mut() {
                let Some(cobj) = cred.as_object_mut() else {
                    continue;
                };
                let cid = py_text_or_empty(cobj.get("credential_id"));
                if let Some(old_c) = old_credentials.get(&cid) {
                    if let Some(old_auth) = old_c.get("authorization").and_then(as_plain_object) {
                        let mut auth = old_auth.clone();
                        let filtered: Vec<Value> = auth
                            .get("connection_ids")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter(|v| {
                                        v.as_str().is_some_and(|s| available_conns.contains(s))
                                    })
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default();
                        auth.insert("connection_ids".into(), Value::Array(filtered));
                        cobj.insert("authorization".into(), Value::Object(auth));
                    }
                }
            }
        }
    }

    let mut old_offering_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(offs) = pobj.get_mut("offerings").and_then(Value::as_array_mut) {
        for off in offs.iter_mut() {
            let Some(oobj) = off.as_object_mut() else {
                continue;
            };
            let id_key = offering_identity_key(oobj);
            if let Some(old_off) = old_offerings.get(&id_key) {
                old_offering_ids.insert(py_text_or_empty(old_off.get("offering_id")));
                for field in ["enabled", "priority", "actual_pricing", "inference_profile"] {
                    if let Some(v) = old_off.get(field) {
                        oobj.insert(field.into(), v.clone());
                    }
                }
            }
        }
    }

    let mut old_deps_by_wire: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = doc.get("deployments").and_then(Value::as_array) {
        for dep in arr {
            if let Some(dobj) = as_plain_object(dep) {
                if old_offering_ids.contains(&py_text_or_empty(dobj.get("offering_id"))) {
                    old_deps_by_wire.insert(py_text_or_empty(dobj.get("wire_model_id")), dobj);
                }
            }
        }
    }
    if let Some(deps) = pobj.get_mut("deployments").and_then(Value::as_array_mut) {
        for dep in deps.iter_mut() {
            let Some(dobj) = dep.as_object_mut() else {
                continue;
            };
            let wire = py_text_or_empty(dobj.get("wire_model_id"));
            if let Some(old_dep) = old_deps_by_wire.get(&wire) {
                for field in ["priority", "inference_profile", "max_output_tokens"] {
                    if let Some(v) = old_dep.get(field) {
                        dobj.insert(field.into(), v.clone());
                    }
                }
            }
        }
    }

    preserved
}

pub fn unreferenced_secret_references(document: &Value, references: &[String]) -> Vec<String> {
    let active: BTreeSet<String> = document
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    r.get("secret_reference")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    references
        .iter()
        .filter(|r| !r.is_empty() && !active.contains(*r))
        .cloned()
        .collect()
}

/// Validate a local-provider identifier with `local_provider_invalid` kind.
pub fn validate_local_provider_id(
    value: Option<&Value>,
    field: &str,
) -> Result<String, RoutingError> {
    provider_identifier(value, field, "local_provider_invalid")
}

/// Check if another provider already claims any connection URL in `bundle`.
pub fn managed_provider_url_claimed(document: &Value, provider_id: &str, bundle: &Value) -> bool {
    let wanted: BTreeSet<String> = bundle
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    py_text_or_empty(r.get("base_url"))
                        .trim_end_matches('/')
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default();
    if wanted.is_empty() {
        return false;
    }
    for (existing_pid, urls_val) in connection_urls(document) {
        if existing_pid != provider_id
            && urls_val.as_array().is_some_and(|urls| {
                urls.iter().any(|u| {
                    u.as_str()
                        .is_some_and(|s| wanted.contains(s.trim_end_matches('/')))
                })
            })
        {
            return true;
        }
    }
    false
}

/// Apply one managed-provider replacement candidate build + normalize in Rust.
pub fn prepare_managed_provider_replacement(
    document: &Value,
    provider_id: &str,
    refreshed: &Value,
    revision: i64,
    defaults: &crate::model_defaults::ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Value, RoutingError> {
    let (mut candidate, removed_refs) = remove_provider_resources(document, provider_id);
    if let (Some(cobj), Some(robj)) = (candidate.as_object_mut(), as_plain_object(refreshed)) {
        for (collection, rows_val) in robj {
            if let Some(rows) = rows_val.as_array() {
                if let Some(target) = cobj.get_mut(collection).and_then(Value::as_array_mut) {
                    target.extend(rows.iter().cloned());
                }
            }
        }
    }
    let access_id = refreshed
        .get("provider_accesses")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|r| r.get("provider_access_id"))
        .and_then(Value::as_str);
    reconcile_catalog_identities(&mut candidate, access_id)?;
    let normalized = crate::domain::normalize_document(
        &candidate,
        Some(revision),
        defaults,
        extra_thinking_formats,
    )?;
    let changed = normalized != *document;
    Ok(json!({
        "candidate": normalized,
        "changed": changed,
        "removed_secret_references": removed_refs,
    }))
}

/// Apply one managed-provider deletion candidate build + normalize in Rust.
pub fn prepare_managed_provider_deletion(
    document: &Value,
    provider_id: &str,
    revision: i64,
    defaults: &crate::model_defaults::ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Value, RoutingError> {
    let (candidate, removed_refs) = remove_provider_resources(document, provider_id);
    let normalized = crate::domain::normalize_document(
        &candidate,
        Some(revision),
        defaults,
        extra_thinking_formats,
    )?;
    let changed = normalized != *document;
    Ok(json!({
        "candidate": normalized,
        "changed": changed,
        "removed_secret_references": removed_refs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_provider_url_claimed_detects_other_provider_conflict() {
        let doc = json!({
            "provider_accesses": [{"provider_access_id": "pa1", "provider_id": "other"}],
            "connections": [{"provider_access_id": "pa1", "base_url": "http://127.0.0.1:11434/v1/"}]
        });
        let bundle = json!({
            "connections": [{"base_url": "http://127.0.0.1:11434/v1"}]
        });
        assert!(managed_provider_url_claimed(&doc, "local-ollama", &bundle));
        assert!(!managed_provider_url_claimed(&doc, "other", &bundle));
    }

    #[test]
    fn validate_local_provider_id_enforces_printable_bounds() {
        assert_eq!(
            validate_local_provider_id(Some(&json!(" ollama-local ")), "provider_id").unwrap(),
            "ollama-local"
        );
        assert_eq!(
            validate_local_provider_id(Some(&json!("bad\nid")), "provider_id")
                .unwrap_err()
                .kind,
            "local_provider_invalid"
        );
    }

    #[test]
    fn infer_non_chat_capability_and_discovered_provider_id_are_deterministic() {
        assert_eq!(
            infer_non_chat_capability("text-embedding-3-large"),
            Some("embedding")
        );
        assert_eq!(
            infer_non_chat_capability("whisper-large-v3"),
            Some("transcription")
        );
        assert_eq!(infer_non_chat_capability("gpt-4o-mini-tts"), Some("tts"));
        assert_eq!(infer_non_chat_capability("flux-pro-1.1"), Some("image_gen"));
        assert_eq!(infer_non_chat_capability("sora-2"), Some("video_gen"));
        assert_eq!(infer_non_chat_capability("gpt-5.4"), None);

        // Trailing slash normalization yields identical provider IDs; empty brand falls back to "generic".
        let id1 = discovered_provider_id("OpenRouter Pro!", "https://openrouter.ai/api/v1/");
        let id2 = discovered_provider_id("OpenRouter Pro!", "https://openrouter.ai/api/v1");
        assert_eq!(id1, id2);
        assert!(id1.starts_with("byo-openrouter-pro-"));
        assert!(discovered_provider_id("   ", "https://x.example/v1").starts_with("byo-generic-"));
    }

    #[test]
    fn retain_discovered_models_enforces_512_cap_while_preserving_keep_ids_and_registered_priority()
    {
        let mut raw = Vec::new();
        for i in 0..530 {
            raw.push(json!({"model_id": format!("text-embedding-extra-{i}")}));
        }
        raw.push(json!({"model_id": "keep-me-embedding"}));
        raw.push(json!({"model_id": "gpt-5.4"}));
        let official = vec![json!({"creator_id": "openai", "model_id": "gpt-5.4"})];

        let retained = retain_discovered_models(&raw, &official, &["keep-me-embedding".into()]);
        assert_eq!(retained.len(), 512);
        let ids: BTreeSet<&str> = retained
            .iter()
            .filter_map(|r| r["model_id"].as_str())
            .collect();
        assert!(ids.contains("keep-me-embedding"));
        assert!(ids.contains("gpt-5.4"));
    }

    #[test]
    fn build_discovered_and_local_provider_bundles_validate_and_reconcile_identities() {
        let official = vec![json!({
            "creator_id": "openai",
            "model_id": "gpt-5.4",
            "display_name": "GPT 5.4",
            "capabilities": ["chat", "vision"],
            "context_window": 128_000,
            "quality_rank": 95
        })];

        // Empty models list rejected with discovered_provider_models_empty.
        let empty_err = build_discovered_provider_bundle(
            &json!("byo-acme"),
            &json!("Acme"),
            &json!("acme"),
            &json!("https://api.acme.example/v1"),
            &json!([]),
            &json!("openai"),
            &official,
            &[],
        )
        .unwrap_err();
        assert_eq!(empty_err.kind, "discovered_provider_models_empty");

        let bundle = build_discovered_provider_bundle(
            &json!("byo-acme"),
            &json!("Acme"),
            &json!("acme"),
            &json!("https://api.acme.example/v1/"),
            &json!([
                {"model_id": "gpt-5.4"},
                {"model_id": "custom-unlisted"},
            ]),
            &json!("openai"),
            &official,
            &[],
        )
        .unwrap();
        assert_eq!(bundle["provider"]["provider_id"], "byo-acme");
        assert_eq!(
            bundle["connections"][0]["base_url"],
            "https://api.acme.example/v1"
        );
        let offerings = bundle["offerings"].as_array().unwrap();
        assert_eq!(offerings.len(), 2);
        assert!(offerings.iter().any(|o| {
            o["identity_state"] == "confirmed" && o["model"]["model_id"] == "gpt-5.4"
        }));
        assert!(offerings.iter().any(|o| {
            o["identity_state"] == "pending_identity" && o["pending_model_id"] == "custom-unlisted"
        }));

        // Local provider bundle rejects blank base_url and succeeds with local_identity credential.
        let bad_local = build_local_provider_bundle(
            &json!("local-ollama"),
            &json!("Ollama"),
            &json!("   "),
            &json!([{"model_id": "llama3"}]),
        )
        .unwrap_err();
        assert_eq!(bad_local.kind, "local_provider_invalid");
        assert_eq!(bad_local.field, "base_url");

        let local_bundle = build_local_provider_bundle(
            &json!("local-ollama"),
            &json!("Ollama"),
            &json!("http://127.0.0.1:11434/v1/"),
            &json!([{"model_id": "llama3", "context_window": 32768}]),
        )
        .unwrap();
        assert_eq!(local_bundle["credentials"][0]["kind"], "local_identity");
        assert_eq!(
            local_bundle["connections"][0]["base_url"],
            "http://127.0.0.1:11434/v1"
        );
    }

    #[test]
    fn remove_provider_resources_and_managed_lifecycle_cascade_cleanly_and_preserve_siblings() {
        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 2,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "display_name": "GPT 5.4",
                "capabilities": ["chat"],
                "context_window": 128_000,
                "quality_rank": 90
            }],
            "providers": [
                {"provider_id": "prov-a", "name": "Prov A", "scope": "owner"},
                {"provider_id": "prov-b", "name": "Prov B", "scope": "owner"},
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-a", "provider_id": "prov-a", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-b", "provider_id": "prov-b", "enabled": true, "quota_policy": {}},
            ],
            "connections": [
                {"connection_id": "c-a", "provider_access_id": "pa-a", "base_url": "https://a.example/v1", "protocol": "openai", "enabled": true, "extra_headers": {}},
                {"connection_id": "c-b", "provider_access_id": "pa-b", "base_url": "https://b.example/v1", "protocol": "openai", "enabled": true, "extra_headers": {}},
            ],
            "credentials": [
                {
                    "credential_id": "k-a",
                    "provider_access_id": "pa-a",
                    "kind": "api_key",
                    "secret_reference": "mrs_a",
                    "enabled": true,
                    "quota_policy": {},
                    "authorization": {"connection_ids": ["c-a"], "models": [{"creator_id": "openai", "model_id": "gpt-5.4"}]}
                },
                {
                    "credential_id": "k-b",
                    "provider_access_id": "pa-b",
                    "kind": "api_key",
                    "secret_reference": "mrs_b",
                    "enabled": true,
                    "quota_policy": {},
                    "authorization": {"connection_ids": ["c-b"], "models": [{"creator_id": "openai", "model_id": "gpt-5.4"}]}
                },
            ],
            "offerings": [
                {"offering_id": "o-a", "provider_access_id": "pa-a", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["chat"], "context_window": 128_000, "enabled": true},
                {"offering_id": "o-b", "provider_access_id": "pa-b", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["chat"], "context_window": 128_000, "enabled": true},
            ],
            "deployments": [
                {"deployment_id": "d-a", "offering_id": "o-a", "connection_id": "c-a", "wire_model_id": "gpt-5.4", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-b", "offering_id": "o-b", "connection_id": "c-b", "wire_model_id": "gpt-5.4", "identity_confidence": "high", "probe_status": "passed"},
            ]
        });

        let (pruned, removed_refs) = remove_provider_resources(&doc, "prov-a");
        assert_eq!(removed_refs, vec!["mrs_a".to_owned()]);
        assert_eq!(pruned["providers"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["providers"][0]["provider_id"], "prov-b");
        assert_eq!(pruned["connections"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["credentials"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["offerings"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["deployments"].as_array().unwrap().len(), 1);

        assert_eq!(
            unreferenced_secret_references(&pruned, &["mrs_a".into(), "mrs_b".into()]),
            vec!["mrs_a".to_owned()]
        );

        // prepare_managed_provider_deletion normalizes cleanly and bumps revision.
        let deletion = prepare_managed_provider_deletion(
            &doc,
            "prov-a",
            3,
            &crate::model_defaults::ModelDefaultsTable::default(),
            &[],
        )
        .unwrap();
        assert_eq!(deletion["changed"], true);
        assert_eq!(deletion["removed_secret_references"], json!(["mrs_a"]));
        assert_eq!(deletion["candidate"]["revision"], 3);
        assert_eq!(
            deletion["candidate"]["providers"].as_array().unwrap().len(),
            1
        );
    }
}
