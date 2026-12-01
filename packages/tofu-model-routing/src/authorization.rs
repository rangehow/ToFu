//! Authorization-diff cell derivation and proposed authorization fold,
//! ported from `lib/model_routing/authorization_diff.py`.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::json_util::{as_plain_object, py_str, py_text_or_empty, py_truthy};
use crate::wire::{exclusion_set_val, grant_allows_wire_val, grant_for_val, grant_key};

pub fn display_state(evidence: Option<&Value>) -> &'static str {
    let Some(ev) = evidence else {
        return "unprobed";
    };
    if !py_truthy(Some(ev)) {
        return "unprobed";
    }
    let state = as_plain_object(ev)
        .map(|obj| py_text_or_empty(obj.get("state")))
        .unwrap_or_default();
    match state.as_str() {
        "ok" => "ok",
        "stale-ok" => "stale-ok",
        "recommend-disable" | "confirmed-disabled" => "recommend-disable",
        _ => "pending",
    }
}

pub fn derive_cell_state(
    credential: &Value,
    wire_model_id: &str,
    model_ref: &Value,
    evidence: Option<&Value>,
) -> Value {
    let grants = as_plain_object(credential)
        .and_then(|c| c.get("authorization"))
        .and_then(as_plain_object)
        .and_then(|a| a.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let granted = grant_for_val(&grants, model_ref);
    let probe = display_state(evidence);
    let enabled = grant_allows_wire_val(granted, wire_model_id);
    let credential_id = as_plain_object(credential)
        .and_then(|c| c.get("credential_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let model_copy = as_plain_object(model_ref)
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut cell = Map::new();
    cell.insert("credential_id".into(), credential_id);
    cell.insert(
        "wire_model_id".into(),
        Value::String(wire_model_id.to_owned()),
    );
    cell.insert("model_ref".into(), model_copy);
    cell.insert("probe".into(), Value::String(probe.to_owned()));
    cell.insert("enabled".into(), Value::Bool(enabled));
    cell.insert(
        "recommend_disable".into(),
        Value::Bool(probe == "recommend-disable"),
    );
    cell.insert(
        "recommend_enable".into(),
        Value::Bool(probe == "ok" && !enabled),
    );
    Value::Object(cell)
}

/// `deployments_by_model` is a list of `[creator_id, model_id, [deployments...]]` preserving order.
pub fn build_cell_states(
    credentials: &[Value],
    deployments_by_model: &[(String, String, Vec<Value>)],
    evidence_by_wire: &Map<String, Value>,
) -> Vec<Value> {
    let mut cells = Vec::new();
    for credential in credentials {
        for (creator_id, model_id, deployments) in deployments_by_model {
            let model_ref = json!({
                "creator_id": creator_id,
                "model_id": model_id,
            });
            for deployment in deployments {
                let wire = as_plain_object(deployment)
                    .map(|d| py_text_or_empty(d.get("wire_model_id")))
                    .unwrap_or_default();
                if wire.is_empty() {
                    continue;
                }
                let evidence = evidence_by_wire.get(&wire);
                cells.push(derive_cell_state(credential, &wire, &model_ref, evidence));
            }
        }
    }
    cells
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProposedAuthorization {
    pub credential_id: String,
    pub models: Vec<Value>,
    pub changed: bool,
}

pub fn derive_proposed_authorizations(
    cells: &[Value],
    current_grants_by_credential: &Map<String, Value>,
) -> Vec<ProposedAuthorization> {
    let mut cred_order: Vec<String> = Vec::new();
    let mut by_credential: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for cell in cells {
        let Some(cobj) = as_plain_object(cell) else {
            continue;
        };
        let cid = cobj.get("credential_id").map(py_str).unwrap_or_default();
        if !by_credential.contains_key(&cid) {
            cred_order.push(cid.clone());
        }
        by_credential.entry(cid).or_default().push(cobj);
    }

    let mut out = Vec::with_capacity(cred_order.len());
    for cid in cred_order {
        let cred_cells = &by_credential[&cid];
        let current = current_grants_by_credential
            .get(&cid)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut current_order: Vec<(String, String)> = Vec::new();
        let mut current_by_key: BTreeMap<(String, String), Value> = BTreeMap::new();
        for g in current {
            let key = grant_key(&g);
            if !current_by_key.contains_key(&key) {
                current_order.push(key.clone());
            }
            current_by_key.insert(key, g);
        }

        let mut wire_key_order: Vec<(String, String)> = Vec::new();
        let mut wires_by_key: BTreeMap<(String, String), Vec<&Map<String, Value>>> =
            BTreeMap::new();
        for cell in cred_cells {
            let mref = cell.get("model_ref").cloned().unwrap_or(Value::Null);
            let key = grant_key(&mref);
            if !wires_by_key.contains_key(&key) {
                wire_key_order.push(key.clone());
            }
            wires_by_key.entry(key).or_default().push(*cell);
        }

        let mut proposed: Vec<Value> = Vec::new();
        let mut changed = false;

        for key in &current_order {
            let existing = &current_by_key[key];
            let cred_wire_cells = wires_by_key.get(key).map(Vec::as_slice).unwrap_or(&[]);
            let old_excluded = exclusion_set_val(existing);
            let mut excluded = old_excluded.clone();
            for cell in cred_wire_cells {
                let wire = cell.get("wire_model_id").map(py_str).unwrap_or_default();
                if py_truthy(cell.get("recommend_disable")) {
                    excluded.insert(wire);
                } else if py_truthy(cell.get("recommend_enable")) {
                    excluded.remove(&wire);
                }
            }
            if excluded != old_excluded {
                changed = true;
            }
            if !cred_wire_cells.is_empty()
                && cred_wire_cells
                    .iter()
                    .all(|c| py_truthy(c.get("recommend_disable")))
            {
                changed = true;
                continue;
            }
            let mut grant = Map::new();
            grant.insert("creator_id".into(), Value::String(key.0.clone()));
            grant.insert("model_id".into(), Value::String(key.1.clone()));
            if !excluded.is_empty() {
                grant.insert(
                    "excluded_wire_model_ids".into(),
                    Value::Array(excluded.into_iter().map(Value::String).collect()),
                );
            }
            proposed.push(Value::Object(grant));
        }

        for key in &wire_key_order {
            if current_by_key.contains_key(key) {
                continue;
            }
            let cred_wire_cells = &wires_by_key[key];
            if !cred_wire_cells
                .iter()
                .any(|c| py_truthy(c.get("recommend_enable")))
            {
                continue;
            }
            let mut excluded_vec: Vec<String> = cred_wire_cells
                .iter()
                .filter(|c| py_truthy(c.get("recommend_disable")))
                .map(|c| c.get("wire_model_id").map(py_str).unwrap_or_default())
                .collect();
            excluded_vec.sort();
            let mut minted = Map::new();
            minted.insert("creator_id".into(), Value::String(key.0.clone()));
            minted.insert("model_id".into(), Value::String(key.1.clone()));
            if !excluded_vec.is_empty() {
                minted.insert(
                    "excluded_wire_model_ids".into(),
                    Value::Array(excluded_vec.into_iter().map(Value::String).collect()),
                );
            }
            proposed.push(Value::Object(minted));
            changed = true;
        }

        out.push(ProposedAuthorization {
            credential_id: cid,
            models: proposed,
            changed,
        });
    }
    out
}

pub fn apply_proposed_authorizations(
    credentials: &[Value],
    proposals: &BTreeMap<String, ProposedAuthorization>,
) -> Vec<Value> {
    let mut updated = Vec::new();
    for credential in credentials {
        let Some(cobj) = as_plain_object(credential) else {
            continue;
        };
        let cid = cobj
            .get("credential_id")
            .map(py_str)
            .unwrap_or_else(|| "None".to_owned());
        let Some(proposal) = proposals.get(&cid) else {
            continue;
        };
        if !proposal.changed {
            continue;
        }
        let mut new_cred = cobj.clone();
        let mut auth = new_cred
            .get("authorization")
            .and_then(as_plain_object)
            .cloned()
            .unwrap_or_default();
        auth.insert("models".into(), Value::Array(proposal.models.clone()));
        new_cred.insert("authorization".into(), Value::Object(auth));
        updated.push(Value::Object(new_cred));
    }
    updated
}
