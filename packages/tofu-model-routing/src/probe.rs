//! Probe bundle planning, scope validation, identity reconciliation, and
//! recommendation application — ported from `probe_plan.py`, `probe_identity.py`,
//! and `probe_automation.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::authorization::{derive_cell_state, derive_proposed_authorizations};
use crate::creator_identity::strip_routing_decoration;
use crate::domain::MANAGED_TIER_TAGS;
use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty, py_truthy};
use crate::offering::apply_inherited_model_fields_val;
use crate::rpc::RoutingError;

pub fn provider_bundle(document: &Value, provider_id: &str) -> Option<Value> {
    let doc = as_plain_object(document)?;
    let provider = doc
        .get("providers")
        .and_then(Value::as_array)?
        .iter()
        .find(|row| row.get("provider_id").and_then(Value::as_str) == Some(provider_id))?
        .clone();
    let accesses: Vec<Value> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some(provider_id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let access_ids: BTreeSet<String> = accesses
        .iter()
        .filter_map(|r| {
            r.get("provider_access_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let connections: Vec<Value> = doc
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("provider_access_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| access_ids.contains(id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let connection_ids: BTreeSet<String> = connections
        .iter()
        .filter_map(|r| {
            r.get("connection_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let credentials: Vec<Value> = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("provider_access_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| access_ids.contains(id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let offerings: Vec<Value> = doc
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("provider_access_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| access_ids.contains(id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let offering_ids: BTreeSet<String> = offerings
        .iter()
        .filter_map(|r| {
            r.get("offering_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let deployments: Vec<Value> = doc
        .get("deployments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("offering_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| offering_ids.contains(id))
                        && r.get("connection_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| connection_ids.contains(id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    Some(json!({
        "provider": provider,
        "provider_access": accesses.into_iter().next(),
        "connections": connections,
        "credentials": credentials,
        "offerings": offerings,
        "deployments": deployments,
    }))
}

pub fn manual_probe_bundle(bundle: &Value, targets: &Value) -> Result<Value, RoutingError> {
    let invalid = |msg: &str| {
        RoutingError::routing(msg)
            .with_kind("provider_probe_invalid_target")
            .with_field("targets")
    };
    let Some(target_list) = targets.as_array() else {
        return Err(invalid("Select at least one request name to detect."));
    };
    if target_list.is_empty() {
        return Err(invalid("Select at least one request name to detect."));
    }
    let Some(bobj) = as_plain_object(bundle) else {
        return Err(invalid("Invalid bundle"));
    };
    let mut offerings: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = bobj.get("offerings").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                if let Some(oid) = obj.get("offering_id").and_then(Value::as_str) {
                    offerings.insert(oid.to_owned(), obj);
                }
            }
        }
    }
    let mut connections: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = bobj.get("connections").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                if let Some(cid) = obj.get("connection_id").and_then(Value::as_str) {
                    connections.insert(cid.to_owned(), obj);
                }
            }
        }
    }

    let mut deployments: Vec<Value> = Vec::new();
    let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut selected_offerings: BTreeSet<String> = BTreeSet::new();

    for target in target_list {
        let Some(tobj) = as_plain_object(target) else {
            return Err(invalid(
                "A detection target must specify its model, connection and request name.",
            ));
        };
        if tobj.len() != 3
            || !tobj.contains_key("offering_id")
            || !tobj.contains_key("connection_id")
            || !tobj.contains_key("wire_model_id")
        {
            return Err(invalid(
                "A detection target must specify its model, connection and request name.",
            ));
        }
        let (Some(offering_id), Some(connection_id), Some(raw_wire)) = (
            tobj.get("offering_id").and_then(Value::as_str),
            tobj.get("connection_id").and_then(Value::as_str),
            tobj.get("wire_model_id").and_then(Value::as_str),
        ) else {
            return Err(invalid("Detection target identifiers must be text."));
        };
        let wire = raw_wire.trim();
        if wire.is_empty()
            || wire.chars().count() > 256
            || raw_wire
                .chars()
                .any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return Err(invalid(
                "Enter a request name of 1–256 characters without control characters.",
            ));
        }
        let (Some(offering), Some(connection)) =
            (offerings.get(offering_id), connections.get(connection_id))
        else {
            return Err(invalid(
                "The selected model or connection is no longer available in this provider. Refresh Settings and retry.",
            ));
        };
        let off_access = py_text_or_empty(offering.get("provider_access_id"));
        let conn_access = py_text_or_empty(connection.get("provider_access_id"));
        if off_access.is_empty() || off_access != conn_access {
            return Err(invalid(
                "The selected model or connection is no longer available in this provider. Refresh Settings and retry.",
            ));
        }
        if py_text_or_empty(connection.get("base_url"))
            .trim()
            .is_empty()
        {
            return Err(invalid(
                "Configure a saved connection address before detecting this request name.",
            ));
        }
        let pair = (offering_id.to_owned(), connection_id.to_owned());
        if let Some(prev) = seen.get(wire) {
            if prev != &pair {
                return Err(invalid(
                    "The same request name cannot select different models or connections in one detection.",
                ));
            }
            continue;
        }
        seen.insert(wire.to_owned(), pair);
        selected_offerings.insert(offering_id.to_owned());
        deployments.push(json!({
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": wire,
        }));
    }

    let mut result = bobj.clone();
    result.insert("deployments".into(), Value::Array(deployments));
    let filtered_offerings: Vec<Value> = bobj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| {
                    r.get("offering_id")
                        .and_then(Value::as_str)
                        .is_some_and(|oid| selected_offerings.contains(oid))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    result.insert("offerings".into(), Value::Array(filtered_offerings));
    Ok(Value::Object(result))
}

pub fn validate_probe_scope(
    bundle: &Value,
    manual: bool,
    credential_indices: Option<&[i64]>,
    model_ids: Option<&[String]>,
) -> Result<(), RoutingError> {
    let invalid = || {
        RoutingError::routing(
            "The selected request name or credential is no longer in this matrix. Refresh Settings and retry.",
        )
        .with_kind("provider_probe_empty_scope")
        .with_field("only")
    };
    let Some(bobj) = as_plain_object(bundle) else {
        return Err(invalid());
    };
    let cred_len = bobj
        .get("credentials")
        .and_then(Value::as_array)
        .map_or(0, Vec::len) as i64;
    if let Some(indices) = credential_indices {
        if indices.is_empty() || indices.iter().any(|&i| i < 0 || i >= cred_len) {
            return Err(invalid());
        }
    }
    let Some(req_models) = model_ids else {
        return Ok(());
    };
    let connections: BTreeSet<String> = bobj
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|r| {
                    (manual || r.get("enabled").and_then(Value::as_bool).unwrap_or(true))
                        && !py_text_or_empty(r.get("base_url")).trim().is_empty()
                })
                .map(|r| py_text_or_empty(r.get("connection_id")))
                .collect()
        })
        .unwrap_or_default();

    let all_deps = bobj
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut request_names: BTreeSet<String> = BTreeSet::new();
    if let Some(offerings) = bobj.get("offerings").and_then(Value::as_array) {
        for off in offerings {
            let Some(oobj) = as_plain_object(off) else {
                continue;
            };
            if !oobj.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                continue;
            }
            let root = oobj
                .get("model")
                .and_then(as_plain_object)
                .map(|m| py_text_or_empty(m.get("model_id")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| py_text_or_empty(oobj.get("pending_model_id")));
            if root.is_empty() {
                continue;
            }
            let oid = py_text_or_empty(oobj.get("offering_id"));
            let deps: Vec<&Map<String, Value>> = all_deps
                .iter()
                .filter_map(as_plain_object)
                .filter(|d| {
                    py_text_or_empty(d.get("offering_id")) == oid
                        && !py_text_or_empty(d.get("wire_model_id")).trim().is_empty()
                })
                .collect();
            if !deps.is_empty() {
                for d in deps {
                    if connections.contains(&py_text_or_empty(d.get("connection_id"))) {
                        request_names
                            .insert(py_text_or_empty(d.get("wire_model_id")).trim().to_owned());
                    }
                }
            } else if !connections.is_empty() {
                request_names.insert(root);
            }
        }
    }
    if req_models.is_empty() || req_models.iter().any(|m| !request_names.contains(m)) {
        return Err(invalid());
    }
    Ok(())
}

pub fn reconcile_probe_identities(
    document: &mut Value,
    bundle: &Value,
    cells: &[Value],
) -> Result<usize, RoutingError> {
    let Some(bobj) = as_plain_object(bundle) else {
        return Ok(0);
    };
    let pending_ids: Vec<String> = bobj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|r| {
                    r.get("identity_state").and_then(Value::as_str) == Some("pending_identity")
                        && r.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                })
                .map(|r| py_text_or_empty(r.get("offering_id")))
                .collect()
        })
        .unwrap_or_default();
    if pending_ids.is_empty() {
        return Ok(0);
    }
    let Some(doc) = document.as_object_mut() else {
        return Ok(0);
    };

    let models_snapshot = doc
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut models: BTreeMap<(String, String), &Map<String, Value>> = BTreeMap::new();
    let mut names: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut index_name = |name: &str, r: (String, String)| {
        let key = strip_routing_decoration(name).to_lowercase();
        if !key.is_empty() {
            names.entry(key).or_default().insert(r);
        }
    };
    for m in &models_snapshot {
        if let Some(mobj) = as_plain_object(m) {
            let r = (
                py_text_or_empty(mobj.get("creator_id")),
                py_text_or_empty(mobj.get("model_id")),
            );
            index_name(&r.1, r.clone());
            models.insert(r, mobj);
        }
    }

    let scoped_ids: BTreeSet<String> = bobj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .map(|r| py_text_or_empty(r.get("offering_id")))
                .collect()
        })
        .unwrap_or_default();
    let offerings_snapshot = doc
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut off_by_id: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    for o in &offerings_snapshot {
        if let Some(oobj) = as_plain_object(o) {
            off_by_id.insert(py_text_or_empty(oobj.get("offering_id")), oobj);
        }
    }
    let deps_snapshot = doc
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut deps_by_off_idx: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, d) in deps_snapshot.iter().enumerate() {
        let Some(dobj) = as_plain_object(d) else {
            continue;
        };
        let oid = py_text_or_empty(dobj.get("offering_id"));
        if !scoped_ids.contains(&oid) {
            continue;
        }
        deps_by_off_idx.entry(oid.clone()).or_default().push(idx);
        if let Some(oobj) = off_by_id.get(&oid) {
            if let Some(mref) = oobj.get("model").and_then(as_plain_object) {
                let r = (
                    py_text_or_empty(mref.get("creator_id")),
                    py_text_or_empty(mref.get("model_id")),
                );
                let wire = py_text_or_empty(dobj.get("wire_model_id"));
                index_name(&wire, r);
            }
        }
    }

    let bundle_creds = bobj
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut successes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for cell in cells {
        let Some(cobj) = as_plain_object(cell) else {
            continue;
        };
        if cobj.get("status").and_then(Value::as_str) != Some("ok") {
            continue;
        }
        let Some(idx) = cobj.get("key_idx").and_then(as_exact_i64) else {
            continue;
        };
        if idx >= 0 && (idx as usize) < bundle_creds.len() {
            let cid = py_text_or_empty(bundle_creds[idx as usize].get("credential_id"));
            let mid = py_text_or_empty(cobj.get("model_id"));
            successes.entry(mid).or_default().insert(cid);
        }
    }

    let pending_set: BTreeSet<String> = pending_ids.into_iter().collect();
    let mut confirmed: Vec<(String, String, String, String, Vec<usize>)> = Vec::new();
    let mut high_conf_deps: Vec<usize> = Vec::new();
    let mut passed_deps: Vec<usize> = Vec::new();

    if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        for offering in offerings.iter_mut() {
            let Some(off_obj) = offering.as_object_mut() else {
                continue;
            };
            let oid = py_text_or_empty(off_obj.get("offering_id"));
            if !pending_set.contains(&oid) {
                continue;
            }
            if off_obj.get("identity_state").and_then(Value::as_str) != Some("pending_identity")
                || !off_obj
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            {
                continue;
            }
            let dep_idxs = deps_by_off_idx.get(&oid).cloned().unwrap_or_default();
            let passed: Vec<usize> = dep_idxs
                .iter()
                .copied()
                .filter(|&i| {
                    let wire = py_text_or_empty(deps_snapshot[i].get("wire_model_id"));
                    successes.contains_key(&wire)
                })
                .collect();
            if passed.is_empty() {
                continue;
            }
            let mut candidates: BTreeSet<(String, String)> = BTreeSet::new();
            let pending_mid = py_text_or_empty(off_obj.get("pending_model_id"));
            if let Some(set) = names.get(&strip_routing_decoration(&pending_mid).to_lowercase()) {
                candidates.extend(set.iter().cloned());
            }
            for &i in &dep_idxs {
                let wire = py_text_or_empty(deps_snapshot[i].get("wire_model_id"));
                if let Some(set) = names.get(&strip_routing_decoration(&wire).to_lowercase()) {
                    candidates.extend(set.iter().cloned());
                }
            }
            if candidates.len() != 1 {
                continue;
            }
            let r = candidates.into_iter().next().unwrap();
            let Some(official) = models.get(&r).copied() else {
                continue;
            };
            off_obj.insert("model".into(), json!({"creator_id": r.0, "model_id": r.1}));
            off_obj.insert("identity_state".into(), Value::String("confirmed".into()));
            off_obj.shift_remove("pending_model_id");
            apply_inherited_model_fields_val(off_obj, Some(official))?;

            let mut allowed_caps: BTreeSet<String> = official
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            for &t in MANAGED_TIER_TAGS {
                allowed_caps.insert(t.to_owned());
            }
            let off_caps: BTreeSet<String> = off_obj
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .filter(|c| allowed_caps.contains(c))
                        .collect()
                })
                .unwrap_or_default();
            off_obj.insert(
                "capabilities".into(),
                Value::Array(off_caps.into_iter().map(Value::String).collect()),
            );
            let off_ctx = off_obj
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            let mod_ctx = official
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(off_ctx);
            off_obj.insert(
                "context_window".into(),
                Value::Number(off_ctx.min(mod_ctx).into()),
            );
            high_conf_deps.extend(dep_idxs.iter().copied());
            passed_deps.extend(passed.iter().copied());
            let access_id = py_text_or_empty(off_obj.get("provider_access_id"));
            confirmed.push((oid, access_id, r.0, r.1, passed));
        }
    }

    let confirmed_count = confirmed.len();
    if confirmed_count == 0 {
        return Ok(0);
    }

    if let Some(deps) = doc.get_mut("deployments").and_then(Value::as_array_mut) {
        for idx in high_conf_deps {
            if let Some(dobj) = deps.get_mut(idx).and_then(Value::as_object_mut) {
                dobj.insert("identity_confidence".into(), Value::String("high".into()));
            }
        }
        for idx in passed_deps {
            if let Some(dobj) = deps.get_mut(idx).and_then(Value::as_object_mut) {
                dobj.insert("probe_status".into(), Value::String("passed".into()));
            }
        }
    }

    let updated_offerings = doc
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    type GroupKey = (String, String, String);
    type GroupEntry = (Vec<usize>, BTreeSet<String>);
    let mut groups: BTreeMap<GroupKey, GroupEntry> = BTreeMap::new();
    for (_, access_id, creator_id, model_id, passed) in &confirmed {
        let entry = groups
            .entry((access_id.clone(), creator_id.clone(), model_id.clone()))
            .or_default();
        entry.0.extend(passed.iter().copied());
    }
    for off in &updated_offerings {
        let Some(oobj) = as_plain_object(off) else {
            continue;
        };
        let Some(mref) = oobj.get("model").and_then(as_plain_object) else {
            continue;
        };
        let key = (
            py_text_or_empty(oobj.get("provider_access_id")),
            py_text_or_empty(mref.get("creator_id")),
            py_text_or_empty(mref.get("model_id")),
        );
        if let Some(group) = groups.get_mut(&key) {
            let oid = py_text_or_empty(oobj.get("offering_id"));
            if let Some(didxs) = deps_by_off_idx.get(&oid) {
                for &idx in didxs {
                    group
                        .1
                        .insert(py_text_or_empty(deps_snapshot[idx].get("wire_model_id")));
                }
            }
        }
    }

    let codex_accesses: BTreeSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|a| a.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
                .map(|a| py_text_or_empty(a.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();

    for ((access_id, creator_id, model_id), (passed, all_wires)) in groups {
        if codex_accesses.contains(&access_id) {
            continue;
        }
        if let Some(creds) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
            for cred in creds.iter_mut() {
                let Some(cobj) = cred.as_object_mut() else {
                    continue;
                };
                if py_text_or_empty(cobj.get("provider_access_id")) != access_id {
                    continue;
                }
                let cid = py_text_or_empty(cobj.get("credential_id"));
                let Some(auth) = cobj.get_mut("authorization").and_then(Value::as_object_mut)
                else {
                    continue;
                };
                let conn_ids: BTreeSet<String> = auth
                    .get("connection_ids")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let reachable: BTreeSet<String> = passed
                    .iter()
                    .filter_map(|&idx| {
                        let dep = &deps_snapshot[idx];
                        let wire = py_text_or_empty(dep.get("wire_model_id"));
                        let conn = py_text_or_empty(dep.get("connection_id"));
                        if successes.get(&wire).is_some_and(|cids| cids.contains(&cid))
                            && conn_ids.contains(&conn)
                        {
                            Some(wire)
                        } else {
                            None
                        }
                    })
                    .collect();
                let already = auth
                    .get("models")
                    .and_then(Value::as_array)
                    .is_some_and(|grants| {
                        grants.iter().any(|g| {
                            g.get("creator_id").and_then(Value::as_str) == Some(creator_id.as_str())
                                && g.get("model_id").and_then(Value::as_str)
                                    == Some(model_id.as_str())
                        })
                    });
                if reachable.is_empty() || already {
                    continue;
                }
                let mut grant = Map::new();
                grant.insert("creator_id".into(), Value::String(creator_id.clone()));
                grant.insert("model_id".into(), Value::String(model_id.clone()));
                let excluded: Vec<Value> = all_wires
                    .difference(&reachable)
                    .cloned()
                    .map(Value::String)
                    .collect();
                if !excluded.is_empty() {
                    grant.insert("excluded_wire_model_ids".into(), Value::Array(excluded));
                }
                if let Some(models_arr) = auth.get_mut("models").and_then(Value::as_array_mut) {
                    models_arr.push(Value::Object(grant));
                }
            }
        }
    }

    Ok(confirmed_count)
}

/// Apply positive, complete daily-probe observations to automated authorization
/// (`probe_automation.apply_recommendations`).
pub fn apply_recommendations(
    document: &mut Value,
    bundle: &Value,
    snapshot: &Value,
) -> Result<usize, RoutingError> {
    let Some(snap) = as_plain_object(snapshot) else {
        return Err(RoutingError::value_error("incomplete provider probe"));
    };
    let status_ok = snap.get("status").and_then(Value::as_str) == Some("done");
    let total = snap.get("total").and_then(as_exact_i64).unwrap_or(0);
    let done_count = snap.get("done_count").and_then(as_exact_i64).unwrap_or(-1);
    let cells_map = snap.get("cells").and_then(as_plain_object);
    if !status_ok
        || done_count != total
        || total <= 0
        || cells_map.is_none_or(|c| c.len() as i64 != total)
    {
        return Err(RoutingError::value_error("incomplete provider probe"));
    }
    let cells_map = cells_map.unwrap();
    let Some(bobj) = as_plain_object(bundle) else {
        return Err(RoutingError::value_error("invalid bundle"));
    };
    let Some(doc) = document.as_object_mut() else {
        return Err(RoutingError::value_error("invalid document"));
    };

    let mut models_by_mid: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut bundle_offerings_by_id: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(offs) = bobj.get("offerings").and_then(Value::as_array) {
        for row in offs {
            if let Some(oobj) = as_plain_object(row) {
                bundle_offerings_by_id.insert(py_text_or_empty(oobj.get("offering_id")), oobj);
                if oobj.get("identity_state").and_then(Value::as_str) == Some("confirmed") {
                    if let Some(mref) = oobj.get("model").and_then(as_plain_object) {
                        let cid = py_text_or_empty(mref.get("creator_id"));
                        let mid = py_text_or_empty(mref.get("model_id"));
                        models_by_mid
                            .entry(mid.clone())
                            .or_default()
                            .insert((cid, mid));
                    }
                }
            }
        }
    }

    let creds_snapshot = doc
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut cred_by_id: BTreeMap<String, &Value> = BTreeMap::new();
    for c in &creds_snapshot {
        cred_by_id.insert(py_text_or_empty(c.get("credential_id")), c);
    }

    let codex_accesses: BTreeSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|a| a.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
                .map(|a| py_text_or_empty(a.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();

    let mut history: BTreeMap<(String, String, String), (bool, BTreeSet<String>)> = BTreeMap::new();
    if let Some(arr) = doc.get("revocation_history").and_then(Value::as_array) {
        for r in arr {
            if let Some(obj) = as_plain_object(r) {
                let key = (
                    py_text_or_empty(obj.get("credential_id")),
                    py_text_or_empty(obj.get("creator_id")),
                    py_text_or_empty(obj.get("model_id")),
                );
                let revoked = py_truthy(obj.get("model_revoked"));
                let excl = obj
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

    let bundle_creds = bobj
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut derived_cells: Vec<Value> = Vec::new();
    for cell in cells_map.values() {
        let Some(cobj) = as_plain_object(cell) else {
            continue;
        };
        let root_mid = py_text_or_empty(cobj.get("root_model_id"));
        let Some(refs) = models_by_mid.get(&root_mid) else {
            continue;
        };
        if refs.len() != 1 {
            continue;
        }
        let Some(idx) = cobj.get("key_idx").and_then(as_exact_i64) else {
            return Err(RoutingError::value_error("invalid probe credential index"));
        };
        if idx < 0 || (idx as usize) >= bundle_creds.len() {
            return Err(RoutingError::value_error("invalid probe credential index"));
        }
        let cid = py_text_or_empty(bundle_creds[idx as usize].get("credential_id"));
        let Some(&credential) = cred_by_id.get(&cid) else {
            continue;
        };
        if codex_accesses.contains(&py_text_or_empty(credential.get("provider_access_id"))) {
            continue;
        }
        let (creator_id, model_id) = refs.iter().next().unwrap();
        let ev = json!({
            "state": if cobj.get("status").and_then(Value::as_str) == Some("ok") { "ok" } else { "pending" }
        });
        let wire = py_text_or_empty(cobj.get("model_id"));
        let mref = json!({"creator_id": creator_id, "model_id": model_id});
        let mut state = derive_cell_state(credential, &wire, &mref, Some(&ev));
        if let Some((revoked, excl)) =
            history.get(&(cid.clone(), creator_id.clone(), model_id.clone()))
        {
            let has_grant = credential
                .get("authorization")
                .and_then(as_plain_object)
                .and_then(|a| a.get("models"))
                .and_then(Value::as_array)
                .is_some_and(|ms| {
                    ms.iter().any(|g| {
                        g.get("creator_id").and_then(Value::as_str) == Some(creator_id.as_str())
                            && g.get("model_id").and_then(Value::as_str) == Some(model_id.as_str())
                    })
                });
            if excl.contains(&wire) || (*revoked && !has_grant) {
                if let Some(sobj) = state.as_object_mut() {
                    sobj.insert("recommend_enable".into(), Value::Bool(false));
                }
            }
        }
        derived_cells.push(state);
    }

    let mut known_wires: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    if let Some(deps) = bobj.get("deployments").and_then(Value::as_array) {
        for dep in deps {
            let Some(dobj) = as_plain_object(dep) else {
                continue;
            };
            let oid = py_text_or_empty(dobj.get("offering_id"));
            if let Some(off) = bundle_offerings_by_id.get(&oid) {
                if off.get("identity_state").and_then(Value::as_str) == Some("confirmed") {
                    if let Some(mref) = off.get("model").and_then(as_plain_object) {
                        let key = (
                            py_text_or_empty(mref.get("creator_id")),
                            py_text_or_empty(mref.get("model_id")),
                        );
                        known_wires
                            .entry(key)
                            .or_default()
                            .push(py_text_or_empty(dobj.get("wire_model_id")));
                    }
                }
            }
        }
    }

    let mut observed: BTreeMap<(String, String, String), BTreeSet<String>> = BTreeMap::new();
    for cell in &derived_cells {
        let Some(cobj) = as_plain_object(cell) else {
            continue;
        };
        let Some(mref) = cobj.get("model_ref").and_then(as_plain_object) else {
            continue;
        };
        let key = (
            py_text_or_empty(cobj.get("credential_id")),
            py_text_or_empty(mref.get("creator_id")),
            py_text_or_empty(mref.get("model_id")),
        );
        observed
            .entry(key)
            .or_default()
            .insert(py_text_or_empty(cobj.get("wire_model_id")));
    }

    for ((cid, creator, model), seen) in &observed {
        if let Some(unseen) = known_wires
            .get(&(creator.clone(), model.clone()))
            .and_then(|ws| ws.iter().find(|w| !seen.contains(*w)))
        {
            if let Some(&cred) = cred_by_id.get(cid) {
                let mref = json!({"creator_id": creator, "model_id": model});
                let ev = json!({"state": "pending"});
                derived_cells.push(derive_cell_state(cred, unseen, &mref, Some(&ev)));
            }
        }
    }

    let mut touched_grants = Map::new();
    for cell in &derived_cells {
        let cid = py_text_or_empty(cell.get("credential_id"));
        if !touched_grants.contains_key(&cid) {
            if let Some(&cred) = cred_by_id.get(&cid) {
                if let Some(ms) = cred
                    .get("authorization")
                    .and_then(as_plain_object)
                    .and_then(|a| a.get("models"))
                {
                    touched_grants.insert(cid, ms.clone());
                }
            }
        }
    }

    let proposals = derive_proposed_authorizations(&derived_cells, &touched_grants);
    let mut successful_wires: BTreeMap<(String, String, String), BTreeSet<String>> =
        BTreeMap::new();
    let mut observed_wires: BTreeMap<(String, String, String), BTreeSet<String>> = BTreeMap::new();
    for cell in &derived_cells {
        let Some(cobj) = as_plain_object(cell) else {
            continue;
        };
        let Some(mref) = cobj.get("model_ref").and_then(as_plain_object) else {
            continue;
        };
        let wire = py_text_or_empty(cobj.get("wire_model_id"));
        if wire.is_empty() {
            continue;
        }
        let key = (
            py_text_or_empty(cobj.get("credential_id")),
            py_text_or_empty(mref.get("creator_id")),
            py_text_or_empty(mref.get("model_id")),
        );
        observed_wires
            .entry(key.clone())
            .or_default()
            .insert(wire.clone());
        if cobj.get("probe").and_then(Value::as_str) == Some("ok") {
            successful_wires.entry(key).or_default().insert(wire);
        }
    }

    let mut changed = 0usize;
    let mut prop_by_cid: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for p in proposals {
        if p.changed {
            prop_by_cid.insert(p.credential_id, p.models);
        }
    }
    if let Some(creds) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
        for cred in creds.iter_mut() {
            let Some(cobj) = cred.as_object_mut() else {
                continue;
            };
            let cid = py_text_or_empty(cobj.get("credential_id"));
            let Some(mut proposed_models) = prop_by_cid.remove(&cid) else {
                continue;
            };
            let Some(auth) = cobj.get_mut("authorization").and_then(Value::as_object_mut) else {
                continue;
            };
            let before: BTreeMap<(String, String), BTreeSet<String>> = auth
                .get("models")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(as_plain_object)
                        .map(|g| {
                            let k = (
                                py_text_or_empty(g.get("creator_id")),
                                py_text_or_empty(g.get("model_id")),
                            );
                            let excl = g
                                .get("excluded_wire_model_ids")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            (k, excl)
                        })
                        .collect()
                })
                .unwrap_or_default();

            for grant in &mut proposed_models {
                let Some(gobj) = grant.as_object_mut() else {
                    continue;
                };
                let model_key = (
                    py_text_or_empty(gobj.get("creator_id")),
                    py_text_or_empty(gobj.get("model_id")),
                );
                if before.contains_key(&model_key) {
                    continue;
                }
                let key = (cid.clone(), model_key.0.clone(), model_key.1.clone());
                let mut all_wires: BTreeSet<String> = known_wires
                    .get(&model_key)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                if let Some(obs) = observed_wires.get(&key) {
                    all_wires.extend(obs.iter().cloned());
                }
                let succ = successful_wires.get(&key);
                let mut excluded: BTreeSet<String> = all_wires
                    .into_iter()
                    .filter(|w| !succ.is_some_and(|s| s.contains(w)))
                    .collect();
                if let Some((_, hist)) = history.get(&key) {
                    excluded.extend(hist.iter().cloned());
                }
                if !excluded.is_empty() {
                    gobj.insert(
                        "excluded_wire_model_ids".into(),
                        Value::Array(excluded.into_iter().map(Value::String).collect()),
                    );
                }
            }
            let after: BTreeMap<(String, String), BTreeSet<String>> = proposed_models
                .iter()
                .filter_map(as_plain_object)
                .map(|g| {
                    let k = (
                        py_text_or_empty(g.get("creator_id")),
                        py_text_or_empty(g.get("model_id")),
                    );
                    let excl = g
                        .get("excluded_wire_model_ids")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    (k, excl)
                })
                .collect();
            if before != after {
                changed += 1;
            }
            auth.insert("models".into(), Value::Array(proposed_models));
        }
    }
    Ok(changed)
}

/// Phase 1 of `matrix_probe_plan`: validate scope, connections, and eligible credentials
/// before resolving any secrets. Returns eligible `[index, secret_reference, kind]` entries.
pub fn probe_plan_prepare(
    bundle: &Value,
    manual: bool,
    selected_credential_indices: &[i64],
    selected_model_ids: Option<&[String]>,
) -> Result<Value, RoutingError> {
    let cred_scope = if selected_credential_indices.is_empty() {
        None
    } else {
        Some(selected_credential_indices)
    };
    validate_probe_scope(bundle, manual, cred_scope, selected_model_ids)?;
    let bobj = as_plain_object(bundle).ok_or_else(|| {
        RoutingError::routing("provider access has no enabled connection with a base_url")
            .with_kind("provider_probe_no_connection")
    })?;
    let connections: Vec<&Map<String, Value>> = bobj
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|r| {
                    (manual || r.get("enabled").and_then(Value::as_bool).unwrap_or(true))
                        && !py_text_or_empty(r.get("base_url")).trim().is_empty()
                })
                .collect()
        })
        .unwrap_or_default();
    if connections.is_empty() {
        let msg = if manual {
            "Configure a saved connection address before detecting."
        } else {
            "provider access has no enabled connection with a base_url"
        };
        return Err(RoutingError::routing(msg).with_kind("provider_probe_no_connection"));
    }
    let selected_set: BTreeSet<i64> = selected_credential_indices.iter().copied().collect();
    let credentials = bobj
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut eligible: Vec<Value> = Vec::new();
    for (index, cred) in credentials.iter().enumerate() {
        let Some(cobj) = as_plain_object(cred) else {
            continue;
        };
        let allow_disabled = manual && selected_set.contains(&(index as i64));
        let enabled = cobj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if allow_disabled || enabled {
            let reference = py_text_or_empty(cobj.get("secret_reference"));
            let kind = {
                let k = py_text_or_empty(cobj.get("kind"));
                if k.is_empty() {
                    "api_key".to_owned()
                } else {
                    k
                }
            };
            eligible.push(json!([index, reference, kind]));
        }
    }
    if eligible.is_empty() {
        return Err(
            RoutingError::routing("provider access has no credentials to probe")
                .with_kind("provider_probe_no_credentials"),
        );
    }
    Ok(json!({ "eligible": eligible }))
}

/// Phase 2 of `matrix_probe_plan`: build full probe plan from bundle and decoded secrets.
/// `decoded_by_index` maps stringified index -> `[api_key, oauth, secret_headers]`.
pub fn probe_plan_build(
    bundle: &Value,
    manual: bool,
    decoded_by_index: &Map<String, Value>,
) -> Result<Value, RoutingError> {
    let bobj = as_plain_object(bundle).ok_or_else(|| {
        RoutingError::routing("provider access has no enabled connection with a base_url")
            .with_kind("provider_probe_no_connection")
    })?;
    let connections: Vec<&Map<String, Value>> = bobj
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|r| {
                    (manual || r.get("enabled").and_then(Value::as_bool).unwrap_or(true))
                        && !py_text_or_empty(r.get("base_url")).trim().is_empty()
                })
                .collect()
        })
        .unwrap_or_default();
    let Some(&primary) = connections.first() else {
        let msg = if manual {
            "Configure a saved connection address before detecting."
        } else {
            "provider access has no enabled connection with a base_url"
        };
        return Err(RoutingError::routing(msg).with_kind("provider_probe_no_connection"));
    };
    let connections_by_id: BTreeMap<String, &Map<String, Value>> = connections
        .iter()
        .map(|c| (py_text_or_empty(c.get("connection_id")), *c))
        .collect();

    let cred_count = bobj
        .get("credentials")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut api_keys: Vec<Value> = Vec::with_capacity(cred_count);
    let mut eligible_oauth_names: Vec<String> = Vec::new();
    let mut credential_contexts: Vec<Value> = Vec::with_capacity(cred_count);
    for index in 0..cred_count {
        let key = index.to_string();
        if let Some(arr) = decoded_by_index.get(&key).and_then(Value::as_array) {
            let api_key = py_text_or_empty(arr.first());
            let oauth = py_text_or_empty(arr.get(1));
            let secret_headers = arr
                .get(2)
                .and_then(as_plain_object)
                .cloned()
                .unwrap_or_default();
            api_keys.push(Value::String(if !oauth.is_empty() {
                "oauth-managed".to_owned()
            } else {
                api_key
            }));
            eligible_oauth_names.push(oauth.clone());
            credential_contexts.push(json!({
                "oauth": oauth,
                "extra_headers": Value::Object(secret_headers),
            }));
        } else {
            api_keys.push(Value::String(String::new()));
            credential_contexts.push(json!({
                "enabled": false,
                "oauth": "",
                "extra_headers": {},
            }));
        }
    }
    let oauth_mode = !eligible_oauth_names.is_empty()
        && eligible_oauth_names
            .iter()
            .all(|name| !name.is_empty() && name == &eligible_oauth_names[0]);
    let oauth_top = if oauth_mode {
        eligible_oauth_names[0].clone()
    } else {
        String::new()
    };

    let mut wires_by_offering: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut request_contexts: Map<String, Value> = Map::new();
    if let Some(deps) = bobj.get("deployments").and_then(Value::as_array) {
        for dep in deps {
            let Some(dobj) = as_plain_object(dep) else {
                continue;
            };
            let wire_id = py_text_or_empty(dobj.get("wire_model_id"))
                .trim()
                .to_owned();
            if wire_id.is_empty() {
                continue;
            }
            let cid = py_text_or_empty(dobj.get("connection_id"));
            if let Some(conn) = connections_by_id.get(&cid) {
                let mut merged_headers = conn
                    .get("extra_headers")
                    .and_then(as_plain_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(dh) = dobj.get("extra_headers").and_then(as_plain_object) {
                    for (k, v) in dh {
                        merged_headers.insert(k.clone(), v.clone());
                    }
                }
                let proto = {
                    let p = py_text_or_empty(conn.get("protocol"));
                    if p.is_empty() {
                        "openai".to_owned()
                    } else {
                        p
                    }
                };
                request_contexts.insert(
                    wire_id.clone(),
                    json!({
                        "base_url": conn.get("base_url").cloned().unwrap_or(Value::String(String::new())),
                        "protocol": proto,
                        "extra_headers": Value::Object(merged_headers),
                        "inference_profile": conn.get("inference_profile").and_then(as_plain_object).cloned().map(Value::Object).unwrap_or_else(|| json!({})),
                        "adapter": conn.get("adapter").and_then(as_plain_object).cloned().map(Value::Object).unwrap_or_else(|| json!({})),
                    }),
                );
            }
            let oid = py_text_or_empty(dobj.get("offering_id"));
            let entry = wires_by_offering.entry(oid).or_default();
            if !entry.contains(&wire_id) {
                entry.push(wire_id);
            }
        }
    }

    let primary_proto = {
        let p = py_text_or_empty(primary.get("protocol"));
        if p.is_empty() {
            "openai".to_owned()
        } else {
            p
        }
    };
    let primary_headers = primary
        .get("extra_headers")
        .and_then(as_plain_object)
        .cloned()
        .unwrap_or_default();
    let primary_profile = primary
        .get("inference_profile")
        .and_then(as_plain_object)
        .cloned()
        .unwrap_or_default();
    let primary_adapter = primary
        .get("adapter")
        .and_then(as_plain_object)
        .cloned()
        .unwrap_or_default();

    let mut models: Vec<Value> = Vec::new();
    if let Some(offerings) = bobj.get("offerings").and_then(Value::as_array) {
        for off in offerings {
            let Some(oobj) = as_plain_object(off) else {
                continue;
            };
            if !oobj.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                continue;
            }
            let root_id = oobj
                .get("model")
                .and_then(as_plain_object)
                .map(|m| py_text_or_empty(m.get("model_id")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| py_text_or_empty(oobj.get("pending_model_id")));
            if root_id.is_empty() {
                continue;
            }
            let oid = py_text_or_empty(oobj.get("offering_id"));
            let caps = oobj
                .get("capabilities")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut entry = Map::new();
            entry.insert("model_id".into(), Value::String(root_id.clone()));
            entry.insert("aliases".into(), Value::Array(Vec::new()));
            entry.insert("capabilities".into(), Value::Array(caps));
            if let Some(wires) = wires_by_offering.get(&oid).filter(|w| !w.is_empty()) {
                entry.insert(
                    "request_ids".into(),
                    Value::Array(wires.iter().cloned().map(Value::String).collect()),
                );
            } else {
                request_contexts.insert(
                    root_id,
                    json!({
                        "base_url": primary.get("base_url").cloned().unwrap_or(Value::String(String::new())),
                        "protocol": primary_proto,
                        "extra_headers": Value::Object(primary_headers.clone()),
                        "inference_profile": Value::Object(primary_profile.clone()),
                        "adapter": Value::Object(primary_adapter.clone()),
                    }),
                );
            }
            models.push(Value::Object(entry));
        }
    }
    if models.is_empty() {
        let msg = if manual {
            "Add a model and request name before detecting."
        } else {
            "provider access has no enabled offerings to probe"
        };
        return Err(RoutingError::routing(msg).with_kind("provider_probe_no_offerings"));
    }

    let provider_id = bobj
        .get("provider")
        .and_then(as_plain_object)
        .map(|p| py_text_or_empty(p.get("provider_id")))
        .unwrap_or_default();
    Ok(json!({
        "provider": {
            "id": provider_id,
            "base_url": py_text_or_empty(primary.get("base_url")),
            "protocol": primary_proto,
            "faces": {},
        },
        "models": models,
        "api_keys": api_keys,
        "oauth": oauth_top,
        "request_contexts": Value::Object(request_contexts),
        "credential_contexts": credential_contexts,
        "adapter": Value::Object(primary_adapter),
        "extra_headers": Value::Object(primary_headers),
    }))
}

/// Extract eligible provider bundles for daily automated probe maintenance.
pub fn daily_probe_bundles(document: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(providers) = document.get("providers").and_then(Value::as_array) else {
        return out;
    };
    for prov in providers {
        let Some(pid) = prov.get("provider_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(bundle) = provider_bundle(document, pid) else {
            continue;
        };
        let access_enabled = bundle
            .get("provider_access")
            .and_then(as_plain_object)
            .is_some_and(|a| a.get("enabled").and_then(Value::as_bool).unwrap_or(true));
        let has_cred = bundle
            .get("credentials")
            .and_then(Value::as_array)
            .is_some_and(|creds| {
                creds
                    .iter()
                    .any(|c| c.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            });
        let has_offerings = bundle
            .get("offerings")
            .and_then(Value::as_array)
            .is_some_and(|o| !o.is_empty());
        if access_enabled && has_cred && has_offerings {
            out.push(bundle);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_plan_prepare_and_build_merges_headers_and_oauth_mode() {
        let bundle = json!({
            "provider": {"provider_id": "p1"},
            "provider_access": {"provider_access_id": "pa1", "enabled": true},
            "connections": [{
                "connection_id": "c1",
                "base_url": "https://api.example.invalid/v1",
                "protocol": "openai",
                "enabled": true,
                "extra_headers": {"X-Conn": "1"}
            }],
            "credentials": [
                {"credential_id": "k1", "kind": "api_key", "secret_reference": "mrs_1", "enabled": true},
                {"credential_id": "k2", "kind": "api_key", "secret_reference": "mrs_2", "enabled": false}
            ],
            "offerings": [{
                "offering_id": "o1",
                "enabled": true,
                "model": {"creator_id": "acme", "model_id": "alpha"},
                "capabilities": ["text"]
            }],
            "deployments": [{
                "deployment_id": "d1",
                "offering_id": "o1",
                "connection_id": "c1",
                "wire_model_id": "alpha-wire",
                "extra_headers": {"X-Dep": "2"}
            }]
        });
        let prep = probe_plan_prepare(&bundle, false, &[], None).unwrap();
        assert_eq!(prep["eligible"], json!([[0, "mrs_1", "api_key"]]));
        let mut decoded = Map::new();
        decoded.insert("0".into(), json!(["sk-secret", "", {"X-Cred": "3"}]));
        let plan = probe_plan_build(&bundle, false, &decoded).unwrap();
        assert_eq!(plan["api_keys"], json!(["sk-secret", ""]));
        assert_eq!(plan["oauth"], "");
        assert_eq!(plan["models"][0]["request_ids"], json!(["alpha-wire"]));
        assert_eq!(
            plan["request_contexts"]["alpha-wire"]["extra_headers"]["X-Conn"],
            "1"
        );
        assert_eq!(
            plan["request_contexts"]["alpha-wire"]["extra_headers"]["X-Dep"],
            "2"
        );
        assert_eq!(plan["credential_contexts"][1]["enabled"], false);
    }
}
