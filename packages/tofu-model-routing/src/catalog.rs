//! Catalog identity binding and entity merging, ported from
//! `lib/model_routing/catalog_identity.py` and `lib/model_routing/catalog_merge.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::creator_identity::strip_routing_decoration;
use crate::domain::MANAGED_TIER_TAGS;
use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty};
use crate::offering::{
    apply_inherited_model_fields_val, declared_context_window_val, inherited_model_fields_val,
};
use crate::rpc::RoutingError;

fn catalog_matches<'a>(
    by_name: &'a BTreeMap<String, Vec<&'a Map<String, Value>>>,
    model_id: Option<&str>,
) -> &'a [&'a Map<String, Value>] {
    let Some(mid) = model_id.filter(|s| !s.is_empty()) else {
        return &[];
    };
    if let Some(exact) = by_name.get(mid) {
        if !exact.is_empty() {
            return exact.as_slice();
        }
    }
    let normalized = strip_routing_decoration(mid);
    if normalized != mid {
        if let Some(found) = by_name.get(&normalized) {
            return found.as_slice();
        }
    }
    &[]
}

pub fn inherit_discovered_metadata(
    rows: &[Value],
    models: &[Value],
) -> Result<Vec<Value>, RoutingError> {
    let mut by_name: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for m in models {
        if let Some(mobj) = as_plain_object(m) {
            if let Some(mid) = mobj.get("model_id").and_then(Value::as_str) {
                by_name.entry(mid.to_owned()).or_default().push(mobj);
            }
        }
    }
    let mut result = Vec::with_capacity(rows.len());
    for raw in rows {
        let Some(orig) = as_plain_object(raw) else {
            result.push(raw.clone());
            continue;
        };
        let mut row = orig.clone();
        let mut inherit: BTreeSet<String> = inherited_model_fields_val(raw)?.into_iter().collect();
        if row.get("capabilities").is_none_or(Value::is_null) {
            inherit.insert("capabilities".to_owned());
        }
        if let Some(window) = declared_context_window_val(raw) {
            row.insert("context_window".into(), window);
        } else {
            inherit.insert("context_window".to_owned());
        }
        row.insert(
            "inherited_model_fields".into(),
            Value::Array(inherit.into_iter().map(Value::String).collect()),
        );
        let mid = row.get("model_id").and_then(Value::as_str);
        let matches = catalog_matches(&by_name, mid);
        if matches.len() == 1 {
            apply_inherited_model_fields_val(&mut row, Some(matches[0]))?;
        }
        result.push(Value::Object(row));
    }
    Ok(result)
}

pub fn reconcile_catalog_identities(
    document: &mut Value,
    access_id: Option<&str>,
) -> Result<usize, RoutingError> {
    let Some(doc) = document.as_object_mut() else {
        return Ok(0);
    };
    let models_snapshot = doc
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut by_name: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for m in &models_snapshot {
        if let Some(mobj) = as_plain_object(m) {
            if let Some(mid) = mobj.get("model_id").and_then(Value::as_str) {
                by_name.entry(mid.to_owned()).or_default().push(mobj);
            }
        }
    }

    let mut deps_by_offering_idx: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    if let Some(deps) = doc.get("deployments").and_then(Value::as_array) {
        for (idx, dep) in deps.iter().enumerate() {
            if let Some(oid) = dep.get("offering_id").and_then(Value::as_str) {
                deps_by_offering_idx
                    .entry(oid.to_owned())
                    .or_default()
                    .push(idx);
            }
        }
    }

    let mut confirmed_offering_ids: Vec<(String, String, String, String)> = Vec::new();
    let mut dep_indices_to_confirm: Vec<usize> = Vec::new();

    if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        for offering in offerings.iter_mut() {
            let Some(off_obj) = offering.as_object_mut() else {
                continue;
            };
            if off_obj.get("identity_state").and_then(Value::as_str) != Some("pending_identity") {
                continue;
            }
            let off_access = py_text_or_empty(off_obj.get("provider_access_id"));
            if access_id.is_some_and(|aid| aid != off_access) {
                continue;
            }
            let pending_id = off_obj.get("pending_model_id").and_then(Value::as_str);
            let matches = catalog_matches(&by_name, pending_id);
            if matches.len() != 1 {
                continue;
            }
            let model = matches[0];
            let creator_id = py_text_or_empty(model.get("creator_id"));
            let model_id = py_text_or_empty(model.get("model_id"));
            off_obj.insert(
                "model".into(),
                json!({"creator_id": creator_id, "model_id": model_id}),
            );
            off_obj.insert("identity_state".into(), Value::String("confirmed".into()));
            off_obj.shift_remove("pending_model_id");
            apply_inherited_model_fields_val(off_obj, Some(model))?;

            let mut allowed_caps: BTreeSet<String> = model
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            for &tag in MANAGED_TIER_TAGS {
                allowed_caps.insert(tag.to_owned());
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
            let mod_ctx = model
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(off_ctx);
            off_obj.insert(
                "context_window".into(),
                Value::Number(off_ctx.min(mod_ctx).into()),
            );

            let oid = py_text_or_empty(off_obj.get("offering_id"));
            if let Some(didxs) = deps_by_offering_idx.get(&oid) {
                dep_indices_to_confirm.extend(didxs.iter().copied());
            }
            confirmed_offering_ids.push((oid, off_access, creator_id, model_id));
        }
    }

    let confirmed_count = confirmed_offering_ids.len();
    if confirmed_count == 0 {
        return Ok(0);
    }

    if let Some(deps) = doc.get_mut("deployments").and_then(Value::as_array_mut) {
        for idx in dep_indices_to_confirm {
            if let Some(dobj) = deps.get_mut(idx).and_then(Value::as_object_mut) {
                dobj.insert("identity_confidence".into(), Value::String("high".into()));
            }
        }
    }

    let deps_snapshot = doc
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let offerings_snapshot = doc
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut groups: BTreeMap<(String, String, String), Vec<&Value>> = BTreeMap::new();
    for (oid, off_access, creator_id, model_id) in &confirmed_offering_ids {
        let entry = groups
            .entry((off_access.clone(), creator_id.clone(), model_id.clone()))
            .or_default();
        if let Some(didxs) = deps_by_offering_idx.get(oid) {
            for &idx in didxs {
                if let Some(dep) = deps_snapshot.get(idx) {
                    entry.push(dep);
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

    for ((provider_access_id, creator_id, model_id), newly_bound) in groups {
        if codex_accesses.contains(&provider_access_id) {
            continue;
        }
        let ref_val = json!({"creator_id": creator_id, "model_id": model_id});
        let mut all_wires: BTreeSet<String> = BTreeSet::new();
        for off in &offerings_snapshot {
            let Some(off_obj) = as_plain_object(off) else {
                continue;
            };
            if py_text_or_empty(off_obj.get("provider_access_id")) == provider_access_id
                && off_obj.get("model") == Some(&ref_val)
            {
                let oid = py_text_or_empty(off_obj.get("offering_id"));
                if let Some(didxs) = deps_by_offering_idx.get(&oid) {
                    for &idx in didxs {
                        if let Some(w) = deps_snapshot
                            .get(idx)
                            .and_then(|d| d.get("wire_model_id"))
                            .and_then(Value::as_str)
                        {
                            all_wires.insert(w.to_owned());
                        }
                    }
                }
            }
        }

        if let Some(creds) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
            for cred in creds.iter_mut() {
                let Some(cobj) = cred.as_object_mut() else {
                    continue;
                };
                if py_text_or_empty(cobj.get("provider_access_id")) != provider_access_id {
                    continue;
                }
                let Some(auth) = cobj.get_mut("authorization").and_then(Value::as_object_mut)
                else {
                    continue;
                };
                let already_granted =
                    auth.get("models")
                        .and_then(Value::as_array)
                        .is_some_and(|grants| {
                            grants.iter().any(|g| {
                                g.get("creator_id").and_then(Value::as_str)
                                    == Some(creator_id.as_str())
                                    && g.get("model_id").and_then(Value::as_str)
                                        == Some(model_id.as_str())
                            })
                        });
                if already_granted {
                    continue;
                }
                let conn_ids: BTreeSet<String> = auth
                    .get("connection_ids")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let reachable: BTreeSet<String> = newly_bound
                    .iter()
                    .filter(|d| {
                        d.get("connection_id")
                            .and_then(Value::as_str)
                            .is_some_and(|c| conn_ids.contains(c))
                    })
                    .filter_map(|d| {
                        d.get("wire_model_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect();
                if reachable.is_empty() {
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

pub fn merge_missing_catalog_entities(
    document: &mut Value,
    incoming: &Value,
) -> Result<(), RoutingError> {
    let Some(doc) = document.as_object_mut() else {
        return Ok(());
    };
    let Some(inc) = as_plain_object(incoming) else {
        return Ok(());
    };
    for (collection, keys) in [
        ("creators", &["creator_id"][..]),
        ("models", &["creator_id", "model_id"][..]),
    ] {
        let mut known: BTreeSet<Vec<String>> = BTreeSet::new();
        if let Some(arr) = doc.get(collection).and_then(Value::as_array) {
            for row in arr {
                if let Some(obj) = as_plain_object(row) {
                    let id: Vec<String> =
                        keys.iter().map(|k| py_text_or_empty(obj.get(*k))).collect();
                    known.insert(id);
                }
            }
        }
        let incoming_rows = inc
            .get(collection)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target = doc
            .entry(collection.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(target_arr) = target.as_array_mut() else {
            continue;
        };
        for row in incoming_rows {
            let Some(robj) = as_plain_object(&row) else {
                return Err(
                    RoutingError::routing("invalid catalog identity").with_field(collection)
                );
            };
            let mut identity = Vec::with_capacity(keys.len());
            for &k in keys {
                let Some(s) = robj
                    .get(k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(
                        RoutingError::routing("invalid catalog identity").with_field(collection)
                    );
                };
                identity.push(s.to_owned());
            }
            if known.insert(identity) {
                target_arr.push(row);
            }
        }
    }
    Ok(())
}
