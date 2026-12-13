//! Pure-domain subscription account, plan-key credential, and companion API-credit
//! projections, supply reconciliation, bundle identity rekeying, and directory builders.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::cloaking::managed_specs_json;
use crate::error::OAuthError;
use crate::json_util::{
    constant_time_eq, py_is_printable, py_str_or_empty, safe_expiry_f64, sha256_hex,
};
use crate::jwt::account_fingerprint;
use crate::pkce::generate_prefixed_id;
use crate::subscriptions::{
    canonical_subscription_id, companion_api_preset, companion_credit_provider_id,
    resolve_companion_base_url, selectable_tier_names, tier_selections, validate_tier,
    LOCAL_CLI_METHOD, PLAN_KEY_METHOD,
};

pub const ACCOUNT_METHOD: &str = "api_key";
pub const CREDIT_ACCOUNT_METHOD: &str = "api_credit";
pub const ACCOUNT_FIELD: &str = "subscription_accounts";

pub fn account_default_scope(method: &str) -> &'static str {
    if method.trim() == "api_credit" {
        "api_credit"
    } else {
        "primary"
    }
}

pub fn account_id_for_credential(provider: &str, credential_id: &str) -> String {
    let digest =
        sha256_hex(format!("subscription-account\0{provider}\0{credential_id}").as_bytes());
    format!("oa_{}", &digest[..32])
}

pub fn subject_fingerprint(provider: &str, api_key: &str) -> String {
    sha256_hex(format!("{provider}\0{api_key}").as_bytes())
}

pub fn credit_subject_fingerprint(provider: &str, api_key: &str, base_url: &str) -> String {
    let canonical = canonical_subscription_id(provider);
    let normalized_url = base_url.trim().trim_end_matches('/');
    sha256_hex(format!("api_credit\0{canonical}\0{normalized_url}\0{api_key}").as_bytes())
}

pub fn secret_payload(api_key: &str) -> String {
    serde_json::to_string(&json!({
        "format": "tofu.credential-secret/v1",
        "api_key": api_key,
        "oauth": "",
        "extra_headers": {},
    }))
    .unwrap_or_default()
}

pub fn validate_alias(value: Option<&Value>) -> Result<String, OAuthError> {
    let text = match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(other) => other.to_string().trim().to_owned(),
    };
    if text.chars().count() > 128 || (!text.is_empty() && !py_is_printable(&text)) {
        return Err(OAuthError::model_routing("Invalid account alias")
            .with_kind("subscription_account_alias_invalid"));
    }
    Ok(text)
}

pub fn plan_access<'a>(document: &'a Value, provider: &str) -> Option<&'a Map<String, Value>> {
    document
        .as_object()?
        .get("provider_accesses")?
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider))
}

pub fn plan_credentials(document: &Value, provider: &str) -> Vec<Value> {
    let Some(access) = plan_access(document, provider) else {
        return Vec::new();
    };
    let Some(access_id) = access.get("provider_access_id").and_then(Value::as_str) else {
        return Vec::new();
    };
    document
        .as_object()
        .and_then(|d| d.get("credentials"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|row| {
                    row.as_object()
                        .and_then(|o| o.get("provider_access_id"))
                        .and_then(Value::as_str)
                        == Some(access_id)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn credential_authorization(document: &Value, access_id: &str) -> Value {
    let conn_ids: Vec<Value> = document
        .as_object()
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id)
                        && c.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                })
                .filter_map(|c| c.get("connection_id").cloned())
                .collect()
        })
        .unwrap_or_default();

    let mut models: BTreeMap<(String, String), Value> = BTreeMap::new();
    if let Some(offerings) = document
        .as_object()
        .and_then(|d| d.get("offerings"))
        .and_then(Value::as_array)
    {
        for off in offerings.iter().filter_map(Value::as_object) {
            if off.get("provider_access_id").and_then(Value::as_str) != Some(access_id) {
                continue;
            }
            if off.get("identity_state").and_then(Value::as_str) != Some("confirmed")
                || !off.get("enabled").and_then(Value::as_bool).unwrap_or(true)
            {
                continue;
            }
            if let Some(model) = off.get("model").and_then(Value::as_object) {
                let cid = py_str_or_empty(model.get("creator_id"));
                let mid = py_str_or_empty(model.get("model_id"));
                if !cid.is_empty() && !mid.is_empty() {
                    models.insert(
                        (cid.clone(), mid.clone()),
                        json!({"creator_id": cid, "model_id": mid}),
                    );
                }
            }
        }
    }
    json!({
        "connection_ids": conn_ids,
        "models": models.into_values().collect::<Vec<_>>(),
    })
}

pub fn build_credential(
    document: &Value,
    provider: &str,
    credential_id: &str,
    secret_reference: &str,
) -> Result<Value, OAuthError> {
    let Some(access) = plan_access(document, provider) else {
        return Err(
            OAuthError::model_routing("Subscription account is unavailable")
                .with_kind("subscription_account_unavailable"),
        );
    };
    let access_id = access
        .get("provider_access_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!({
        "credential_id": credential_id,
        "provider_access_id": access_id,
        "kind": "api_key",
        "secret_reference": secret_reference,
        "key_hint": "",
        "enabled": true,
        "authorization": credential_authorization(document, access_id),
        "quota_policy": {},
    }))
}

pub fn authored_plan_wires_from_template(template: Option<&Value>) -> Vec<String> {
    let Some(obj) = template.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut authored = BTreeSet::new();
    if let Some(recipes) = obj.get("offering_recipes").and_then(Value::as_array) {
        for recipe in recipes.iter().filter_map(Value::as_object) {
            let mid = py_str_or_empty(recipe.get("model_id")).trim().to_owned();
            if !mid.is_empty() {
                authored.insert(mid);
            }
            if let Some(req_ids) = recipe.get("request_ids").and_then(Value::as_array) {
                for wire in req_ids {
                    let w = py_str_or_empty(Some(wire)).trim().to_owned();
                    if !w.is_empty() {
                        authored.insert(w);
                    }
                }
            }
        }
    }
    authored.into_iter().collect()
}

/// Withdraw plan supply the plan's own listing no longer serves.
/// Returns `(updated_document, withdrawn_sorted)`.
pub fn reconcile_plan_supply(
    document: &Value,
    provider: &str,
    authored_wires: &[String],
    probed_models: &[Value],
) -> (Value, Vec<String>) {
    let Some(access) = plan_access(document, provider) else {
        return (document.clone(), Vec::new());
    };
    let authored: HashSet<&str> = authored_wires.iter().map(String::as_str).collect();
    let probed: HashSet<String> = probed_models
        .iter()
        .filter_map(Value::as_object)
        .map(|row| py_str_or_empty(row.get("model_id")).trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if authored.is_empty() || probed.is_empty() {
        return (document.clone(), Vec::new());
    }
    let access_id = access
        .get("provider_access_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(doc_obj) = document.as_object() else {
        return (document.clone(), Vec::new());
    };

    let mut offerings: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(arr) = doc_obj.get("offerings").and_then(Value::as_array) {
        for row in arr.iter().filter_map(Value::as_object) {
            if row.get("provider_access_id").and_then(Value::as_str) == Some(access_id) {
                if let Some(oid) = row.get("offering_id").and_then(Value::as_str) {
                    offerings.insert(oid.to_owned(), row);
                }
            }
        }
    }
    let mut deployments_by_offering: HashMap<String, Vec<&Map<String, Value>>> = HashMap::new();
    if let Some(arr) = doc_obj.get("deployments").and_then(Value::as_array) {
        for row in arr.iter().filter_map(Value::as_object) {
            if let Some(oid) = row.get("offering_id").and_then(Value::as_str) {
                deployments_by_offering
                    .entry(oid.to_owned())
                    .or_default()
                    .push(row);
            }
        }
    }

    let mut withdrawn: Vec<String> = Vec::new();
    let mut doomed_offerings: HashSet<String> = HashSet::new();
    let mut doomed_deployments: HashSet<String> = HashSet::new();
    let mut withdrawn_models: HashSet<(String, String)> = HashSet::new();

    for (offering_id, offering) in &offerings {
        if offering_id.starts_with("csync-offering-") {
            continue;
        }
        let model = offering.get("model").and_then(Value::as_object);
        let model_id = model
            .and_then(|m| m.get("model_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let pending_id = offering
            .get("pending_model_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let dep_rows = deployments_by_offering
            .get(offering_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let wires: Vec<String> = dep_rows
            .iter()
            .map(|r| py_str_or_empty(r.get("wire_model_id")).trim().to_owned())
            .collect();
        let is_authored = authored.contains(model_id)
            || authored.contains(pending_id)
            || wires.iter().any(|w| authored.contains(w.as_str()));
        if !is_authored {
            continue;
        }
        if !wires.iter().any(|w| probed.contains(w)) {
            doomed_offerings.insert(offering_id.clone());
            let label = if !model_id.is_empty() {
                model_id.to_owned()
            } else if !pending_id.is_empty() {
                pending_id.to_owned()
            } else {
                offering_id.clone()
            };
            withdrawn.push(label);
            if let Some(m) = model {
                let cid = py_str_or_empty(m.get("creator_id"));
                let mid = py_str_or_empty(m.get("model_id"));
                if !cid.is_empty() && !mid.is_empty() {
                    withdrawn_models.insert((cid, mid));
                }
            }
            continue;
        }
        for dep in dep_rows {
            let wire = py_str_or_empty(dep.get("wire_model_id")).trim().to_owned();
            if authored.contains(wire.as_str()) && !probed.contains(&wire) {
                doomed_deployments.insert(py_str_or_empty(dep.get("deployment_id")));
            }
        }
    }

    if doomed_offerings.is_empty() && doomed_deployments.is_empty() {
        return (document.clone(), Vec::new());
    }

    let mut updated = doc_obj.clone();
    if let Some(arr) = updated.get("offerings").and_then(Value::as_array) {
        let kept: Vec<Value> = arr
            .iter()
            .filter(|row| {
                let oid = row
                    .as_object()
                    .map(|o| py_str_or_empty(o.get("offering_id")))
                    .unwrap_or_default();
                !doomed_offerings.contains(&oid)
            })
            .cloned()
            .collect();
        updated.insert("offerings".to_owned(), Value::Array(kept));
    }
    if let Some(arr) = updated.get("deployments").and_then(Value::as_array) {
        let kept: Vec<Value> = arr
            .iter()
            .filter(|row| {
                let oid = row
                    .as_object()
                    .map(|o| py_str_or_empty(o.get("offering_id")))
                    .unwrap_or_default();
                let did = row
                    .as_object()
                    .map(|o| py_str_or_empty(o.get("deployment_id")))
                    .unwrap_or_default();
                !doomed_offerings.contains(&oid) && !doomed_deployments.contains(&did)
            })
            .cloned()
            .collect();
        updated.insert("deployments".to_owned(), Value::Array(kept));
    }
    if !withdrawn_models.is_empty() {
        if let Some(creds) = updated.get_mut("credentials").and_then(Value::as_array_mut) {
            for cred in creds.iter_mut() {
                let Some(cobj) = cred.as_object_mut() else {
                    continue;
                };
                if cobj.get("provider_access_id").and_then(Value::as_str) != Some(access_id) {
                    continue;
                }
                if let Some(auth) = cobj.get_mut("authorization").and_then(Value::as_object_mut) {
                    if let Some(models) = auth.get("models").and_then(Value::as_array) {
                        let kept: Vec<Value> = models
                            .iter()
                            .filter(|grant| {
                                let cid = grant
                                    .as_object()
                                    .map(|g| py_str_or_empty(g.get("creator_id")))
                                    .unwrap_or_default();
                                let mid = grant
                                    .as_object()
                                    .map(|g| py_str_or_empty(g.get("model_id")))
                                    .unwrap_or_default();
                                !withdrawn_models.contains(&(cid, mid))
                            })
                            .cloned()
                            .collect();
                        auth.insert("models".to_owned(), Value::Array(kept));
                    }
                }
            }
        }
    }
    withdrawn.sort();
    (Value::Object(updated), withdrawn)
}

pub fn rekey_bundle_identity(
    bundle: &Value,
    provider_id: &str,
    display_name: &str,
    brand: &str,
    base_url: &str,
) -> Value {
    let mut rekeyed = bundle.as_object().cloned().unwrap_or_default();
    let new_access_id = format!("access_{provider_id}");

    let mut provider_obj = rekeyed
        .get("provider")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    provider_obj.insert(
        "provider_id".to_owned(),
        Value::String(provider_id.to_owned()),
    );
    provider_obj.insert("name".to_owned(), Value::String(display_name.to_owned()));
    provider_obj.insert("scope".to_owned(), Value::String("owner".to_owned()));
    provider_obj.insert("brand".to_owned(), Value::String(brand.to_owned()));
    rekeyed.insert("provider".to_owned(), Value::Object(provider_obj));

    let mut access_obj = rekeyed
        .get("provider_access")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    access_obj.insert(
        "provider_access_id".to_owned(),
        Value::String(new_access_id.clone()),
    );
    access_obj.insert(
        "provider_id".to_owned(),
        Value::String(provider_id.to_owned()),
    );
    access_obj.insert(
        "display_name".to_owned(),
        Value::String(display_name.to_owned()),
    );
    access_obj.insert("enabled".to_owned(), Value::Bool(true));
    rekeyed.insert("provider_access".to_owned(), Value::Object(access_obj));

    let mut conn_map: HashMap<String, String> = HashMap::new();
    let mut new_connections = Vec::new();
    if let Some(conns) = rekeyed.get("connections").and_then(Value::as_array) {
        for (index, conn) in conns.iter().enumerate() {
            let mut updated = conn.as_object().cloned().unwrap_or_default();
            let old_id = py_str_or_empty(updated.get("connection_id"));
            let new_id = format!("conn_{provider_id}_{index}");
            conn_map.insert(old_id, new_id.clone());
            updated.insert("connection_id".to_owned(), Value::String(new_id));
            updated.insert(
                "provider_access_id".to_owned(),
                Value::String(new_access_id.clone()),
            );
            updated.insert("priority".to_owned(), Value::from(100));
            if index == 0 && !base_url.is_empty() {
                updated.insert("base_url".to_owned(), Value::String(base_url.to_owned()));
            }
            new_connections.push(Value::Object(updated));
        }
    }
    rekeyed.insert("connections".to_owned(), Value::Array(new_connections));

    let mut offering_map: HashMap<String, String> = HashMap::new();
    let mut new_offerings = Vec::new();
    if let Some(offs) = rekeyed.get("offerings").and_then(Value::as_array) {
        for (index, off) in offs.iter().enumerate() {
            let mut updated = off.as_object().cloned().unwrap_or_default();
            let old_id = py_str_or_empty(updated.get("offering_id"));
            let new_id = format!("off_{provider_id}_{index}");
            offering_map.insert(old_id, new_id.clone());
            updated.insert("offering_id".to_owned(), Value::String(new_id));
            updated.insert(
                "provider_access_id".to_owned(),
                Value::String(new_access_id.clone()),
            );
            updated.insert("priority".to_owned(), Value::from(100));
            new_offerings.push(Value::Object(updated));
        }
    }
    rekeyed.insert("offerings".to_owned(), Value::Array(new_offerings));

    let mut new_deployments = Vec::new();
    if let Some(deps) = rekeyed.get("deployments").and_then(Value::as_array) {
        for (index, dep) in deps.iter().enumerate() {
            let mut updated = dep.as_object().cloned().unwrap_or_default();
            updated.insert(
                "deployment_id".to_owned(),
                Value::String(format!("dep_{provider_id}_{index}")),
            );
            let old_off = py_str_or_empty(updated.get("offering_id"));
            if let Some(mapped) = offering_map.get(&old_off) {
                updated.insert("offering_id".to_owned(), Value::String(mapped.clone()));
            }
            let old_conn = py_str_or_empty(updated.get("connection_id"));
            if let Some(mapped) = conn_map.get(&old_conn) {
                updated.insert("connection_id".to_owned(), Value::String(mapped.clone()));
            }
            updated.insert("priority".to_owned(), Value::from(100));
            new_deployments.push(Value::Object(updated));
        }
    }
    rekeyed.insert("deployments".to_owned(), Value::Array(new_deployments));
    Value::Object(rekeyed)
}

pub fn plan_account_rows(document: &Value, provider: &str, account_rows: &[Value]) -> Vec<Value> {
    let mut rows_by_cred: HashMap<String, &Map<String, Value>> = HashMap::new();
    for row in account_rows.iter().filter_map(Value::as_object) {
        if row.get("provider").and_then(Value::as_str) == Some(provider) {
            if let Some(cid) = row
                .get("credential_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                rows_by_cred.insert(cid.to_owned(), row);
            }
        }
    }
    let mut accounts: Vec<(bool, String, Value)> = Vec::new();
    for cred in plan_credentials(document, provider) {
        let Some(cobj) = cred.as_object() else {
            continue;
        };
        let credential_id = py_str_or_empty(cobj.get("credential_id"));
        if credential_id.is_empty() {
            continue;
        }
        let metadata = rows_by_cred.get(&credential_id).copied();
        let account_id = metadata
            .and_then(|m| m.get("account_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| account_id_for_credential(provider, &credential_id));
        let alias = metadata
            .map(|m| py_str_or_empty(m.get("alias")))
            .unwrap_or_default();
        let enabled = cobj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let is_default = metadata
            .and_then(|m| m.get("is_default"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let key_hint = py_str_or_empty(cobj.get("key_hint"));
        let projected = json!({
            "account_id": account_id,
            "alias": alias,
            "status": if enabled { "authorized" } else { "disabled" },
            "method": ACCOUNT_METHOD,
            "credential_id": credential_id,
            "is_default": is_default,
            "key_hint": key_hint,
            "expires_at": 0,
        });
        accounts.push((!is_default, account_id, projected));
    }
    accounts.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    accounts.into_iter().map(|(_, _, row)| row).collect()
}

pub fn credential_for_account(document: &Value, provider: &str, account_id: &str) -> Option<Value> {
    plan_credentials(document, provider)
        .into_iter()
        .find(|cred| {
            let cid = cred
                .as_object()
                .map(|c| py_str_or_empty(c.get("credential_id")))
                .unwrap_or_default();
            account_id_for_credential(provider, &cid) == account_id
        })
}

pub fn credit_base_url(document: &Value, provider: &str) -> String {
    let pid = companion_credit_provider_id(provider);
    if pid.is_empty() {
        return String::new();
    }
    let Some(access) = plan_access(document, &pid) else {
        return String::new();
    };
    let Some(access_id) = access.get("provider_access_id").and_then(Value::as_str) else {
        return String::new();
    };
    document
        .as_object()
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().filter_map(Value::as_object).find_map(|c| {
                if c.get("provider_access_id").and_then(Value::as_str) == Some(access_id) {
                    let url = py_str_or_empty(c.get("base_url"));
                    if !url.is_empty() {
                        return Some(url);
                    }
                }
                None
            })
        })
        .unwrap_or_default()
}

pub fn credit_account_rows(document: &Value, provider: &str, account_rows: &[Value]) -> Vec<Value> {
    let canonical = canonical_subscription_id(provider);
    let credit_pid = companion_credit_provider_id(provider);
    let mut rows_by_cred: HashMap<String, &Map<String, Value>> = HashMap::new();
    for row in account_rows.iter().filter_map(Value::as_object) {
        let row_prov = py_str_or_empty(row.get("provider"));
        if canonical_subscription_id(&row_prov) == canonical
            && row.get("method").and_then(Value::as_str) == Some(CREDIT_ACCOUNT_METHOD)
        {
            if let Some(cid) = row
                .get("credential_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                rows_by_cred.insert(cid.to_owned(), row);
            }
        }
    }
    let base_url = credit_base_url(document, provider);
    let mut accounts: Vec<(bool, String, Value)> = Vec::new();
    for cred in plan_credentials(document, &credit_pid) {
        let Some(cobj) = cred.as_object() else {
            continue;
        };
        let credential_id = py_str_or_empty(cobj.get("credential_id"));
        if credential_id.is_empty() {
            continue;
        }
        let metadata = rows_by_cred.get(&credential_id).copied();
        let account_id = metadata
            .and_then(|m| m.get("account_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| account_id_for_credential(&credit_pid, &credential_id));
        let alias = metadata
            .map(|m| py_str_or_empty(m.get("alias")))
            .unwrap_or_default();
        let enabled = cobj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let is_default = metadata
            .and_then(|m| m.get("is_default"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let key_hint = py_str_or_empty(cobj.get("key_hint"));
        let projected = json!({
            "account_id": account_id,
            "alias": alias,
            "status": if enabled { "authorized" } else { "disabled" },
            "method": CREDIT_ACCOUNT_METHOD,
            "credential_id": credential_id,
            "is_default": is_default,
            "key_hint": key_hint,
            "expires_at": 0,
            "base_url": base_url,
        });
        accounts.push((!is_default, account_id, projected));
    }
    accounts.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    accounts.into_iter().map(|(_, _, row)| row).collect()
}

pub fn confirmed_model_count_many(document: &Value, provider_ids: &[String]) -> usize {
    let wanted: HashSet<&str> = provider_ids
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if wanted.is_empty() {
        return 0;
    }
    let Some(doc) = document.as_object() else {
        return 0;
    };
    let access_ids: HashSet<&str> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| {
                    r.get("provider_id")
                        .and_then(Value::as_str)
                        .is_some_and(|p| wanted.contains(p))
                })
                .filter_map(|r| r.get("provider_access_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    if access_ids.is_empty() {
        return 0;
    }
    let mut models: HashSet<(String, String)> = HashSet::new();
    if let Some(offerings) = doc.get("offerings").and_then(Value::as_array) {
        for row in offerings.iter().filter_map(Value::as_object) {
            if !row
                .get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|aid| access_ids.contains(aid))
            {
                continue;
            }
            if row.get("identity_state").and_then(Value::as_str) == Some("confirmed") {
                if let Some(ref_obj) = row.get("model").and_then(Value::as_object) {
                    models.insert((
                        py_str_or_empty(ref_obj.get("creator_id")),
                        py_str_or_empty(ref_obj.get("model_id")),
                    ));
                }
            }
        }
    }
    models.len()
}

/// Project one subscription's account inventory (`SubscriptionAccounts.inventory`).
pub fn project_inventory(
    document: &Value,
    revision: i64,
    provider: &str,
    rows: &[Value],
    is_plan: bool,
    now: f64,
) -> Value {
    let credits = credit_account_rows(document, provider, rows);
    if is_plan {
        let accounts = plan_account_rows(document, provider, rows);
        let default_id = accounts
            .iter()
            .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
            .and_then(|r| r.get("account_id"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut combined = accounts;
        combined.extend(credits);
        return json!({
            "provider": provider,
            "revision": revision,
            "default_account_id": default_id,
            "accounts": combined,
        });
    }
    let mut selected: Value = Value::Null;
    let mut summaries: Vec<(bool, String, Value)> = Vec::new();
    for row in rows.iter().filter_map(Value::as_object) {
        let method = row.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "api_key" || method == "api_credit" {
            continue;
        }
        let account_id = py_str_or_empty(row.get("account_id"));
        let is_default = row
            .get("is_default")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_default {
            selected = Value::String(account_id.clone());
        }
        let local_cli = method == "local_cli";
        let expires_at_val = row.get("expires_at").cloned().unwrap_or(Value::from(0));
        let expires_at = safe_expiry_f64(Some(&expires_at_val));
        let authorized = if local_cli {
            expires_at > 0.0
        } else {
            expires_at > now
        };
        let summary = json!({
            "account_id": account_id,
            "alias": py_str_or_empty(row.get("alias")),
            "status": if authorized { "authorized" } else { "needs_reauth" },
            "method": if local_cli { "local_cli" } else { "oauth" },
            "credential_id": "",
            "is_default": is_default,
            "key_hint": "",
            "expires_at": expires_at_val,
        });
        summaries.push((!is_default, account_id, summary));
    }
    summaries.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut out_accounts: Vec<Value> = summaries.into_iter().map(|(_, _, s)| s).collect();
    if provider == "kimi" {
        let kimi_plan_rows: Vec<Value> = document
            .as_object()
            .and_then(|d| d.get(ACCOUNT_FIELD))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|r| {
                        r.as_object()
                            .and_then(|o| o.get("provider"))
                            .and_then(Value::as_str)
                            == Some("kimi_code")
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let plan_list = plan_account_rows(document, "kimi_code", &kimi_plan_rows);
        if selected.is_null() {
            if let Some(def) = plan_list
                .iter()
                .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
                .and_then(|r| r.get("account_id"))
            {
                selected = def.clone();
            }
        }
        out_accounts.extend(plan_list);
    }
    out_accounts.extend(credits);
    json!({
        "provider": provider,
        "revision": revision,
        "default_account_id": selected,
        "accounts": out_accounts,
    })
}

/// Single-pass O(N) subscription directory projection (`SubscriptionAccounts.directory`).
pub fn project_directory(
    document: &Value,
    revision: i64,
    specs: &[Value],
    oauth_tokens: &Map<String, Value>,
    antigravity_cached_model_count: usize,
    is_personal_tenant: bool,
    now: f64,
) -> Value {
    let selections = tier_selections(document);
    let doc_obj = document.as_object();

    let mut accounts_by_provider: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(arr) = doc_obj
        .and_then(|d| d.get(ACCOUNT_FIELD))
        .and_then(Value::as_array)
    {
        for row in arr {
            if let Some(pk) = row
                .as_object()
                .and_then(|o| o.get("provider"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                accounts_by_provider
                    .entry(pk.to_owned())
                    .or_default()
                    .push(row.clone());
            }
        }
    }

    let mut first_access_by_provider: HashMap<String, String> = HashMap::new();
    let mut access_ids_by_provider: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(arr) = doc_obj
        .and_then(|d| d.get("provider_accesses"))
        .and_then(Value::as_array)
    {
        for access in arr.iter().filter_map(Value::as_object) {
            let pid = py_str_or_empty(access.get("provider_id"));
            let aid = py_str_or_empty(access.get("provider_access_id"));
            if !pid.is_empty() && !aid.is_empty() {
                first_access_by_provider
                    .entry(pid.clone())
                    .or_insert_with(|| aid.clone());
                access_ids_by_provider.entry(pid).or_default().push(aid);
            }
        }
    }

    let mut creds_by_access: HashMap<String, Vec<&Map<String, Value>>> = HashMap::new();
    if let Some(arr) = doc_obj
        .and_then(|d| d.get("credentials"))
        .and_then(Value::as_array)
    {
        for cred in arr.iter().filter_map(Value::as_object) {
            let aid = py_str_or_empty(cred.get("provider_access_id"));
            if !aid.is_empty() {
                creds_by_access.entry(aid).or_default().push(cred);
            }
        }
    }

    let mut base_url_by_access: HashMap<String, String> = HashMap::new();
    if let Some(arr) = doc_obj
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_array)
    {
        for conn in arr.iter().filter_map(Value::as_object) {
            let aid = py_str_or_empty(conn.get("provider_access_id"));
            let url = py_str_or_empty(conn.get("base_url"));
            if !aid.is_empty() && !url.is_empty() {
                base_url_by_access.entry(aid).or_insert(url);
            }
        }
    }

    let mut confirmed_models_by_access: HashMap<String, HashSet<(String, String)>> = HashMap::new();
    if let Some(arr) = doc_obj
        .and_then(|d| d.get("offerings"))
        .and_then(Value::as_array)
    {
        for off in arr.iter().filter_map(Value::as_object) {
            if off.get("identity_state").and_then(Value::as_str) == Some("confirmed") {
                if let Some(ref_obj) = off.get("model").and_then(Value::as_object) {
                    let aid = py_str_or_empty(off.get("provider_access_id"));
                    if !aid.is_empty() {
                        confirmed_models_by_access.entry(aid).or_default().insert((
                            py_str_or_empty(ref_obj.get("creator_id")),
                            py_str_or_empty(ref_obj.get("model_id")),
                        ));
                    }
                }
            }
        }
    }

    let has_creds = |pid: &str| -> bool {
        first_access_by_provider
            .get(pid)
            .and_then(|aid| creds_by_access.get(aid))
            .is_some_and(|v| !v.is_empty())
    };

    let model_count = |pids: &[String]| -> usize {
        let mut models: HashSet<(String, String)> = HashSet::new();
        for pid in pids {
            if pid.is_empty() {
                continue;
            }
            if let Some(aids) = access_ids_by_provider.get(pid) {
                for aid in aids {
                    if let Some(set) = confirmed_models_by_access.get(aid) {
                        models.extend(set.iter().cloned());
                    }
                }
            }
        }
        models.len()
    };

    let managed_specs = managed_specs_json();
    let empty_rows: Vec<Value> = Vec::new();
    let mut subscriptions = Vec::with_capacity(specs.len());

    for spec in specs.iter().filter_map(Value::as_object) {
        let provider_id = py_str_or_empty(spec.get("provider_id"));
        let account_provider = py_str_or_empty(spec.get("account_provider"));
        let namespace = if account_provider.is_empty() {
            provider_id.clone()
        } else {
            account_provider
        };
        let method = py_str_or_empty(spec.get("method"));
        let provider_accounts = accounts_by_provider.get(&namespace).unwrap_or(&empty_rows);
        let primary_accounts: Vec<Value> = provider_accounts
            .iter()
            .filter(|row| {
                row.as_object()
                    .and_then(|o| o.get("method"))
                    .and_then(Value::as_str)
                    != Some("api_credit")
            })
            .cloned()
            .collect();

        let credit_pid = companion_credit_provider_id(&provider_id);
        let preset = companion_api_preset(&provider_id);
        let credit_connected = !credit_pid.is_empty() && has_creds(&credit_pid);
        let credit_projected = if credit_connected {
            credit_account_rows(document, &provider_id, provider_accounts)
        } else {
            Vec::new()
        };
        let credit_ready = credit_projected
            .iter()
            .filter(|r| r.get("status").and_then(Value::as_str) == Some("authorized"))
            .count();
        let credit_model_count = if !credit_pid.is_empty() {
            model_count(std::slice::from_ref(&credit_pid))
        } else {
            0
        };
        let configured_url = first_access_by_provider
            .get(&credit_pid)
            .and_then(|aid| base_url_by_access.get(aid))
            .cloned()
            .unwrap_or_default();
        let default_base_url = py_str_or_empty(preset.get("default_base_url"));
        let effective_url = if configured_url.is_empty() {
            default_base_url.clone()
        } else {
            configured_url
        };

        let api_credit_summary = json!({
            "supported": true,
            "provider_id": credit_pid,
            "label": preset["label"],
            "default_base_url": default_base_url,
            "protocol": preset["protocol"],
            "key_console_url": preset["key_console_url"],
            "requires_custom_base_url": preset["requires_custom_base_url"],
            "configured_base_url": effective_url,
            "connected": credit_connected,
            "account_count": credit_projected.len(),
            "ready_account_count": credit_ready,
            "model_count": credit_model_count,
        });

        let (primary_connected, ready, default_acct, m_count, account_count) = if method
            == LOCAL_CLI_METHOD
        {
            let prim_conn = !primary_accounts.is_empty();
            let rdy = primary_accounts
                .iter()
                .filter(|r| safe_expiry_f64(r.get("expires_at")) > 0.0)
                .count();
            let def = primary_accounts
                .iter()
                .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
                .and_then(|r| r.get("account_id"))
                .cloned()
                .unwrap_or(Value::Null);
            let pids: Vec<String> = if credit_connected {
                vec![credit_pid.clone()]
            } else {
                Vec::new()
            };
            let mut mc = model_count(&pids);
            if provider_id == "antigravity" && rdy > 0 && is_personal_tenant {
                mc += antigravity_cached_model_count;
            }
            (prim_conn, rdy, def, mc, primary_accounts.len())
        } else if method == PLAN_KEY_METHOD {
            let has_plan_creds = has_creds(&provider_id);
            let projected = if has_plan_creds {
                plan_account_rows(document, &provider_id, &primary_accounts)
            } else {
                Vec::new()
            };
            let rdy = projected
                .iter()
                .filter(|r| r.get("status").and_then(Value::as_str) == Some("authorized"))
                .count();
            let def = projected
                .iter()
                .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
                .and_then(|r| r.get("account_id"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut pids = vec![provider_id.clone()];
            if credit_connected {
                pids.push(credit_pid.clone());
            }
            (
                has_plan_creds,
                rdy,
                def,
                model_count(&pids),
                projected.len(),
            )
        } else {
            let token_obj = oauth_tokens.get(&provider_id).and_then(Value::as_object);
            let has_token = token_obj.is_some_and(|t| !t.is_empty());
            let token_expire = token_obj
                .map(|t| safe_expiry_f64(t.get("expire")))
                .unwrap_or(0.0);
            let token_ready = has_token && (token_expire == 0.0 || token_expire > now);
            let mut oauth_ready = 0usize;
            let mut cli_ready = 0usize;
            for row in &primary_accounts {
                let row_method = row
                    .as_object()
                    .and_then(|o| o.get("method"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let exp = safe_expiry_f64(row.get("expires_at"));
                if row_method == "local_cli" {
                    if exp > 0.0 {
                        cli_ready += 1;
                    }
                } else if exp > now {
                    oauth_ready += 1;
                }
            }
            let mut prim_conn = has_token || !primary_accounts.is_empty();
            let mut rdy = oauth_ready + cli_ready;
            if primary_accounts.is_empty() && token_ready {
                rdy = 1;
            }
            let mut def = primary_accounts
                .iter()
                .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
                .and_then(|r| r.get("account_id"))
                .cloned()
                .unwrap_or(Value::Null);
            let managed_id = managed_specs
                .get(&provider_id)
                .and_then(|s| s.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut pids = Vec::new();
            if !managed_id.is_empty() {
                pids.push(managed_id);
            }
            if credit_connected {
                pids.push(credit_pid.clone());
            }
            let mut acct_count = if !primary_accounts.is_empty() {
                primary_accounts.len()
            } else if prim_conn {
                1
            } else {
                0
            };
            if provider_id == "kimi" && has_creds("kimi_code") {
                let kimi_plan_rows = accounts_by_provider.get("kimi_code").unwrap_or(&empty_rows);
                let kimi_plan_projected = plan_account_rows(document, "kimi_code", kimi_plan_rows);
                prim_conn = true;
                rdy += kimi_plan_projected
                    .iter()
                    .filter(|r| r.get("status").and_then(Value::as_str) == Some("authorized"))
                    .count();
                let combined = primary_accounts.len() + kimi_plan_projected.len();
                acct_count = if combined > 0 { combined } else { 1 };
                if def.is_null() {
                    if let Some(d) = kimi_plan_projected
                        .iter()
                        .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
                        .and_then(|r| r.get("account_id"))
                    {
                        def = d.clone();
                    }
                }
                pids.push("kimi_code".to_owned());
            }
            (prim_conn, rdy, def, model_count(&pids), acct_count)
        };

        let connected = primary_connected || credit_connected;
        let selected_tier = selections.get(&provider_id).cloned().unwrap_or(Value::Null);
        subscriptions.push(json!({
            "provider": provider_id,
            "name": spec.get("name").cloned().unwrap_or(Value::String(String::new())),
            "brand": spec.get("brand").cloned().unwrap_or(Value::String(String::new())),
            "method": method,
            "multi_account": spec.get("multi_account").cloned().unwrap_or(Value::Bool(false)),
            "access_methods": spec.get("access_methods").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
            "api_credit": api_credit_summary,
            "connected": connected,
            "account_count": account_count,
            "ready_account_count": ready,
            "default_account_id": default_acct,
            "model_count": m_count,
            "key_console_url": spec.get("key_console_url").cloned().unwrap_or(Value::String(String::new())),
            "terms_url": spec.get("terms_url").cloned().unwrap_or(Value::String(String::new())),
            "selectedTier": selected_tier,
        }));
    }

    json!({
        "revision": revision,
        "subscriptions": subscriptions,
        "tierSelections": Value::Object(selections),
    })
}

/// Select the issued default Codex OAuth account row (`SubscriptionAccounts.issued_default`).
pub fn issued_default_row(
    document: &Value,
    provider: &str,
    namespace: &str,
) -> Result<Option<Value>, OAuthError> {
    if provider != "codex" {
        return Ok(None);
    }
    let rows: Vec<&Map<String, Value>> = document
        .as_object()
        .and_then(|d| d.get(ACCOUNT_FIELD))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| {
                    r.get("provider").and_then(Value::as_str) == Some(namespace)
                        && !matches!(
                            r.get("method").and_then(Value::as_str),
                            Some("api_key" | "api_credit" | "local_cli")
                        )
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return Ok(None);
    }
    let Some(row) = rows
        .into_iter()
        .find(|r| r.get("is_default").and_then(Value::as_bool) == Some(true))
    else {
        return Err(
            OAuthError::model_routing("Subscription account unavailable")
                .with_kind("subscription_account_unavailable"),
        );
    };
    Ok(Some(json!({
        "account_id": py_str_or_empty(row.get("account_id")),
        "secret_reference": py_str_or_empty(row.get("secret_reference")),
    })))
}

/// Select a specific Codex OAuth account row (`SubscriptionAccounts.issued_for_account`).
pub fn issued_for_account_row(
    document: &Value,
    provider: &str,
    namespace: &str,
    account_id: &str,
) -> Result<Value, OAuthError> {
    let missing = || {
        OAuthError::model_routing("Subscription account unavailable")
            .with_kind("subscription_account_unavailable")
    };
    if provider != "codex" {
        return Err(missing());
    }
    let Some(arr) = document
        .as_object()
        .and_then(|d| d.get(ACCOUNT_FIELD))
        .and_then(Value::as_array)
    else {
        return Err(missing());
    };
    let Some(row) = arr.iter().filter_map(Value::as_object).find(|r| {
        r.get("provider").and_then(Value::as_str) == Some(namespace)
            && r.get("account_id").and_then(Value::as_str) == Some(account_id)
            && !matches!(
                r.get("method").and_then(Value::as_str),
                Some("api_key" | "api_credit" | "local_cli")
            )
    }) else {
        return Err(missing());
    };
    Ok(json!({
        "account_id": py_str_or_empty(row.get("account_id")),
        "secret_reference": py_str_or_empty(row.get("secret_reference")),
    }))
}

fn missing_account_err() -> OAuthError {
    OAuthError::model_routing("Subscription account unavailable")
        .with_kind("subscription_account_unavailable")
}

/// Complete an OAuth account flow (`SubscriptionAccounts.complete`).
#[allow(clippy::too_many_arguments)]
pub fn accounts_complete_oauth(
    rows: &[Value],
    namespace: &str,
    account_id: &str,
    reauth: bool,
    method: &str,
    verified_subject: &str,
    expires_at: &Value,
    secret_reference: &str,
) -> Result<Vec<Value>, OAuthError> {
    if verified_subject.is_empty() {
        return Err(missing_account_err());
    }
    let subject = account_fingerprint(verified_subject);
    let mut out: Vec<Value> = rows.to_vec();
    if reauth {
        let Some(row) = out.iter_mut().find_map(|item| {
            let obj = item.as_object_mut()?;
            if obj.get("provider").and_then(Value::as_str) == Some(namespace)
                && obj.get("account_id").and_then(Value::as_str) == Some(account_id)
            {
                Some(obj)
            } else {
                None
            }
        }) else {
            return Err(missing_account_err());
        };
        let existing_fp = row
            .get("subject_fingerprint")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !constant_time_eq(existing_fp.as_bytes(), subject.as_bytes()) {
            return Err(missing_account_err());
        }
        row.insert("expires_at".to_owned(), expires_at.clone());
        row.insert(
            "secret_reference".to_owned(),
            Value::String(secret_reference.to_owned()),
        );
    } else {
        let dup = out.iter().filter_map(Value::as_object).any(|r| {
            r.get("provider").and_then(Value::as_str) == Some(namespace)
                && r.get("subject_fingerprint").and_then(Value::as_str) == Some(subject.as_str())
        });
        if dup {
            return Err(
                OAuthError::model_routing("Subscription account already linked")
                    .with_kind("subscription_account_exists"),
            );
        }
        out.push(json!({
            "provider": namespace,
            "account_id": account_id,
            "subject_fingerprint": subject,
            "alias": "",
            "is_default": false,
            "secret_reference": secret_reference,
            "method": method,
            "credential_id": "",
            "expires_at": expires_at,
        }));
    }
    Ok(out)
}

/// Bind or update a verified local CLI profile row (`SubscriptionAccounts.bind_local_cli`).
pub fn accounts_bind_local_cli(
    rows: &[Value],
    namespace: &str,
    verified_subject: &str,
    verified_at: f64,
) -> Result<Value, OAuthError> {
    if verified_subject.is_empty() || !verified_at.is_finite() || verified_at <= 0.0 {
        return Err(missing_account_err());
    }
    let subject = account_fingerprint(verified_subject);
    let mut out: Vec<Value> = rows.to_vec();
    if let Some(row) = out.iter_mut().find_map(|item| {
        let obj = item.as_object_mut()?;
        if obj.get("provider").and_then(Value::as_str) == Some(namespace)
            && obj.get("method").and_then(Value::as_str) == Some("local_cli")
        {
            Some(obj)
        } else {
            None
        }
    }) {
        row.insert("subject_fingerprint".to_owned(), Value::String(subject));
        row.insert("expires_at".to_owned(), json!(verified_at));
        row.insert("is_default".to_owned(), Value::Bool(true));
        let aid = py_str_or_empty(row.get("account_id"));
        return Ok(json!({"rows": out, "account_id": aid}));
    }
    let aid = generate_prefixed_id("oa_", 16)?;
    out.push(json!({
        "provider": namespace,
        "account_id": aid,
        "subject_fingerprint": subject,
        "secret_reference": "",
        "alias": "",
        "is_default": true,
        "expires_at": verified_at,
        "method": "local_cli",
        "credential_id": "",
    }));
    Ok(json!({"rows": out, "account_id": aid}))
}

/// Clear local CLI account rows (`SubscriptionAccounts.clear_local_cli`).
pub fn accounts_clear_local_cli(rows: &[Value], namespace: &str) -> Value {
    let remaining: Vec<Value> = rows
        .iter()
        .filter(|item| {
            let Some(obj) = item.as_object() else {
                return true;
            };
            obj.get("provider").and_then(Value::as_str) != Some(namespace)
                || obj.get("method").and_then(Value::as_str) != Some("local_cli")
        })
        .cloned()
        .collect();
    let changed = remaining.len() != rows.len();
    json!({"rows": remaining, "changed": changed})
}

/// Check duplicate subject fingerprint against existing rows and legacy plan subjects.
pub fn accounts_check_duplicate_subject(
    rows: &[Value],
    subject: &str,
    exclude_account_id: Option<&str>,
    legacy_subjects: &[String],
    is_credit: bool,
) -> Result<(), OAuthError> {
    let dup_row = rows.iter().filter_map(Value::as_object).any(|r| {
        r.get("subject_fingerprint").and_then(Value::as_str) == Some(subject)
            && exclude_account_id
                .is_none_or(|ex| r.get("account_id").and_then(Value::as_str) != Some(ex))
    });
    let dup_legacy = legacy_subjects.iter().any(|s| s == subject);
    if dup_row || dup_legacy {
        let msg = if is_credit {
            "Companion API credit key already linked"
        } else {
            "Subscription account already linked"
        };
        return Err(OAuthError::model_routing(msg).with_kind("subscription_account_exists"));
    }
    Ok(())
}

/// Attach a newly staged plan or companion API-credit credential & account row.
#[allow(clippy::too_many_arguments)]
pub fn accounts_apply_plan_add(
    document: &Value,
    rows: &[Value],
    provider: &str,
    namespace: &str,
    subject: &str,
    alias: Option<&Value>,
    credential_id: &str,
    secret_reference: &str,
    key_hint: &str,
    is_credit: bool,
) -> Result<Value, OAuthError> {
    let clean_alias = validate_alias(alias)?;
    let target_pid = if is_credit {
        companion_credit_provider_id(provider)
    } else {
        provider.to_owned()
    };
    let mut cred = build_credential(document, &target_pid, credential_id, secret_reference)?;
    if let Some(obj) = cred.as_object_mut() {
        obj.insert("key_hint".to_owned(), Value::String(key_hint.to_owned()));
    }
    let mut doc = document.clone();
    if let Some(creds) = doc
        .as_object_mut()
        .and_then(|d| d.get_mut("credentials"))
        .and_then(Value::as_array_mut)
    {
        creds.push(cred);
    }
    let account_id = account_id_for_credential(&target_pid, credential_id);
    let method = if is_credit {
        CREDIT_ACCOUNT_METHOD
    } else {
        ACCOUNT_METHOD
    };
    let scope = account_default_scope(method);
    let has_default = rows.iter().filter_map(Value::as_object).any(|r| {
        r.get("is_default").and_then(Value::as_bool) == Some(true)
            && account_default_scope(r.get("method").and_then(Value::as_str).unwrap_or("")) == scope
    });
    let mut out_rows = rows.to_vec();
    out_rows.push(json!({
        "provider": namespace,
        "account_id": account_id,
        "subject_fingerprint": subject,
        "secret_reference": "",
        "alias": clean_alias,
        "is_default": !has_default,
        "expires_at": 0,
        "method": method,
        "credential_id": credential_id,
    }));
    Ok(json!({
        "document": doc,
        "rows": out_rows,
        "account_id": account_id,
    }))
}

/// Apply rekey mutation for a plan or companion API-credit credential & row.
#[allow(clippy::too_many_arguments)]
pub fn accounts_apply_plan_rekey(
    document: &Value,
    rows: &[Value],
    provider: &str,
    namespace: &str,
    account_id: &str,
    credential_id: &str,
    subject: &str,
    alias: Option<&Value>,
    has_alias: bool,
    secret_reference: &str,
    key_hint: &str,
    is_credit: bool,
    effective_base_url: Option<&str>,
) -> Result<Value, OAuthError> {
    let mut doc = document.clone();
    if is_credit {
        if let Some(url) = effective_base_url.filter(|s| !s.is_empty()) {
            doc = update_credit_base_url_in_document(&doc, provider, url);
        }
    }
    let mut out_rows = rows.to_vec();
    let method = if is_credit {
        CREDIT_ACCOUNT_METHOD
    } else {
        ACCOUNT_METHOD
    };
    let row_idx = out_rows
        .iter()
        .position(|r| r.get("account_id").and_then(Value::as_str) == Some(account_id));
    let idx = match row_idx {
        Some(i) => i,
        None => {
            out_rows.push(json!({
                "provider": namespace,
                "account_id": account_id,
                "subject_fingerprint": subject,
                "secret_reference": "",
                "alias": "",
                "is_default": false,
                "expires_at": 0,
                "method": method,
                "credential_id": credential_id,
            }));
            out_rows.len() - 1
        }
    };
    if let Some(row_obj) = out_rows[idx].as_object_mut() {
        if has_alias {
            row_obj.insert("alias".to_owned(), Value::String(validate_alias(alias)?));
        }
        row_obj.insert(
            "subject_fingerprint".to_owned(),
            Value::String(subject.to_owned()),
        );
    }
    let mut old_reference = String::new();
    if let Some(creds) = doc
        .as_object_mut()
        .and_then(|d| d.get_mut("credentials"))
        .and_then(Value::as_array_mut)
    {
        if let Some(cred_obj) = creds
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .find(|c| c.get("credential_id").and_then(Value::as_str) == Some(credential_id))
        {
            old_reference = py_str_or_empty(cred_obj.get("secret_reference"));
            cred_obj.insert(
                "secret_reference".to_owned(),
                Value::String(secret_reference.to_owned()),
            );
            cred_obj.insert("key_hint".to_owned(), Value::String(key_hint.to_owned()));
        }
    }
    Ok(json!({
        "document": doc,
        "rows": out_rows,
        "old_reference": old_reference,
    }))
}

/// Apply rename/default/remove across credit, plan, and OAuth account branches.
#[allow(clippy::too_many_arguments)]
pub fn accounts_apply_update(
    document: &Value,
    rows: &[Value],
    provider: &str,
    namespace: &str,
    account_id: &str,
    action: &str,
    alias: Option<&Value>,
    branch: &str,
    credential: Option<&Map<String, Value>>,
    legacy_subject: Option<&str>,
) -> Result<Value, OAuthError> {
    if !matches!(action, "rename" | "default" | "remove") {
        return Err(OAuthError::value_error(
            "Unknown subscription account command",
        ));
    }
    let mut out_rows = rows.to_vec();
    let mut out_doc: Option<Value> = None;
    let mut cleanup: Vec<String> = Vec::new();
    let mut remove_provider_id: Option<String> = None;

    if branch == "credit" || branch == "plan" {
        let Some(cred) = credential else {
            return Err(missing_account_err());
        };
        let cred_id = py_str_or_empty(cred.get("credential_id"));
        let is_credit = branch == "credit";
        let method = if is_credit {
            CREDIT_ACCOUNT_METHOD
        } else {
            ACCOUNT_METHOD
        };
        let scope = account_default_scope(method);

        if action == "rename" || action == "default" {
            let row_idx = out_rows
                .iter()
                .position(|r| r.get("account_id").and_then(Value::as_str) == Some(account_id));
            let idx = match row_idx {
                Some(i) => i,
                None => {
                    out_rows.push(json!({
                        "provider": namespace,
                        "account_id": account_id,
                        "subject_fingerprint": legacy_subject.unwrap_or(""),
                        "secret_reference": "",
                        "alias": "",
                        "is_default": false,
                        "expires_at": 0,
                        "method": method,
                        "credential_id": cred_id,
                    }));
                    out_rows.len() - 1
                }
            };
            if action == "rename" {
                let clean = validate_alias(alias)?;
                if let Some(obj) = out_rows[idx].as_object_mut() {
                    obj.insert("alias".to_owned(), Value::String(clean));
                }
            } else {
                let target_provider = out_rows[idx]
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or(namespace)
                    .to_owned();
                for (i, item) in out_rows.iter_mut().enumerate() {
                    if let Some(obj) = item.as_object_mut() {
                        if obj.get("provider").and_then(Value::as_str)
                            == Some(target_provider.as_str())
                            && account_default_scope(
                                obj.get("method").and_then(Value::as_str).unwrap_or(""),
                            ) == scope
                        {
                            obj.insert("is_default".to_owned(), Value::Bool(i == idx));
                        }
                    }
                }
            }
        } else {
            let mut doc = document.clone();
            if let Some(creds) = doc
                .as_object_mut()
                .and_then(|d| d.get_mut("credentials"))
                .and_then(Value::as_array_mut)
            {
                creds.retain(|c| {
                    c.get("credential_id").and_then(Value::as_str) != Some(cred_id.as_str())
                });
            }
            out_rows.retain(|r| r.get("account_id").and_then(Value::as_str) != Some(account_id));
            let sec_ref = py_str_or_empty(cred.get("secret_reference"));
            if !sec_ref.is_empty() {
                cleanup.push(sec_ref);
            }
            let target_pid = if is_credit {
                companion_credit_provider_id(provider)
            } else {
                provider.to_owned()
            };
            if plan_credentials(&doc, &target_pid).is_empty() {
                remove_provider_id = Some(target_pid);
                if !is_credit {
                    out_rows.retain(|r| {
                        r.get("provider").and_then(Value::as_str) != Some(namespace)
                            || r.get("method").and_then(Value::as_str)
                                == Some(CREDIT_ACCOUNT_METHOD)
                    });
                }
            }
            out_doc = Some(doc);
        }
        return Ok(json!({
            "document": out_doc,
            "rows": out_rows,
            "cleanup_references": cleanup,
            "remove_provider_id": remove_provider_id,
        }));
    }

    // OAuth branch
    let Some(idx) = out_rows.iter().position(|r| {
        r.get("provider").and_then(Value::as_str) == Some(namespace)
            && r.get("account_id").and_then(Value::as_str) == Some(account_id)
    }) else {
        return Err(missing_account_err());
    };
    if matches!(
        out_rows[idx].get("method").and_then(Value::as_str),
        Some("api_key" | "api_credit")
    ) {
        return Err(missing_account_err());
    }
    if action == "rename" {
        let clean = validate_alias(alias)?;
        if let Some(obj) = out_rows[idx].as_object_mut() {
            obj.insert("alias".to_owned(), Value::String(clean));
        }
    } else if action == "default" {
        let target_provider = out_rows[idx]
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(namespace)
            .to_owned();
        for (i, item) in out_rows.iter_mut().enumerate() {
            if let Some(obj) = item.as_object_mut() {
                if obj.get("provider").and_then(Value::as_str) == Some(target_provider.as_str())
                    && account_default_scope(
                        obj.get("method").and_then(Value::as_str).unwrap_or(""),
                    ) == "primary"
                {
                    obj.insert("is_default".to_owned(), Value::Bool(i == idx));
                }
            }
        }
    } else {
        out_rows.remove(idx);
    }
    Ok(json!({
        "document": Value::Null,
        "rows": out_rows,
        "cleanup_references": cleanup,
        "remove_provider_id": Value::Null,
    }))
}

/// Bind an OAuth account row (`SubscriptionAccounts.bind`).
pub fn accounts_bind_row(
    rows: &[Value],
    namespace: &str,
    account_id: Option<&str>,
) -> Result<Value, OAuthError> {
    let target_id: String = match account_id {
        Some(aid) => aid.to_owned(),
        None => rows
            .iter()
            .filter_map(Value::as_object)
            .find(|r| {
                r.get("provider").and_then(Value::as_str) == Some(namespace)
                    && r.get("is_default").and_then(Value::as_bool) == Some(true)
                    && !matches!(
                        r.get("method").and_then(Value::as_str),
                        Some("api_key" | "api_credit" | "local_cli")
                    )
            })
            .and_then(|r| r.get("account_id").and_then(Value::as_str))
            .map(str::to_owned)
            .ok_or_else(missing_account_err)?,
    };
    let Some(row) = rows.iter().filter_map(Value::as_object).find(|r| {
        r.get("provider").and_then(Value::as_str) == Some(namespace)
            && r.get("account_id").and_then(Value::as_str) == Some(target_id.as_str())
    }) else {
        return Err(missing_account_err());
    };
    if matches!(
        row.get("method").and_then(Value::as_str),
        Some("api_key" | "api_credit" | "local_cli")
    ) {
        return Err(missing_account_err());
    }
    Ok(json!({
        "account_id": target_id,
        "secret_reference": py_str_or_empty(row.get("secret_reference")),
    }))
}

/// Reject one exact OAuth credential generation (`SubscriptionAccounts.reject_generation`).
pub fn accounts_reject_generation(
    rows: &[Value],
    namespace: &str,
    account_id: &str,
    secret_reference: &str,
) -> Result<Value, OAuthError> {
    let mut out = rows.to_vec();
    let Some(row) = out.iter_mut().find_map(|item| {
        let obj = item.as_object_mut()?;
        if obj.get("provider").and_then(Value::as_str) == Some(namespace)
            && obj.get("account_id").and_then(Value::as_str) == Some(account_id)
        {
            Some(obj)
        } else {
            None
        }
    }) else {
        return Err(missing_account_err());
    };
    if row.get("secret_reference").and_then(Value::as_str) != Some(secret_reference)
        || safe_expiry_f64(row.get("expires_at")) == 0.0
    {
        return Ok(json!({"rows": out, "changed": false}));
    }
    row.insert("expires_at".to_owned(), Value::from(0));
    Ok(json!({"rows": out, "changed": true}))
}

/// Revalidate one exact OAuth credential generation (`SubscriptionAccounts.revalidate`).
pub fn accounts_revalidate_row(
    rows: &[Value],
    namespace: &str,
    account_id: &str,
    secret_reference: &str,
    now: f64,
) -> Result<String, OAuthError> {
    let Some(row) = rows.iter().filter_map(Value::as_object).find(|r| {
        r.get("provider").and_then(Value::as_str) == Some(namespace)
            && r.get("account_id").and_then(Value::as_str) == Some(account_id)
    }) else {
        return Err(missing_account_err());
    };
    if row.get("secret_reference").and_then(Value::as_str) != Some(secret_reference)
        || safe_expiry_f64(row.get("expires_at")) <= now
    {
        return Err(missing_account_err());
    }
    Ok(py_str_or_empty(row.get("subject_fingerprint")))
}

/// Apply subscription tier selection or explicit clear (`select_tier` / `clear_tier`).
pub fn accounts_apply_tier_change(
    document: &Value,
    provider: &str,
    tier: Option<&str>,
    is_clear: bool,
) -> Result<Value, OAuthError> {
    let mut selections = tier_selections(document);
    if is_clear {
        selectable_tier_names(provider)?;
        if matches!(selections.get(provider), Some(Value::Null)) {
            return Ok(json!({"changed": false, "selections": Value::Object(selections)}));
        }
        selections.insert(provider.to_owned(), Value::Null);
        return Ok(json!({"changed": true, "selections": Value::Object(selections)}));
    }
    let valid = validate_tier(provider, tier)?;
    if selections.get(provider).and_then(Value::as_str) == Some(valid.as_str()) {
        return Ok(json!({"changed": false, "selections": Value::Object(selections)}));
    }
    selections.insert(provider.to_owned(), Value::String(valid));
    Ok(json!({"changed": true, "selections": Value::Object(selections)}))
}

/// Resolve companion API credit base URL with typed `ModelRoutingError` mapping.
pub fn resolve_credit_base_url_checked(
    provider: &str,
    base_url: Option<&str>,
    with_field: bool,
) -> Result<String, OAuthError> {
    match resolve_companion_base_url(provider, base_url) {
        Ok(url) => Ok(url),
        Err(err) => {
            let is_req = err.message() == "base_url_required";
            let (msg, kind) = if is_req {
                (
                    if with_field {
                        "A companion API base URL is required for this subscription"
                    } else {
                        "This subscription requires a custom API Base URL."
                    },
                    "subscription_account_base_url_required",
                )
            } else {
                (
                    if with_field {
                        "Invalid companion API base URL"
                    } else {
                        "API Base URL must be a valid http(s) URL."
                    },
                    "subscription_account_base_url_invalid",
                )
            };
            let mut out = OAuthError::model_routing(msg).with_kind(kind);
            if with_field {
                out = out.with_field("base_url");
            }
            Err(out)
        }
    }
}

/// Append a compiled plan or companion-credit provider bundle onto a caller document.
pub fn apply_bundle_to_document(
    document: &Value,
    bundle: &Value,
    set_credit_priority: bool,
) -> Value {
    let mut doc = document.clone();
    let Some(doc_obj) = doc.as_object_mut() else {
        return json!({"document": doc, "provider_access_id": ""});
    };
    let Some(b_obj) = bundle.as_object() else {
        return json!({"document": doc, "provider_access_id": ""});
    };
    if let Some(p) = b_obj.get("provider") {
        if let Some(arr) = doc_obj.get_mut("providers").and_then(Value::as_array_mut) {
            arr.push(p.clone());
        }
    }
    let mut access_id = String::new();
    if let Some(pa) = b_obj.get("provider_access") {
        access_id = py_str_or_empty(pa.get("provider_access_id"));
        if let Some(arr) = doc_obj
            .get_mut("provider_accesses")
            .and_then(Value::as_array_mut)
        {
            arr.push(pa.clone());
        }
    }
    for key in ["connections", "offerings", "deployments"] {
        if let Some(items) = b_obj.get(key).and_then(Value::as_array) {
            if let Some(target) = doc_obj.get_mut(key).and_then(Value::as_array_mut) {
                for item in items {
                    let mut cloned = item.clone();
                    if set_credit_priority {
                        if let Some(obj) = cloned.as_object_mut() {
                            obj.insert("priority".to_owned(), Value::from(100));
                        }
                    }
                    target.push(cloned);
                }
            }
        }
    }
    json!({"document": doc, "provider_access_id": access_id})
}

/// Update the first companion API credit connection's `base_url` in a document.
pub fn update_credit_base_url_in_document(
    document: &Value,
    provider: &str,
    base_url: &str,
) -> Value {
    let mut doc = document.clone();
    if base_url.is_empty() {
        return doc;
    }
    let pid = companion_credit_provider_id(provider);
    if pid.is_empty() {
        return doc;
    }
    let Some(access_id) = plan_access(&doc, &pid)
        .and_then(|a| a.get("provider_access_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return doc;
    };
    let normalized = base_url.trim_end_matches('/').to_owned();
    if let Some(conns) = doc
        .as_object_mut()
        .and_then(|d| d.get_mut("connections"))
        .and_then(Value::as_array_mut)
    {
        for conn in conns.iter_mut().filter_map(Value::as_object_mut) {
            if conn.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str()) {
                conn.insert("base_url".to_owned(), Value::String(normalized));
                break;
            }
        }
    }
    doc
}

/// Return ordered connected plan provider IDs from a routing document.
pub fn connected_plan_targets(document: &Value, plan_provider_ids: &[String]) -> Vec<String> {
    let connected: HashSet<&str> = document
        .as_object()
        .and_then(|d| d.get("provider_accesses"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter_map(|r| r.get("provider_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    plan_provider_ids
        .iter()
        .filter(|pid| connected.contains(pid.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_id_and_subject_fingerprints_are_deterministic() {
        let id = account_id_for_credential("opencode_go", "cred_123");
        assert!(id.starts_with("oa_"));
        assert_eq!(id.len(), 35);
        assert_eq!(id, account_id_for_credential("opencode_go", "cred_123"));
        assert_eq!(subject_fingerprint("opencode_go", "sk-test").len(), 64);
        assert_eq!(
            credit_subject_fingerprint("oauth_codex", "sk-test", "https://api.openai.com/v1/"),
            credit_subject_fingerprint("codex", "sk-test", "https://api.openai.com/v1")
        );
    }

    #[test]
    fn alias_validation_rejects_control_chars_and_oversized() {
        assert_eq!(validate_alias(Some(&json!("  Work  "))).unwrap(), "Work");
        assert_eq!(validate_alias(None).unwrap(), "");
        assert_eq!(validate_alias(Some(&json!(null))).unwrap(), "");

        let ctrl_err = validate_alias(Some(&json!("bad\nalias"))).unwrap_err();
        assert_eq!(ctrl_err.error_type(), "ModelRoutingError");
        assert_eq!(ctrl_err.message(), "Invalid account alias");
        assert_eq!(
            ctrl_err.to_response_map().get("kind"),
            Some(&json!("subscription_account_alias_invalid"))
        );

        let long = "a".repeat(129);
        let long_err = validate_alias(Some(&Value::String(long))).unwrap_err();
        assert_eq!(long_err.error_type(), "ModelRoutingError");
        assert_eq!(
            long_err.to_response_map().get("kind"),
            Some(&json!("subscription_account_alias_invalid"))
        );
    }

    fn sample_plan_document() -> Value {
        json!({
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go"},
                {"provider_id": "sub_credit_opencode_go", "name": "OpenCode Zen API"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_plan", "provider_id": "opencode_go"},
                {"provider_access_id": "pa_credit", "provider_id": "sub_credit_opencode_go"}
            ],
            "connections": [
                {"connection_id": "c_plan", "provider_access_id": "pa_plan", "enabled": true, "base_url": "https://opencode.ai/go/v1"},
                {"connection_id": "c_plan_off", "provider_access_id": "pa_plan", "enabled": false, "base_url": "https://disabled.invalid"},
                {"connection_id": "c_credit", "provider_access_id": "pa_credit", "enabled": true, "base_url": "https://opencode.ai/zen/v1"}
            ],
            "offerings": [
                {
                    "offering_id": "off_confirmed",
                    "provider_access_id": "pa_plan",
                    "identity_state": "confirmed",
                    "enabled": true,
                    "model": {"creator_id": "openai", "model_id": "gpt-5"}
                },
                {
                    "offering_id": "off_draft",
                    "provider_access_id": "pa_plan",
                    "identity_state": "draft",
                    "enabled": true,
                    "model": {"creator_id": "openai", "model_id": "gpt-draft"}
                },
                {
                    "offering_id": "off_removed",
                    "provider_access_id": "pa_plan",
                    "identity_state": "confirmed",
                    "enabled": true,
                    "model": {"creator_id": "anthropic", "model_id": "claude-retired"}
                }
            ],
            "deployments": [
                {"deployment_id": "dep_1", "offering_id": "off_confirmed", "connection_id": "c_plan", "wire_model_id": "gpt-5"},
                {"deployment_id": "dep_2", "offering_id": "off_removed", "connection_id": "c_plan", "wire_model_id": "claude-retired"}
            ],
            "credentials": [],
            "subscription_accounts": []
        })
    }

    #[test]
    fn oauth_account_lifecycle_duplicates_reauth_rejection_and_revalidation() {
        let rows: Vec<Value> = Vec::new();
        // Linking a fresh OAuth account records deterministic subject fingerprint.
        let rows = accounts_complete_oauth(
            &rows,
            "codex",
            "oa_1",
            false,
            "oauth",
            "acct-subject-1",
            &json!(2000.0),
            "sec_ref_1",
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["account_id"], "oa_1");
        assert_eq!(rows[0]["secret_reference"], "sec_ref_1");

        // Linking the same subject again is refused with subscription_account_exists.
        let dup_err = accounts_complete_oauth(
            &rows,
            "codex",
            "oa_2",
            false,
            "oauth",
            "acct-subject-1",
            &json!(2500.0),
            "sec_ref_2",
        )
        .unwrap_err();
        assert_eq!(
            dup_err.to_response_map().get("kind"),
            Some(&json!("subscription_account_exists"))
        );

        // Reauth with a DIFFERENT subject fails closed with subscription_account_unavailable!
        let wrong_sub = accounts_complete_oauth(
            &rows,
            "codex",
            "oa_1",
            true,
            "oauth",
            "acct-subject-other",
            &json!(3000.0),
            "sec_ref_3",
        )
        .unwrap_err();
        assert_eq!(
            wrong_sub.to_response_map().get("kind"),
            Some(&json!("subscription_account_unavailable"))
        );

        // Reauth with matching subject rotates secret_reference and expires_at.
        let rows = accounts_complete_oauth(
            &rows,
            "codex",
            "oa_1",
            true,
            "oauth",
            "acct-subject-1",
            &json!(3000.0),
            "sec_ref_gen2",
        )
        .unwrap();
        assert_eq!(rows[0]["secret_reference"], "sec_ref_gen2");
        assert_eq!(rows[0]["expires_at"], 3000.0);

        // Mark oa_1 as default, then verify bind + revalidate + reject_generation.
        let updated = accounts_apply_update(
            &json!({}),
            &rows,
            "codex",
            "codex",
            "oa_1",
            "default",
            None,
            "oauth",
            None,
            None,
        )
        .unwrap();
        let rows = updated["rows"].as_array().unwrap().clone();
        assert_eq!(rows[0]["is_default"], true);

        let bound = accounts_bind_row(&rows, "codex", None).unwrap();
        assert_eq!(bound["account_id"], "oa_1");
        assert_eq!(bound["secret_reference"], "sec_ref_gen2");

        // Revalidate accepts matching active generation, rejects wrong generation or expired.
        let fp = accounts_revalidate_row(&rows, "codex", "oa_1", "sec_ref_gen2", 2999.0).unwrap();
        assert_eq!(fp, account_fingerprint("acct-subject-1"));
        assert_eq!(
            accounts_revalidate_row(&rows, "codex", "oa_1", "sec_ref_old", 2999.0)
                .unwrap_err()
                .to_response_map()
                .get("kind"),
            Some(&json!("subscription_account_unavailable"))
        );
        assert_eq!(
            accounts_revalidate_row(&rows, "codex", "oa_1", "sec_ref_gen2", 3000.0)
                .unwrap_err()
                .to_response_map()
                .get("kind"),
            Some(&json!("subscription_account_unavailable"))
        );

        // Reject generation ignores stale reference, zeroes expires_at on matching reference.
        let stale_rej = accounts_reject_generation(&rows, "codex", "oa_1", "sec_ref_1").unwrap();
        assert_eq!(stale_rej["changed"], false);
        let active_rej =
            accounts_reject_generation(&rows, "codex", "oa_1", "sec_ref_gen2").unwrap();
        assert_eq!(active_rej["changed"], true);
        assert_eq!(active_rej["rows"][0]["expires_at"], 0);
    }

    #[test]
    fn plan_and_credit_accounts_lifecycle_rekey_reconcile_and_selection() {
        let doc = sample_plan_document();
        let rows: Vec<Value> = Vec::new();

        // Adding first plan credential automatically marks it default and authorizes only
        // enabled connections + confirmed offerings.
        let added = accounts_apply_plan_add(
            &doc,
            &rows,
            "opencode_go",
            "opencode_go",
            "subj_1",
            Some(&json!("Primary")),
            "cred_1",
            "mrs_1",
            "sk-...1111",
            false,
        )
        .unwrap();
        let doc = added["document"].clone();
        let rows = added["rows"].as_array().unwrap().clone();
        let acct1 = added["account_id"].as_str().unwrap().to_owned();
        assert_eq!(rows[0]["is_default"], true);
        assert_eq!(rows[0]["alias"], "Primary");
        let cred_auth = &doc["credentials"][0]["authorization"];
        assert_eq!(cred_auth["connection_ids"], json!(["c_plan"]));
        assert_eq!(cred_auth["models"].as_array().unwrap().len(), 2);

        // Duplicate subject check catches both existing row and legacy subject, excluding self on rekey.
        assert_eq!(
            accounts_check_duplicate_subject(&rows, "subj_1", None, &[], false)
                .unwrap_err()
                .to_response_map()
                .get("kind"),
            Some(&json!("subscription_account_exists"))
        );
        assert_eq!(
            accounts_check_duplicate_subject(&rows, "subj_1", Some(&acct1), &[], false),
            Ok(())
        );
        assert_eq!(
            accounts_check_duplicate_subject(
                &rows,
                "subj_legacy",
                None,
                &["subj_legacy".into()],
                true
            )
            .unwrap_err()
            .message(),
            "Companion API credit key already linked"
        );

        // Reconcile plan supply removes authored offerings absent from probed_models and strips
        // their grants from credential authorization.
        let (reconciled, withdrawn) = reconcile_plan_supply(
            &doc,
            "opencode_go",
            &["gpt-5".into(), "claude-retired".into()],
            &[json!({"model_id": "gpt-5"})],
        );
        assert_eq!(withdrawn, vec!["claude-retired".to_owned()]);
        assert_eq!(reconciled["offerings"].as_array().unwrap().len(), 2);
        assert_eq!(
            reconciled["credentials"][0]["authorization"]["models"],
            json!([{"creator_id": "openai", "model_id": "gpt-5"}])
        );

        // Rekey updates secret_reference, key_hint, alias, and returns old_reference for cleanup.
        let rekeyed = accounts_apply_plan_rekey(
            &reconciled,
            &rows,
            "opencode_go",
            "opencode_go",
            &acct1,
            "cred_1",
            "subj_2",
            Some(&json!("Rotated")),
            true,
            "mrs_2",
            "sk-...2222",
            false,
            None,
        )
        .unwrap();
        assert_eq!(rekeyed["old_reference"], "mrs_1");
        assert_eq!(rekeyed["rows"][0]["alias"], "Rotated");
        assert_eq!(
            rekeyed["document"]["credentials"][0]["secret_reference"],
            "mrs_2"
        );

        // Removing the sole plan credential returns cleanup reference and remove_provider_id.
        let cred_obj = rekeyed["document"]["credentials"][0].as_object().unwrap();
        let removed = accounts_apply_update(
            &rekeyed["document"],
            rekeyed["rows"].as_array().unwrap(),
            "opencode_go",
            "opencode_go",
            &acct1,
            "remove",
            None,
            "plan",
            Some(cred_obj),
            None,
        )
        .unwrap();
        assert_eq!(removed["cleanup_references"], json!(["mrs_2"]));
        assert_eq!(removed["remove_provider_id"], "opencode_go");
        assert!(removed["rows"].as_array().unwrap().is_empty());

        // Unknown command fails with ValueError.
        let bad_cmd = accounts_apply_update(
            &doc,
            &rows,
            "opencode_go",
            "opencode_go",
            &acct1,
            "invalid_cmd",
            None,
            "plan",
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(bad_cmd.error_type(), "ValueError");
    }

    #[test]
    fn rekey_bundle_identity_inventory_directory_and_tier_changes_work_end_to_end() {
        let bundle = json!({
            "provider": {"provider_id": "old"},
            "provider_access": {"provider_access_id": "pa_old"},
            "connections": [{"connection_id": "c_old", "base_url": "https://old.example"}],
            "offerings": [{"offering_id": "o_old"}],
            "deployments": [{"deployment_id": "d_old", "offering_id": "o_old", "connection_id": "c_old"}]
        });
        let rekeyed = rekey_bundle_identity(
            &bundle,
            "sub_credit_codex",
            "OpenAI API",
            "openai",
            "https://api.openai.com/v1",
        );
        assert_eq!(
            rekeyed["provider_access"]["provider_access_id"],
            "access_sub_credit_codex"
        );
        assert_eq!(
            rekeyed["connections"][0]["connection_id"],
            "conn_sub_credit_codex_0"
        );
        assert_eq!(
            rekeyed["connections"][0]["base_url"],
            "https://api.openai.com/v1"
        );
        assert_eq!(
            rekeyed["deployments"][0]["offering_id"],
            "off_sub_credit_codex_0"
        );
        assert_eq!(
            rekeyed["deployments"][0]["connection_id"],
            "conn_sub_credit_codex_0"
        );

        // Inventory projection separates authorized vs needs_reauth and sorts default first.
        let inv = project_inventory(
            &json!({}),
            5,
            "codex",
            &[
                json!({"account_id": "oa_b", "method": "oauth", "is_default": false, "expires_at": 100.0}),
                json!({"account_id": "oa_a", "method": "oauth", "is_default": true, "expires_at": 2000.0}),
            ],
            false,
            1000.0,
        );
        assert_eq!(inv["default_account_id"], "oa_a");
        assert_eq!(inv["accounts"][0]["account_id"], "oa_a");
        assert_eq!(inv["accounts"][0]["status"], "authorized");
        assert_eq!(inv["accounts"][1]["status"], "needs_reauth");

        // Tier selection change & idempotent clear.
        let sel = accounts_apply_tier_change(&json!({}), "codex", Some("Plus"), false).unwrap();
        assert_eq!(sel["changed"], true);
        let doc_with_tier = json!({"subscription_tiers": sel["selections"]});
        let sel_same =
            accounts_apply_tier_change(&doc_with_tier, "codex", Some("Plus"), false).unwrap();
        assert_eq!(sel_same["changed"], false);
        let cleared = accounts_apply_tier_change(&doc_with_tier, "codex", None, true).unwrap();
        assert_eq!(cleared["changed"], true);
        assert_eq!(cleared["selections"]["codex"], Value::Null);

        // Credit base URL error mapping preserves required vs invalid kinds and field tag.
        let req_err = resolve_credit_base_url_checked("unknown_plan", None, true).unwrap_err();
        assert_eq!(
            req_err.to_response_map().get("kind"),
            Some(&json!("subscription_account_base_url_required"))
        );
        assert_eq!(
            req_err.to_response_map().get("field"),
            Some(&json!("base_url"))
        );
        let inv_err =
            resolve_credit_base_url_checked("codex", Some("ftp://bad.example"), false).unwrap_err();
        assert_eq!(
            inv_err.to_response_map().get("kind"),
            Some(&json!("subscription_account_base_url_invalid"))
        );
    }
}
