//! Pure-Rust bootstrap, pending-provider staging, carried-export parsing,
//! incomplete-legacy-cutover recovery, and credential-secret header repair —
//! ported from `lib/model_routing/bootstrap.py` and `lib/model_routing/carried_import.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::catalog::merge_missing_catalog_entities;
use crate::domain::normalize_document;
use crate::envelope::{
    credential_secret_display_hint, decode_credential_envelope, ENVELOPE_FORMAT,
};
use crate::headers::split_header_secrecy;
use crate::json_util::{
    as_plain_object, canonical_json_string, py_str, py_text_or_empty, py_truthy,
};
use crate::model_defaults::ModelDefaultsTable;
use crate::providers::{build_discovered_provider_bundle, discovered_provider_id};
use crate::rpc::RoutingError;

pub const PENDING_PROVIDER_CONTRACT: &str = "tofu.bootstrap-provider-stage/v1";
pub const CARRIED_CONTRACT_VERSION: &str = "tofu.carried-model-routing/v1";

const PROVIDER_COLLECTIONS: &[&str] = &[
    "providers",
    "provider_accesses",
    "connections",
    "credentials",
    "offerings",
    "deployments",
];

/// Validate a carried model-routing export bundle from UTF-8 JSON text.
pub fn carried_parse_bundle(raw_text: &str) -> Result<Value, RoutingError> {
    let payload: Value = serde_json::from_str(raw_text).map_err(|_| {
        RoutingError::routing("carried provider bundle is not valid JSON")
            .with_kind("carried_model_routing_invalid")
    })?;
    let Some(obj) = as_plain_object(&payload) else {
        return Err(
            RoutingError::routing("carried provider bundle has an unsupported contract")
                .with_kind("carried_model_routing_invalid"),
        );
    };
    if obj.get("contract_version").and_then(Value::as_str) != Some(CARRIED_CONTRACT_VERSION) {
        return Err(
            RoutingError::routing("carried provider bundle has an unsupported contract")
                .with_kind("carried_model_routing_invalid"),
        );
    }
    let Some(_doc) = obj.get("document").and_then(as_plain_object) else {
        return Err(
            RoutingError::routing("carried provider bundle is incomplete")
                .with_kind("carried_model_routing_invalid"),
        );
    };
    let Some(secrets) = obj.get("secrets").and_then(as_plain_object) else {
        return Err(
            RoutingError::routing("carried provider bundle is incomplete")
                .with_kind("carried_model_routing_invalid"),
        );
    };
    for (credential_id, plaintext) in secrets {
        if credential_id.is_empty() || !plaintext.as_str().is_some_and(|s| !s.is_empty()) {
            // Note: Python checks isinstance(credential_id, str) and isinstance(plaintext, str) and bool(plaintext).
            // An empty string credential_id is allowed by isinstance(str); only empty plaintext is rejected.
            if !plaintext.as_str().is_some_and(|s| !s.is_empty()) {
                return Err(RoutingError::routing(
                    "carried provider bundle has an invalid secret entry",
                )
                .with_kind("carried_model_routing_invalid"));
            }
        }
    }
    Ok(payload)
}

/// Normalize a carried bundle's document at revision 0 and plan secret writes.
pub fn carried_prepare_import(
    bundle: &Value,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Value, RoutingError> {
    let bobj = as_plain_object(bundle).ok_or_else(|| {
        RoutingError::routing("carried provider bundle is incomplete")
            .with_kind("carried_model_routing_invalid")
    })?;
    let raw_doc = bobj.get("document").unwrap_or(&Value::Null);
    let secrets = bobj
        .get("secrets")
        .and_then(as_plain_object)
        .ok_or_else(|| {
            RoutingError::routing("carried provider bundle is incomplete")
                .with_kind("carried_model_routing_invalid")
        })?;
    let document = normalize_document(raw_doc, Some(0), defaults, extra_thinking_formats)?;
    let mut secret_writes: Vec<Value> = Vec::new();
    if let Some(creds) = document.get("credentials").and_then(Value::as_array) {
        for cred in creds {
            let Some(cobj) = as_plain_object(cred) else {
                continue;
            };
            let cid = py_text_or_empty(cobj.get("credential_id"));
            let reference = py_text_or_empty(cobj.get("secret_reference"));
            if reference.is_empty() {
                return Err(RoutingError::routing(format!(
                    "carried credential {cid} has no secret reference"
                ))
                .with_kind("carried_model_routing_invalid"));
            }
            let Some(plaintext) = secrets.get(&cid).and_then(Value::as_str) else {
                return Err(RoutingError::routing(format!(
                    "carried credential {cid} has no plaintext in the bundle"
                ))
                .with_kind("carried_model_routing_invalid"));
            };
            secret_writes.push(json!([reference, plaintext]));
        }
    }
    let provider_count = document
        .get("providers")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    Ok(json!({
        "document": document,
        "secret_writes": secret_writes,
        "provider_count": provider_count,
        "secret_count": secrets.len(),
    }))
}

/// Validate a staged bootstrap pending-provider JSON payload.
pub fn bootstrap_parse_pending_provider(raw_text: &str) -> Result<Value, RoutingError> {
    let payload: Value = serde_json::from_str(raw_text).map_err(|_| {
        RoutingError::routing("bootstrap provider draft is not valid JSON")
            .with_kind("bootstrap_provider_invalid")
    })?;
    let Some(obj) = as_plain_object(&payload) else {
        return Err(
            RoutingError::routing("bootstrap provider draft has an unsupported contract")
                .with_kind("bootstrap_provider_invalid"),
        );
    };
    if obj.get("contract_version").and_then(Value::as_str) != Some(PENDING_PROVIDER_CONTRACT) {
        return Err(
            RoutingError::routing("bootstrap provider draft has an unsupported contract")
                .with_kind("bootstrap_provider_invalid"),
        );
    }
    let credential_env = py_text_or_empty(obj.get("credential_env"));
    if !matches!(credential_env.as_str(), "LLM_API_KEYS" | "LLM_API_KEY") {
        return Err(
            RoutingError::routing("bootstrap provider credential_env is not allowed")
                .with_kind("bootstrap_provider_invalid"),
        );
    }
    Ok(payload)
}

/// Build the managed-provider fragment and credential binding for a staged bootstrap draft.
pub fn bootstrap_plan_pending_provider(
    pending: &Value,
    filtered_models: &[Value],
    raw_secret: &str,
) -> Result<Value, RoutingError> {
    let pobj = as_plain_object(pending).ok_or_else(|| {
        RoutingError::routing("bootstrap provider draft has an unsupported contract")
            .with_kind("bootstrap_provider_invalid")
    })?;
    let credential_env = py_text_or_empty(pobj.get("credential_env"));
    if !matches!(credential_env.as_str(), "LLM_API_KEYS" | "LLM_API_KEY") {
        return Err(
            RoutingError::routing("bootstrap provider credential_env is not allowed")
                .with_kind("bootstrap_provider_invalid"),
        );
    }
    let api_key = raw_secret
        .split(',')
        .map(str::trim)
        .find(|part| !part.is_empty())
        .unwrap_or("");
    if api_key.is_empty() {
        return Err(
            RoutingError::routing(format!("bootstrap provider awaits {credential_env}"))
                .with_kind("bootstrap_provider_secret_missing"),
        );
    }
    let base_url = py_text_or_empty(pobj.get("base_url")).trim().to_owned();
    let brand = {
        let b = py_text_or_empty(pobj.get("brand"));
        let trimmed = b.trim();
        if trimmed.is_empty() {
            "generic".to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    let display_name = {
        let n = py_text_or_empty(pobj.get("name"));
        if n.is_empty() {
            "Bootstrap Provider".to_owned()
        } else {
            n
        }
    };
    let protocol = {
        let p = py_text_or_empty(pobj.get("protocol"));
        if p.is_empty() {
            "openai".to_owned()
        } else {
            p
        }
    };
    let provider_id = discovered_provider_id(&brand, &base_url);
    let mut keep_model_ids: Vec<String> = Vec::new();
    let default_model = py_text_or_empty(pobj.get("default_model"));
    if !default_model.is_empty() {
        keep_model_ids.push(default_model);
    }
    if let Some(staged) = pobj.get("models").and_then(Value::as_array) {
        for row in staged {
            if let Some(robj) = as_plain_object(row) {
                if robj.get("catalog_pinned").and_then(Value::as_bool) == Some(true) {
                    let mid = py_text_or_empty(robj.get("model_id"));
                    if !mid.is_empty() {
                        keep_model_ids.push(mid);
                    }
                }
            }
        }
    }
    let models_val = Value::Array(filtered_models.to_vec());
    let bundle = build_discovered_provider_bundle(
        &Value::String(provider_id.clone()),
        &Value::String(display_name),
        &Value::String(brand),
        &Value::String(base_url),
        &models_val,
        &Value::String(protocol),
        &[],
        &keep_model_ids,
    )?;
    let credential_id = bundle
        .get("credentials")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("credential_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let fragment = json!({
        "providers": [bundle["provider"]],
        "provider_accesses": [bundle["provider_access"]],
        "connections": bundle["connections"],
        "credentials": bundle["credentials"],
        "offerings": bundle["offerings"],
        "deployments": bundle["deployments"],
    });
    Ok(json!({
        "provider_id": provider_id,
        "credential_id": credential_id,
        "api_key": api_key,
        "fragment": fragment,
    }))
}

/// Merge a missing-legacy repair plan document onto the current v2 document without losing v2-only providers.
pub fn bootstrap_merge_missing_legacy_plan(
    current_document: &Value,
    plan_document: &Value,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Value, RoutingError> {
    let mut candidate = current_document.clone();
    merge_missing_catalog_entities(&mut candidate, plan_document)?;
    if let (Some(cand_obj), Some(plan_obj)) =
        (candidate.as_object_mut(), as_plain_object(plan_document))
    {
        for &collection in PROVIDER_COLLECTIONS {
            if let Some(extra) = plan_obj.get(collection).and_then(Value::as_array) {
                let target = cand_obj
                    .entry(collection.to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = target.as_array_mut() {
                    arr.extend(extra.iter().cloned());
                }
            }
        }
    }
    normalize_document(&candidate, None, defaults, extra_thinking_formats)
}

/// Filter legacy public and private provider rows absent from an active unmigrated authority.
pub fn bootstrap_filter_missing_legacy(
    current_document: &Value,
    server_config: &Value,
    private_rows: &[Value],
) -> Value {
    let Some(doc) = as_plain_object(current_document) else {
        return Value::Null;
    };
    if py_truthy(doc.get("migration")) {
        return Value::Null;
    }
    let existing_ids: BTreeSet<String> = doc
        .get("providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    r.get("provider_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    let is_missing = |row: &Map<String, Value>| -> bool {
        let legacy_id = {
            let id = py_text_or_empty(row.get("id"));
            if !id.is_empty() {
                id
            } else {
                py_text_or_empty(row.get("key"))
            }
        };
        let trimmed = legacy_id.trim();
        trimmed.is_empty() || !existing_ids.contains(trimmed)
    };

    let missing_public: Vec<Value> = server_config
        .get("providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| as_plain_object(r).is_some_and(is_missing))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let missing_private: Vec<Value> = private_rows
        .iter()
        .filter(|r| as_plain_object(r).is_some_and(is_missing))
        .cloned()
        .collect();

    if missing_public.is_empty() && missing_private.is_empty() {
        return Value::Null;
    }
    let mut repair_config = as_plain_object(server_config).cloned().unwrap_or_default();
    let count = missing_public.len() + missing_private.len();
    repair_config.insert("providers".into(), Value::Array(missing_public));
    json!({
        "repair_config": Value::Object(repair_config),
        "missing_private": missing_private,
        "missing_count": count,
    })
}

/// Plan relocation of inspectable routing headers out of encrypted credential envelopes and hint repair.
pub fn bootstrap_plan_credential_secret_repair(
    document: &Value,
    resolved_secrets: &Map<String, Value>,
) -> Value {
    let empty_map = Map::new();
    let doc = as_plain_object(document).unwrap_or(&empty_map);

    let mut original_headers: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut planned_headers: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    if let Some(conns) = doc.get("connections").and_then(Value::as_array) {
        for row in conns {
            if let Some(obj) = as_plain_object(row) {
                let cid = py_text_or_empty(obj.get("connection_id"));
                let hdrs = obj
                    .get("extra_headers")
                    .and_then(as_plain_object)
                    .cloned()
                    .unwrap_or_default();
                original_headers.insert(cid.clone(), hdrs.clone());
                planned_headers.insert(cid, hdrs);
            }
        }
    }

    let mut hint_updates: Map<String, Value> = Map::new();
    let mut reseal: Vec<Value> = Vec::new();
    let mut moved_headers: usize = 0;

    if let Some(creds) = doc.get("credentials").and_then(Value::as_array) {
        for credential in creds {
            let Some(cobj) = as_plain_object(credential) else {
                continue;
            };
            let reference = py_text_or_empty(cobj.get("secret_reference"));
            if reference.is_empty() {
                continue;
            }
            let Some(plaintext) = resolved_secrets.get(&reference).and_then(Value::as_str) else {
                continue;
            };
            let mut new_plaintext = plaintext.to_owned();
            if let Some(envelope) = decode_credential_envelope(plaintext) {
                let headers: Map<String, Value> = envelope
                    .get("extra_headers")
                    .and_then(as_plain_object)
                    .map(|raw| {
                        raw.iter()
                            .map(|(k, v)| (k.clone(), Value::String(py_str(v))))
                            .collect()
                    })
                    .unwrap_or_default();
                let (envelope_named, plain) = split_header_secrecy(&headers);
                let authorized: Vec<String> = cobj
                    .get("authorization")
                    .and_then(as_plain_object)
                    .and_then(|a| a.get("connection_ids"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(py_str)
                            .filter(|cid| planned_headers.contains_key(cid))
                            .collect()
                    })
                    .unwrap_or_default();
                let movable: Map<String, Value> = if authorized.is_empty() {
                    Map::new()
                } else {
                    plain
                        .iter()
                        .filter(|(name, val)| {
                            authorized.iter().all(|cid| {
                                match planned_headers.get(cid).and_then(|m| m.get(*name)) {
                                    None => true,
                                    Some(existing) => existing == *val,
                                }
                            })
                        })
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                };
                if !movable.is_empty() {
                    let mut kept = envelope_named;
                    for (name, val) in &plain {
                        if !movable.contains_key(name) {
                            kept.insert(name.clone(), val.clone());
                        }
                    }
                    for cid in &authorized {
                        if let Some(target) = planned_headers.get_mut(cid) {
                            for (k, v) in &movable {
                                target.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    moved_headers += movable.len();
                    let next_env = json!({
                        "format": ENVELOPE_FORMAT,
                        "api_key": py_text_or_empty(envelope.get("api_key")),
                        "oauth": py_text_or_empty(envelope.get("oauth")),
                        "extra_headers": Value::Object(kept),
                    });
                    new_plaintext = canonical_json_string(&next_env);
                    reseal.push(json!([reference, new_plaintext]));
                }
            }
            let hint = credential_secret_display_hint(&new_plaintext);
            let existing_hint = py_text_or_empty(cobj.get("key_hint"));
            if hint != existing_hint {
                hint_updates.insert(
                    py_text_or_empty(cobj.get("credential_id")),
                    Value::String(hint),
                );
            }
        }
    }

    let mut header_delta: Map<String, Value> = Map::new();
    for (cid, planned) in planned_headers {
        if original_headers.get(&cid) != Some(&planned) {
            header_delta.insert(cid, Value::Object(planned));
        }
    }

    json!({
        "header_delta": Value::Object(header_delta),
        "hint_updates": Value::Object(hint_updates),
        "reseal": reseal,
        "moved_headers": moved_headers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carried_bundle_validation_rejects_bad_contracts_and_empty_secrets() {
        assert!(carried_parse_bundle("not json").is_err());
        assert!(carried_parse_bundle(r#"{"contract_version":"wrong"}"#).is_err());
        let bad = json!({
            "contract_version": CARRIED_CONTRACT_VERSION,
            "document": {},
            "secrets": {"cred-1": ""}
        });
        assert!(carried_parse_bundle(&bad.to_string()).is_err());
        let ok = json!({
            "contract_version": CARRIED_CONTRACT_VERSION,
            "document": {},
            "secrets": {"cred-1": "sk-test"}
        });
        assert!(carried_parse_bundle(&ok.to_string()).is_ok());
    }

    #[test]
    fn secret_repair_relocates_plain_headers_and_keeps_credential_headers() {
        let doc = json!({
            "connections": [
                {"connection_id": "c1", "extra_headers": {}},
                {"connection_id": "c2", "extra_headers": {"X-Conflict": "existing"}}
            ],
            "credentials": [{
                "credential_id": "k1",
                "secret_reference": "mrs_1",
                "key_hint": "wrong",
                "authorization": {"connection_ids": ["c1", "c2"]}
            }]
        });
        let env = json!({
            "format": ENVELOPE_FORMAT,
            "api_key": "sk-1234567890abcdef",
            "oauth": "",
            "extra_headers": {
                "X-Region": "us-east",
                "X-Conflict": "from-envelope",
                "X-Api-Token": "secret-tok"
            }
        });
        let mut secrets = Map::new();
        secrets.insert("mrs_1".into(), Value::String(env.to_string()));
        let plan = bootstrap_plan_credential_secret_repair(&doc, &secrets);
        assert_eq!(plan["moved_headers"], 1);
        assert_eq!(plan["header_delta"]["c1"]["X-Region"], "us-east");
        assert_eq!(plan["header_delta"]["c2"]["X-Region"], "us-east");
        assert_eq!(plan["header_delta"]["c2"]["X-Conflict"], "existing");
        assert_eq!(plan["reseal"].as_array().unwrap().len(), 1);
        let resealed: Value = serde_json::from_str(plan["reseal"][0][1].as_str().unwrap()).unwrap();
        assert!(resealed["extra_headers"].get("X-Region").is_none());
        assert_eq!(resealed["extra_headers"]["X-Conflict"], "from-envelope");
        assert_eq!(resealed["extra_headers"]["X-Api-Token"], "secret-tok");
        assert!(plan["hint_updates"]["k1"]
            .as_str()
            .unwrap()
            .starts_with("sk-1"));
    }

    #[test]
    fn filter_missing_legacy_skips_migrated_and_keeps_unmigrated() {
        let doc = json!({
            "providers": [{"provider_id": "oauth_codex"}]
        });
        let cfg = json!({
            "providers": [{"id": "oauth_codex"}, {"id": "legacy-a"}]
        });
        let filtered = bootstrap_filter_missing_legacy(&doc, &cfg, &[]);
        assert_eq!(filtered["missing_count"], 1);
        assert_eq!(filtered["repair_config"]["providers"][0]["id"], "legacy-a");

        let migrated = json!({"migration": {"receipt_id": "m1"}, "providers": []});
        assert!(bootstrap_filter_missing_legacy(&migrated, &cfg, &[]).is_null());
    }
}
