//! Explicit owner-authored grant revocation and seen-history preservation,
//! ported from `packages/tofu-model-routing/src`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::error::RoutingError;
use crate::json_util::{as_plain_object, py_text_or_empty, py_truthy};

const SCOPED_GRANTS: &str = "codex_account_grants";

fn scoped_grant_keys(accounts: Option<&Value>) -> BTreeSet<(String, String, String, String)> {
    let mut keys = BTreeSet::new();
    let Some(map) = accounts.and_then(as_plain_object) else {
        return keys;
    };
    for (account, rows_val) in map {
        if let Some(rows) = rows_val.as_array() {
            for row in rows {
                if let Some(robj) = as_plain_object(row) {
                    keys.insert((
                        account.clone(),
                        py_text_or_empty(robj.get("creator_id")),
                        py_text_or_empty(robj.get("model_id")),
                        py_text_or_empty(robj.get("wire_model_id")),
                    ));
                }
            }
        }
    }
    keys
}

pub fn preserve_seen_history(previous: &Value, candidate: &mut Value) {
    let Some(cand_obj) = candidate.as_object_mut() else {
        return;
    };
    let Some(prev_histories) = previous
        .as_object()
        .and_then(|p| p.get("codex_seen_history"))
        .and_then(Value::as_array)
    else {
        cand_obj.shift_remove("codex_seen_history");
        return;
    };
    let mut histories = prev_histories.clone();
    let mut credentials: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = cand_obj.get("credentials").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                if let Some(cid) = obj.get("credential_id").and_then(Value::as_str) {
                    credentials.insert(cid.to_owned(), obj);
                }
            }
        }
    }
    let mut offerings: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = cand_obj.get("offerings").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                if let Some(oid) = obj.get("offering_id").and_then(Value::as_str) {
                    offerings.insert(oid.to_owned(), obj);
                }
            }
        }
    }
    let deployments = cand_obj
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for row in &mut histories {
        let Some(robj) = row.as_object_mut() else {
            continue;
        };
        let cred_id = py_text_or_empty(robj.get("credential_id"));
        let access_id = py_text_or_empty(robj.get("provider_access_id"));
        let mut connections: BTreeSet<String> = BTreeSet::new();
        if let Some(cred) = credentials.get(&cred_id) {
            if py_text_or_empty(cred.get("provider_access_id")) == access_id {
                if let Some(cids) = cred
                    .get("authorization")
                    .and_then(as_plain_object)
                    .and_then(|a| a.get("connection_ids"))
                    .and_then(Value::as_array)
                {
                    for c in cids {
                        if let Some(s) = c.as_str() {
                            connections.insert(s.to_owned());
                        }
                    }
                }
            }
        }
        let mut reachable: BTreeSet<String> = BTreeSet::new();
        for dep in &deployments {
            let Some(dobj) = as_plain_object(dep) else {
                continue;
            };
            let cid = py_text_or_empty(dobj.get("connection_id"));
            let oid = py_text_or_empty(dobj.get("offering_id"));
            if connections.contains(&cid)
                && offerings
                    .get(&oid)
                    .is_some_and(|o| py_text_or_empty(o.get("provider_access_id")) == access_id)
            {
                reachable.insert(py_text_or_empty(dobj.get("wire_model_id")));
            }
        }
        let filtered: Vec<Value> = robj
            .get("pending_wire_model_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                let mut set: BTreeSet<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .filter(|w| reachable.contains(w))
                    .collect();
                std::mem::take(&mut set)
                    .into_iter()
                    .map(Value::String)
                    .collect()
            })
            .unwrap_or_default();
        robj.insert("pending_wire_model_ids".into(), Value::Array(filtered));
    }
    cand_obj.insert("codex_seen_history".into(), Value::Array(histories));
}

fn preserve_scoped_grants(
    previous: &Value,
    candidate: &mut Value,
) -> Result<BTreeSet<(String, String, String, String)>, RoutingError> {
    let mut old_by_id: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = previous
        .as_object()
        .and_then(|p| p.get("credentials"))
        .and_then(Value::as_array)
    {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                old_by_id.insert(py_text_or_empty(obj.get("credential_id")), obj);
            }
        }
    }
    let mut new_indices: BTreeMap<String, usize> = BTreeMap::new();
    let mut creds_arr = candidate
        .as_object_mut()
        .and_then(|c| c.get_mut("credentials"))
        .and_then(Value::as_array_mut);
    let mut all_ids: BTreeSet<String> = old_by_id.keys().cloned().collect();
    if let Some(arr) = creds_arr.as_deref() {
        for (idx, row) in arr.iter().enumerate() {
            if let Some(obj) = as_plain_object(row) {
                let cid = py_text_or_empty(obj.get("credential_id"));
                all_ids.insert(cid.clone());
                new_indices.insert(cid, idx);
            }
        }
    }
    let mut removals: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    for cid in all_ids {
        let before = old_by_id.get(&cid).copied();
        let stored = before
            .and_then(|b| b.get("authorization"))
            .and_then(as_plain_object)
            .and_then(|a| a.get(SCOPED_GRANTS))
            .cloned();
        let after_idx = new_indices.get(&cid).copied();
        let same_access = match (before, after_idx) {
            (Some(b), Some(idx)) => {
                let after_obj = creds_arr
                    .as_deref()
                    .and_then(|a| a.get(idx))
                    .and_then(as_plain_object);
                after_obj
                    .is_some_and(|a| b.get("provider_access_id") == a.get("provider_access_id"))
            }
            _ => false,
        };
        let requested_opt = after_idx.and_then(|idx| {
            creds_arr
                .as_deref()
                .and_then(|a| a.get(idx))
                .and_then(as_plain_object)
                .and_then(|a| a.get("authorization"))
                .and_then(as_plain_object)
                .and_then(|auth| auth.get(SCOPED_GRANTS))
                .cloned()
        });
        let effective_requested = if requested_opt.is_none() && same_access {
            if let (Some(ref st), Some(idx)) = (&stored, after_idx) {
                if py_truthy(Some(st)) {
                    if let Some(auth) = creds_arr
                        .as_deref_mut()
                        .and_then(|arr| arr.get_mut(idx))
                        .and_then(Value::as_object_mut)
                        .and_then(|c| c.get_mut("authorization"))
                        .and_then(Value::as_object_mut)
                    {
                        auth.insert(SCOPED_GRANTS.to_owned(), st.clone());
                    }
                }
            }
            stored.clone()
        } else {
            requested_opt
        };
        let old_keys = scoped_grant_keys(stored.as_ref());
        let new_keys = scoped_grant_keys(effective_requested.as_ref());
        let allowed_old = if same_access {
            &old_keys
        } else {
            &BTreeSet::new()
        };
        if new_keys.iter().any(|k| !allowed_old.contains(k)) {
            return Err(
                RoutingError::routing("Account-bound Codex grants may only be narrowed")
                    .with_field(format!("credentials.authorization.{SCOPED_GRANTS}")),
            );
        }
        // Only record a credential-wide wire revocation when NO remaining
        // sibling account on the same credential still holds `(creator, model, wire)`.
        let remaining_wires: BTreeSet<(&str, &str, &str)> = new_keys
            .iter()
            .map(|(_, creator, model, wire)| (creator.as_str(), model.as_str(), wire.as_str()))
            .collect();
        for (_, creator, model, wire) in old_keys.difference(&new_keys) {
            if !remaining_wires.contains(&(creator.as_str(), model.as_str(), wire.as_str())) {
                removals.insert((cid.clone(), creator.clone(), model.clone(), wire.clone()));
            }
        }
    }
    Ok(removals)
}

fn extract_grants(doc: &Value) -> BTreeMap<(String, String, String), BTreeSet<String>> {
    let mut out = BTreeMap::new();
    let Some(creds) = doc
        .as_object()
        .and_then(|d| d.get("credentials"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for cred in creds {
        let Some(cobj) = as_plain_object(cred) else {
            continue;
        };
        let cid = py_text_or_empty(cobj.get("credential_id"));
        let Some(models) = cobj
            .get("authorization")
            .and_then(as_plain_object)
            .and_then(|a| a.get("models"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for grant in models {
            let Some(gobj) = as_plain_object(grant) else {
                continue;
            };
            let key = (
                cid.clone(),
                py_text_or_empty(gobj.get("creator_id")),
                py_text_or_empty(gobj.get("model_id")),
            );
            let excluded: BTreeSet<String> = gobj
                .get("excluded_wire_model_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            out.insert(key, excluded);
        }
    }
    out
}

pub fn record_explicit_revocations(
    previous: &Value,
    candidate: &mut Value,
) -> Result<(), RoutingError> {
    preserve_seen_history(previous, candidate);
    let scoped_removals = preserve_scoped_grants(previous, candidate)?;
    let old = extract_grants(previous);
    let new = extract_grants(candidate);

    let mut history: BTreeMap<(String, String, String), (bool, BTreeSet<String>)> = BTreeMap::new();
    if let Some(arr) = previous
        .as_object()
        .and_then(|p| p.get("revocation_history"))
        .and_then(Value::as_array)
    {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                let key = (
                    py_text_or_empty(obj.get("credential_id")),
                    py_text_or_empty(obj.get("creator_id")),
                    py_text_or_empty(obj.get("model_id")),
                );
                let revoked = py_truthy(obj.get("model_revoked"));
                let excl: BTreeSet<String> = obj
                    .get("excluded_wire_model_ids")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                history.insert(key, (revoked, excl));
            }
        }
    }

    let all_keys: BTreeSet<(String, String, String)> =
        old.keys().chain(new.keys()).cloned().collect();
    for key in all_keys {
        let before = old.get(&key);
        let after = new.get(&key);
        if before == after {
            continue;
        }
        let entry = history
            .entry(key.clone())
            .or_insert_with(|| (false, BTreeSet::new()));
        match (before, after) {
            (Some(b), None) => {
                entry.0 = true;
                entry.1.extend(b.iter().cloned());
            }
            (None, Some(a)) => {
                entry.0 = false;
                entry.1 = a.clone();
            }
            (Some(b), Some(a)) => {
                for removed in b.difference(a) {
                    entry.1.remove(removed);
                }
                for added in a.difference(b) {
                    entry.1.insert(added.clone());
                }
            }
            (None, None) => {}
        }
        if !entry.0 && entry.1.is_empty() {
            history.remove(&key);
        }
    }

    for (cred, creator, model, wire) in scoped_removals {
        let entry = history
            .entry((cred, creator, model))
            .or_insert_with(|| (false, BTreeSet::new()));
        entry.1.insert(wire);
    }

    let rows: Vec<Value> = history
        .into_iter()
        .map(|((cid, creator, model), (revoked, excl))| {
            json!({
                "credential_id": cid,
                "creator_id": creator,
                "model_id": model,
                "model_revoked": revoked,
                "excluded_wire_model_ids": excl.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();
    if let Some(cobj) = candidate.as_object_mut() {
        cobj.insert("revocation_history".into(), Value::Array(rows));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_doc(
        models_grant: Value,
        scoped_grants: Option<Value>,
        revocation_history: Value,
        seen_history: Option<Value>,
    ) -> Value {
        let mut auth = json!({
            "connection_ids": ["conn-1"],
            "models": models_grant,
        });
        if let Some(scoped) = scoped_grants {
            auth.as_object_mut()
                .unwrap()
                .insert("codex_account_grants".into(), scoped);
        }
        let mut doc = json!({
            "credentials": [{
                "credential_id": "cred-1",
                "provider_access_id": "acc-1",
                "authorization": auth,
            }],
            "offerings": [
                {"offering_id": "off-1", "provider_access_id": "acc-1"},
                {"offering_id": "off-other", "provider_access_id": "acc-other"},
            ],
            "deployments": [
                {"deployment_id": "dep-1", "offering_id": "off-1", "connection_id": "conn-1", "wire_model_id": "wire-live"},
                {"deployment_id": "dep-2", "offering_id": "off-1", "connection_id": "conn-unauth", "wire_model_id": "wire-unauth"},
                {"deployment_id": "dep-3", "offering_id": "off-other", "connection_id": "conn-1", "wire_model_id": "wire-wrong-access"},
            ],
            "revocation_history": revocation_history,
        });
        if let Some(seen) = seen_history {
            doc.as_object_mut()
                .unwrap()
                .insert("codex_seen_history".into(), seen);
        }
        doc
    }

    #[test]
    fn preserve_seen_history_filters_pending_wires_to_reachable_deployments_and_drops_when_absent()
    {
        let previous = base_doc(
            json!([]),
            None,
            json!([]),
            Some(json!([{
                "credential_id": "cred-1",
                "provider_access_id": "acc-1",
                "pending_wire_model_ids": [
                    "wire-live",
                    "wire-unauth",
                    "wire-wrong-access",
                    "wire-gone",
                    "wire-live"
                ],
            }])),
        );
        let mut candidate = base_doc(json!([]), None, json!([]), None);
        preserve_seen_history(&previous, &mut candidate);
        assert_eq!(
            candidate["codex_seen_history"][0]["pending_wire_model_ids"],
            json!(["wire-live"])
        );

        // When previous has no codex_seen_history, any candidate-injected history is removed.
        let prev_none = base_doc(json!([]), None, json!([]), None);
        let mut cand_injected = base_doc(
            json!([]),
            None,
            json!([]),
            Some(
                json!([{"credential_id": "cred-1", "provider_access_id": "acc-1", "pending_wire_model_ids": ["wire-live"]}]),
            ),
        );
        preserve_seen_history(&prev_none, &mut cand_injected);
        assert!(cand_injected.get("codex_seen_history").is_none());
    }

    #[test]
    fn record_explicit_revocations_tracks_revoke_regrant_and_wire_exclusions() {
        let previous = base_doc(
            json!([
                {"creator_id": "openai", "model_id": "gpt-5", "excluded_wire_model_ids": ["w-old"]},
                {"creator_id": "openai", "model_id": "gpt-4", "excluded_wire_model_ids": ["w-a"]},
            ]),
            None,
            json!([{
                "credential_id": "cred-1",
                "creator_id": "anthropic",
                "model_id": "claude-4",
                "model_revoked": true,
                "excluded_wire_model_ids": ["w-rev"],
            }]),
            None,
        );

        // Candidate:
        // - revokes openai/gpt-5 entirely (should set model_revoked=true & keep w-old)
        // - modifies openai/gpt-4 exclusions from [w-a] to [w-b] (removes w-a, adds w-b)
        // - re-grants anthropic/claude-4 cleanly (clears model_revoked & deletes history row)
        let mut candidate = base_doc(
            json!([
                {"creator_id": "openai", "model_id": "gpt-4", "excluded_wire_model_ids": ["w-b"]},
                {"creator_id": "anthropic", "model_id": "claude-4", "excluded_wire_model_ids": []},
            ]),
            None,
            json!([]),
            None,
        );
        record_explicit_revocations(&previous, &mut candidate).unwrap();

        let history = candidate["revocation_history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(
            history[0],
            json!({
                "credential_id": "cred-1",
                "creator_id": "openai",
                "model_id": "gpt-4",
                "model_revoked": false,
                "excluded_wire_model_ids": ["w-b"],
            })
        );
        assert_eq!(
            history[1],
            json!({
                "credential_id": "cred-1",
                "creator_id": "openai",
                "model_id": "gpt-5",
                "model_revoked": true,
                "excluded_wire_model_ids": ["w-old"],
            })
        );
    }

    #[test]
    fn record_explicit_revocations_enforces_narrow_only_scoped_codex_account_grants() {
        let scoped_before = json!({
            "acct-1": [
                {"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-a"},
                {"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-b"},
            ]
        });
        let previous = base_doc(json!([]), Some(scoped_before.clone()), json!([]), None);

        // Omitting codex_account_grants on the same provider_access preserves prior scoped grants.
        let mut omitted = base_doc(json!([]), None, json!([]), None);
        record_explicit_revocations(&previous, &mut omitted).unwrap();
        assert_eq!(
            omitted["credentials"][0]["authorization"]["codex_account_grants"],
            scoped_before
        );
        assert_eq!(omitted["revocation_history"], json!([]));

        // Narrowing (removing gpt-5-b) succeeds and records wire in revocation_history.
        let mut narrowed = base_doc(
            json!([]),
            Some(json!({
                "acct-1": [
                    {"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-a"},
                ]
            })),
            json!([]),
            None,
        );
        record_explicit_revocations(&previous, &mut narrowed).unwrap();
        assert_eq!(
            narrowed["revocation_history"],
            json!([{
                "credential_id": "cred-1",
                "creator_id": "openai",
                "model_id": "gpt-5",
                "model_revoked": false,
                "excluded_wire_model_ids": ["gpt-5-b"],
            }])
        );

        // Widening (adding a new wire or account grant) is refused.
        let mut widened = base_doc(
            json!([]),
            Some(json!({
                "acct-1": [
                    {"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-a"},
                    {"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-new"},
                ]
            })),
            json!([]),
            None,
        );
        let err = record_explicit_revocations(&previous, &mut widened).unwrap_err();
        assert_eq!(err.field, "credentials.authorization.codex_account_grants");
        assert_eq!(
            err.message,
            "Account-bound Codex grants may only be narrowed"
        );
    }
}
