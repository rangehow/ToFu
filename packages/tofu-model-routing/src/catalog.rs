//! Catalog identity binding and entity merging, ported from
//! `packages/tofu-model-routing/src` and `packages/tofu-model-routing/src`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::catalog_overlay::active_catalog_overlay;
use crate::creator_identity::{normalize_wire_identity, strip_effort_suffix};
use crate::domain::MANAGED_TIER_TAGS;
use crate::error::RoutingError;
use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty};
use crate::offering::{
    apply_inherited_model_fields_val, declared_context_window_val, inherited_model_fields_val,
    UNKNOWN_CONTEXT_ADMISSION_BUDGET,
};

struct ModelCatalogIndex<'a> {
    by_name: BTreeMap<String, Vec<&'a Map<String, Value>>>,
    by_lower: BTreeMap<String, Vec<&'a Map<String, Value>>>,
    by_pair: BTreeMap<(String, String), &'a Map<String, Value>>,
}

impl<'a> ModelCatalogIndex<'a> {
    fn build(models: &'a [Value]) -> Self {
        let mut by_name: BTreeMap<String, Vec<&'a Map<String, Value>>> = BTreeMap::new();
        let mut by_lower: BTreeMap<String, Vec<&'a Map<String, Value>>> = BTreeMap::new();
        let mut by_pair: BTreeMap<(String, String), &'a Map<String, Value>> = BTreeMap::new();
        for m in models {
            if let Some(mobj) = as_plain_object(m) {
                if let Some(mid) = mobj.get("model_id").and_then(Value::as_str) {
                    by_name.entry(mid.to_owned()).or_default().push(mobj);
                    by_lower
                        .entry(mid.to_ascii_lowercase())
                        .or_default()
                        .push(mobj);
                    if let Some(cid) = mobj.get("creator_id").and_then(Value::as_str) {
                        by_pair.insert((cid.to_owned(), mid.to_owned()), mobj);
                    }
                }
            }
        }
        Self {
            by_name,
            by_lower,
            by_pair,
        }
    }

    fn lookup_exact_or_lower(&self, candidate: &str) -> Vec<&'a Map<String, Value>> {
        if let Some(exact) = self.by_name.get(candidate) {
            if !exact.is_empty() {
                return exact.clone();
            }
        }
        let lower = candidate.to_ascii_lowercase();
        if let Some(found) = self.by_lower.get(&lower) {
            if !found.is_empty() {
                return found.clone();
            }
        }
        Vec::new()
    }

    /// Deterministic canonical identity lookup preserving `docs/MODEL_REGISTRATION.md`
    /// boundaries: strips provider/gateway/resource prefixes, channel tier suffixes
    /// (`:free`, `-free`, `-contributor`), and effort suffixes (only when the base
    /// uniquely matches an existing official Model), plus consults explicit
    /// `wire_mappings` / `deprecated_aliases` from any verified cloud catalog overlay.
    /// Never collapses dated snapshots or previews into rolling models.
    fn resolve(
        &self,
        model_id: Option<&str>,
        provider_id: Option<&str>,
    ) -> Vec<&'a Map<String, Value>> {
        let Some(mid) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };

        // 1. Exact or case-insensitive exact match.
        let direct = self.lookup_exact_or_lower(mid);
        if !direct.is_empty() {
            return direct;
        }

        // 2. Explicit cloud overlay wire_mappings / deprecated_aliases.
        if let Some(overlay) = active_catalog_overlay() {
            if let Some((cid, mapped_mid)) = overlay.resolve_mapped_identity(mid, provider_id) {
                if let Some(found) = self.by_pair.get(&(cid, mapped_mid.clone())) {
                    return vec![*found];
                }
                let by_mid = self.lookup_exact_or_lower(&mapped_mid);
                if !by_mid.is_empty() {
                    return by_mid;
                }
            }
        }

        // 3. Single authoritative wire-ID normalizer: strips `models/`,
        //    `opencode-go/`, `opencode/`, creator namespaces, regional prefixes,
        //    gateway suffixes, and channel tier suffixes (`:free`, `-free`, etc.).
        let normalized = normalize_wire_identity(mid, provider_id);
        let filter_creator =
            |candidates: Vec<&'a Map<String, Value>>| -> Vec<&'a Map<String, Value>> {
                if candidates.len() <= 1 {
                    return candidates;
                }
                if let Some(inferred) = normalized.inferred_creator {
                    let matching: Vec<&'a Map<String, Value>> = candidates
                        .iter()
                        .copied()
                        .filter(|m| m.get("creator_id").and_then(Value::as_str) == Some(inferred))
                        .collect();
                    if matching.len() == 1 {
                        return matching;
                    }
                }
                candidates
            };

        if normalized.stripped_wire != mid {
            let found = filter_creator(self.lookup_exact_or_lower(&normalized.stripped_wire));
            if !found.is_empty() {
                return found;
            }
        }

        if normalized.canonical_slug != normalized.stripped_wire && normalized.canonical_slug != mid
        {
            let found = filter_creator(self.lookup_exact_or_lower(&normalized.canonical_slug));
            if !found.is_empty() {
                return found;
            }
        }

        // 4. Strip trailing CLI effort suffix (-low/-medium/-high/-xhigh/-max) ONLY when
        //    the base uniquely matches an already registered Model (never turning `qwen3-max`
        //    into `qwen3` because `qwen3-max` already matched in step 1 if registered).
        if let Some((base, _effort)) = strip_effort_suffix(&normalized.canonical_slug) {
            let found = filter_creator(self.lookup_exact_or_lower(base));
            if found.len() == 1 {
                return found;
            }
        }

        Vec::new()
    }
}

pub fn inherit_discovered_metadata(
    rows: &[Value],
    models: &[Value],
) -> Result<Vec<Value>, RoutingError> {
    let index = ModelCatalogIndex::build(models);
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
        let matches = index.resolve(mid, None);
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
    let index = ModelCatalogIndex::build(&models_snapshot);

    let access_provider_map: BTreeMap<String, String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .map(|a| {
                    (
                        py_text_or_empty(a.get("provider_access_id")),
                        py_text_or_empty(a.get("provider_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let mut deps_by_offering_idx: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut wire_by_offering: BTreeMap<String, String> = BTreeMap::new();
    if let Some(deps) = doc.get("deployments").and_then(Value::as_array) {
        for (idx, dep) in deps.iter().enumerate() {
            if let Some(oid) = dep.get("offering_id").and_then(Value::as_str) {
                deps_by_offering_idx
                    .entry(oid.to_owned())
                    .or_default()
                    .push(idx);
                if let Some(wire) = dep.get("wire_model_id").and_then(Value::as_str) {
                    wire_by_offering
                        .entry(oid.to_owned())
                        .or_insert_with(|| wire.to_owned());
                }
            }
        }
    }

    let mut confirmed_offering_ids: Vec<(String, String, String, String, bool)> = Vec::new();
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
            let oid = py_text_or_empty(off_obj.get("offering_id"));
            let prov_id = access_provider_map.get(&off_access).map(String::as_str);
            let pending_id = off_obj.get("pending_model_id").and_then(Value::as_str);
            let mut matches = index.resolve(pending_id, prov_id);
            if matches.is_empty() {
                if let Some(wire) = wire_by_offering.get(&oid) {
                    matches = index.resolve(Some(wire.as_str()), prov_id);
                }
            }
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
            if model.get("registration_state").and_then(Value::as_str) == Some("ready") {
                off_obj.insert(
                    "metadata_provenance".into(),
                    Value::String("official_catalog".into()),
                );
            }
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
            let mut off_caps: BTreeSet<String> = off_obj
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .filter(|c| allowed_caps.contains(c))
                        .collect()
                })
                .unwrap_or_default();
            // If the pending offering carried only the placeholder `["text"]` (or empty)
            // while the confirmed official Model declares richer capabilities, inherit them.
            if off_caps.is_empty() || (off_caps.len() == 1 && off_caps.contains("text")) {
                if let Some(model_caps) = model.get("capabilities").and_then(Value::as_array) {
                    let official_set: BTreeSet<String> = model_caps
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    if !official_set.is_empty() {
                        off_caps = official_set;
                    }
                }
            }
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
            let resolved_ctx = if off_ctx <= 0 || off_ctx == UNKNOWN_CONTEXT_ADMISSION_BUDGET {
                mod_ctx
            } else {
                off_ctx.min(mod_ctx)
            };
            off_obj.insert("context_window".into(), Value::Number(resolved_ctx.into()));
            if !off_obj.contains_key("max_output_tokens") {
                if let Some(mot) = model.get("max_output_tokens").and_then(as_exact_i64) {
                    if mot > 0 {
                        off_obj.insert("max_output_tokens".into(), Value::Number(mot.into()));
                    }
                }
            }

            if let Some(didxs) = deps_by_offering_idx.get(&oid) {
                dep_indices_to_confirm.extend(didxs.iter().copied());
            }
            let off_enabled = off_obj
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            confirmed_offering_ids.push((oid, off_access, creator_id, model_id, off_enabled));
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
    for (oid, off_access, creator_id, model_id, off_enabled) in &confirmed_offering_ids {
        if !off_enabled {
            continue;
        }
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

    let mut revoked_map: BTreeMap<(String, String, String), (bool, BTreeSet<String>)> =
        BTreeMap::new();
    if let Some(revs) = doc.get("revocation_history").and_then(Value::as_array) {
        for rev in revs.iter().filter_map(as_plain_object) {
            let key = (
                py_text_or_empty(rev.get("credential_id")),
                py_text_or_empty(rev.get("creator_id")),
                py_text_or_empty(rev.get("model_id")),
            );
            let model_revoked = rev
                .get("model_revoked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let excl_wires: BTreeSet<String> = rev
                .get("excluded_wire_model_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            revoked_map.insert(key, (model_revoked, excl_wires));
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
                if cobj.get("enabled").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                if py_text_or_empty(cobj.get("provider_access_id")) != provider_access_id {
                    continue;
                }
                let cred_id = py_text_or_empty(cobj.get("credential_id"));
                let rev_entry = revoked_map.get(&(cred_id, creator_id.clone(), model_id.clone()));
                if rev_entry.is_some_and(|(revoked, _)| *revoked) {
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
                let mut reachable: BTreeSet<String> = newly_bound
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
                if let Some((_, excl_wires)) = rev_entry {
                    reachable.retain(|w| !excl_wires.contains(w));
                }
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

/// Port of `catalog_merge.defer_incomplete_discovered_models(incoming, existing_models=...)`.
pub fn defer_incomplete_discovered_models(
    incoming: &mut Value,
    existing_models: &[Value],
    defaults: &crate::model_defaults::ModelDefaultsTable,
    extra_thinking_formats: &[String],
    release_dates: &Map<String, Value>,
    official_pricing_rows: &Map<String, Value>,
    pricing_model_ids: &BTreeSet<String>,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Result<(), RoutingError> {
    let known: BTreeSet<(String, String)> = existing_models
        .iter()
        .filter_map(as_plain_object)
        .map(|r| {
            (
                py_text_or_empty(r.get("creator_id")),
                py_text_or_empty(r.get("model_id")),
            )
        })
        .collect();
    let projected = crate::registration::public_projection_document(
        incoming,
        defaults,
        extra_thinking_formats,
        release_dates,
        official_pricing_rows,
        media_facts,
    )?;
    let mut deferred: BTreeSet<(String, String)> = BTreeSet::new();
    if let Some(arr) = projected.get("models").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                let key = (
                    py_text_or_empty(obj.get("creator_id")),
                    py_text_or_empty(obj.get("model_id")),
                );
                if !known.contains(&key)
                    && !crate::registration::registration_missing_fields(
                        row,
                        defaults,
                        pricing_model_ids,
                        media_facts,
                        registered_dialects,
                    )
                    .is_empty()
                {
                    deferred.insert(key);
                }
            }
        }
    }
    if deferred.is_empty() {
        return Ok(());
    }
    let Some(inc) = incoming.as_object_mut() else {
        return Ok(());
    };
    if let Some(models) = inc.get_mut("models").and_then(Value::as_array_mut) {
        models.retain(|r| {
            as_plain_object(r).is_none_or(|o| {
                !deferred.contains(&(
                    py_text_or_empty(o.get("creator_id")),
                    py_text_or_empty(o.get("model_id")),
                ))
            })
        });
    }
    let mut pending_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(offerings) = inc.get_mut("offerings").and_then(Value::as_array_mut) {
        for offering in offerings.iter_mut() {
            let Some(off) = offering.as_object_mut() else {
                continue;
            };
            let key = off.get("model").and_then(as_plain_object).map(|m| {
                (
                    py_text_or_empty(m.get("creator_id")),
                    py_text_or_empty(m.get("model_id")),
                )
            });
            if let Some((c, m)) = key {
                if deferred.contains(&(c, m.clone())) {
                    off.insert(
                        "identity_state".into(),
                        Value::String("pending_identity".to_owned()),
                    );
                    off.insert("pending_model_id".into(), Value::String(m));
                    off.remove("model");
                    pending_ids.insert(py_text_or_empty(off.get("offering_id")));
                }
            }
        }
    }
    if let Some(deps) = inc.get_mut("deployments").and_then(Value::as_array_mut) {
        for dep in deps.iter_mut() {
            if let Some(dobj) = dep.as_object_mut() {
                if pending_ids.contains(&py_text_or_empty(dobj.get("offering_id"))) {
                    dobj.insert(
                        "identity_confidence".into(),
                        Value::String("pending".to_owned()),
                    );
                }
            }
        }
    }
    if let Some(creds) = inc.get_mut("credentials").and_then(Value::as_array_mut) {
        for cred in creds.iter_mut() {
            if let Some(models) = cred
                .as_object_mut()
                .and_then(|c| c.get_mut("authorization"))
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut("models"))
                .and_then(Value::as_array_mut)
            {
                models.retain(|r| {
                    as_plain_object(r).is_none_or(|o| {
                        !deferred.contains(&(
                            py_text_or_empty(o.get("creator_id")),
                            py_text_or_empty(o.get("model_id")),
                        ))
                    })
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defer_incomplete_moves_unknown_incomplete_models_to_pending() {
        let mut incoming = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 0,
            "creators": [{"creator_id": "acme", "name": "Acme"}],
            "models": [{
                "creator_id": "acme",
                "model_id": "draft-1",
                "display_name": "Draft 1",
                "capabilities": ["text"],
                "context_window": 128000,
                "quality_rank": 1,
                "lifecycle": "active"
            }],
            "providers": [{"provider_id": "p1", "name": "P1", "brand": "acme", "scope": "public"}],
            "provider_accesses": [{"provider_access_id": "pa1", "provider_id": "p1", "display_name": "P1", "enabled": true, "quota_policy": {}}],
            "connections": [{"connection_id": "c1", "provider_access_id": "pa1", "base_url": "https://api.example.invalid/v1", "protocol": "openai", "enabled": true, "extra_headers": {}}],
            "credentials": [{
                "credential_id": "k1",
                "provider_access_id": "pa1",
                "kind": "api_key",
                "secret_reference": "mrs_1",
                "key_hint": "****",
                "enabled": true,
                "quota_policy": {},
                "authorization": {
                    "connection_ids": ["c1"],
                    "models": [{"creator_id": "acme", "model_id": "draft-1"}]
                }
            }],
            "offerings": [{
                "offering_id": "o1",
                "provider_access_id": "pa1",
                "identity_state": "confirmed",
                "model": {"creator_id": "acme", "model_id": "draft-1"},
                "capabilities": ["text"],
                "context_window": 128000,
                "enabled": true
            }],
            "deployments": [{
                "deployment_id": "d1",
                "offering_id": "o1",
                "connection_id": "c1",
                "wire_model_id": "draft-1",
                "identity_confidence": "high",
                "probe_status": "passed",
                "enabled": true
            }]
        });
        defer_incomplete_discovered_models(
            &mut incoming,
            &[],
            &crate::model_defaults::ModelDefaultsTable::default(),
            &[],
            &Map::new(),
            &Map::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(incoming["models"].as_array().unwrap().is_empty());
        assert_eq!(
            incoming["offerings"][0]["identity_state"],
            "pending_identity"
        );
        assert_eq!(incoming["offerings"][0]["pending_model_id"], "draft-1");
        assert_eq!(incoming["deployments"][0]["identity_confidence"], "pending");
        assert!(incoming["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn inherit_discovered_metadata_inherits_missing_fields_preserves_overrides_and_skips_ambiguous()
    {
        let models = vec![
            json!({
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "capabilities": ["chat", "vision"],
                "context_window": 128_000,
            }),
            json!({
                "creator_id": "acme-a",
                "model_id": "shared",
                "capabilities": ["chat"],
                "context_window": 32_000,
            }),
            json!({
                "creator_id": "acme-b",
                "model_id": "shared",
                "capabilities": ["vision"],
                "context_window": 64_000,
            }),
        ];
        let rows = vec![
            // Missing caps & context -> inherits both from unique match.
            json!({"model_id": "gpt-5.4"}),
            // Explicit capabilities & context_length -> preserves overrides, marks inherited_model_fields empty.
            json!({"model_id": "gpt-5.4", "capabilities": ["chat"], "context_length": 64_000}),
            // Ambiguous model name -> stays un-inherited (does not pick arbitrarily).
            json!({"model_id": "shared"}),
        ];

        let out = inherit_discovered_metadata(&rows, &models).unwrap();
        assert_eq!(out[0]["capabilities"], json!(["chat", "vision"]));
        assert_eq!(out[0]["context_window"], 128_000);
        assert_eq!(
            out[0]["inherited_model_fields"],
            json!(["capabilities", "context_window"])
        );

        assert_eq!(out[1]["capabilities"], json!(["chat"]));
        assert_eq!(out[1]["context_window"], 64_000);
        assert_eq!(out[1]["inherited_model_fields"], json!([]));

        assert!(out[2].get("capabilities").is_none());
        assert!(out[2].get("context_window").is_none());
    }

    #[test]
    fn reconcile_catalog_identities_binds_pending_offerings_clamps_bounds_and_updates_grants() {
        let mut doc = json!({
            "models": [{
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "capabilities": ["chat", "vision"],
                "context_window": 128_000,
            }],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "openrouter"},
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex"},
            ],
            "credentials": [
                {
                    "credential_id": "k-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "authorization": {"connection_ids": ["c-1"], "models": []}
                },
                {
                    "credential_id": "k-codex",
                    "provider_access_id": "pa-codex",
                    "kind": "oauth",
                    "authorization": {"connection_ids": ["c-codex"], "models": []}
                },
            ],
            "offerings": [
                {
                    "offering_id": "o-pending",
                    "provider_access_id": "pa-1",
                    "identity_state": "pending_identity",
                    "pending_model_id": "openai/gpt-5.4",
                    "capabilities": ["chat", "nonexistent_cap"],
                    "context_window": 999_999,
                    "enabled": true,
                },
                {
                    "offering_id": "o-codex",
                    "provider_access_id": "pa-codex",
                    "identity_state": "pending_identity",
                    "pending_model_id": "gpt-5.4",
                    "capabilities": ["chat"],
                    "context_window": 128_000,
                    "enabled": true,
                },
            ],
            "deployments": [
                {
                    "deployment_id": "d-reachable",
                    "offering_id": "o-pending",
                    "connection_id": "c-1",
                    "wire_model_id": "openai/gpt-5.4",
                    "identity_confidence": "pending",
                },
                {
                    "deployment_id": "d-unreachable",
                    "offering_id": "o-pending",
                    "connection_id": "c-other",
                    "wire_model_id": "openai/gpt-5.4-unauth",
                    "identity_confidence": "pending",
                },
                {
                    "deployment_id": "d-codex",
                    "offering_id": "o-codex",
                    "connection_id": "c-codex",
                    "wire_model_id": "gpt-5.4",
                    "identity_confidence": "pending",
                },
            ]
        });

        let confirmed_count = reconcile_catalog_identities(&mut doc, None).unwrap();
        assert_eq!(confirmed_count, 2);

        // Pending offering bound to official model, capabilities filtered, context clamped.
        assert_eq!(doc["offerings"][0]["identity_state"], "confirmed");
        assert!(doc["offerings"][0].get("pending_model_id").is_none());
        assert_eq!(
            doc["offerings"][0]["model"],
            json!({"creator_id": "openai", "model_id": "gpt-5.4"})
        );
        assert_eq!(doc["offerings"][0]["capabilities"], json!(["chat"]));
        assert_eq!(doc["offerings"][0]["context_window"], 128_000);
        assert_eq!(doc["deployments"][0]["identity_confidence"], "high");

        // Non-codex credential granted model with unreachable wire excluded; oauth_codex left untouched.
        assert_eq!(
            doc["credentials"][0]["authorization"]["models"],
            json!([{
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "excluded_wire_model_ids": ["openai/gpt-5.4-unauth"],
            }])
        );
        assert_eq!(doc["credentials"][1]["authorization"]["models"], json!([]));
    }

    #[test]
    fn merge_missing_catalog_entities_is_idempotent_and_rejects_invalid_identities() {
        let mut doc = json!({
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{"creator_id": "openai", "model_id": "gpt-5.4"}],
        });
        let incoming = json!({
            "creators": [
                {"creator_id": "openai", "name": "Duplicate"},
                {"creator_id": "anthropic", "name": "Anthropic"},
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5.4"},
                {"creator_id": "anthropic", "model_id": "claude-4.5"},
            ],
        });

        merge_missing_catalog_entities(&mut doc, &incoming).unwrap();
        assert_eq!(doc["creators"].as_array().unwrap().len(), 2);
        assert_eq!(doc["creators"][0]["name"], "OpenAI");
        assert_eq!(doc["creators"][1]["creator_id"], "anthropic");
        assert_eq!(doc["models"].as_array().unwrap().len(), 2);

        // Second call is a no-op.
        merge_missing_catalog_entities(&mut doc, &incoming).unwrap();
        assert_eq!(doc["creators"].as_array().unwrap().len(), 2);
        assert_eq!(doc["models"].as_array().unwrap().len(), 2);

        // Missing or empty identity field rejected with exact field.
        let bad = merge_missing_catalog_entities(
            &mut doc,
            &json!({"models": [{"creator_id": "anthropic", "model_id": ""}]}),
        )
        .unwrap_err();
        assert_eq!(bad.field, "models");
        assert_eq!(bad.message, "invalid catalog identity");
    }

    #[test]
    fn reconcile_resolves_prefixed_free_effort_and_case_variants_without_collapsing_dated_snapshots(
    ) {
        let mut doc = json!({
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                    "context_window": 1_050_000,
                },
                {
                    "creator_id": "openai",
                    "model_id": "gpt-5.4",
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_050_000,
                },
                {
                    "creator_id": "google",
                    "model_id": "gemini-4-neon",
                    "capabilities": ["text", "vision", "thinking"],
                    "context_window": 1_048_576,
                },
                {
                    "creator_id": "minimax",
                    "model_id": "MiniMax-M4",
                    "capabilities": ["text", "thinking"],
                    "context_window": 1_000_000,
                },
                {
                    "creator_id": "zhipu",
                    "model_id": "glm-5.4",
                    "capabilities": ["text", "thinking"],
                    "context_window": 1_000_000,
                },
            ],
            "offerings": [
                {
                    "offering_id": "off-astra-prefixed",
                    "provider_id": "openrouter",
                    "identity_state": "pending_identity",
                    "pending_model_id": "openai/gpt-6.3-astra",
                    "wire_model_id": "openai/gpt-6.3-astra",
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "enabled": false,
                },
                {
                    "offering_id": "off-gemini-models-prefix",
                    "provider_id": "antigravity",
                    "identity_state": "pending_identity",
                    "pending_model_id": "models/gemini-4-neon-high",
                    "wire_model_id": "models/gemini-4-neon-high",
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "enabled": true,
                },
                {
                    "offering_id": "off-minimax-free-case",
                    "provider_id": "opencode",
                    "identity_state": "pending_identity",
                    "pending_model_id": "opencode/minimax-m4-free",
                    "wire_model_id": "opencode/minimax-m4-free",
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "enabled": true,
                },
                {
                    "offering_id": "off-zhipu-zai-org",
                    "provider_id": "gateway",
                    "identity_state": "pending_identity",
                    "pending_model_id": "zai-org/GLM-5.4:free",
                    "wire_model_id": "zai-org/GLM-5.4:free",
                    "capabilities": ["text"],
                    "context_window": 32_768,
                    "enabled": true,
                },
                {
                    "offering_id": "off-dated-snapshot",
                    "provider_id": "openai",
                    "identity_state": "pending_identity",
                    "pending_model_id": "gpt-5.4-2026-03-05",
                    "wire_model_id": "gpt-5.4-2026-03-05",
                    "capabilities": ["text"],
                    "context_window": 1_050_000,
                    "enabled": true,
                },
            ],
            "deployments": [],
            "credentials": [],
        });

        reconcile_catalog_identities(&mut doc, None).unwrap();

        // 1. Prefixed openai/gpt-6.3-astra confirms, upgrades 32k placeholder ctx & caps, keeps enabled=false!
        assert_eq!(doc["offerings"][0]["identity_state"], "confirmed");
        assert_eq!(
            doc["offerings"][0]["model"],
            json!({"creator_id": "openai", "model_id": "gpt-6.3-astra"})
        );
        assert_eq!(doc["offerings"][0]["context_window"], 1_050_000);
        assert_eq!(doc["offerings"][0]["enabled"], false);
        assert_eq!(
            doc["offerings"][0]["capabilities"],
            json!(["audio_chat", "text", "thinking", "video", "vision"])
        );

        // 2. models/gemini-4-neon-high confirms via models/ + effort suffix.
        assert_eq!(doc["offerings"][1]["identity_state"], "confirmed");
        assert_eq!(
            doc["offerings"][1]["model"],
            json!({"creator_id": "google", "model_id": "gemini-4-neon"})
        );
        assert_eq!(doc["offerings"][1]["context_window"], 1_048_576);

        // 3. opencode/minimax-m4-free confirms via namespace + -free + case-insensitive lookup.
        assert_eq!(doc["offerings"][2]["identity_state"], "confirmed");
        assert_eq!(
            doc["offerings"][2]["model"],
            json!({"creator_id": "minimax", "model_id": "MiniMax-M4"})
        );

        // 4. zai-org/GLM-5.4:free confirms via namespace + :free + case-insensitive lookup.
        assert_eq!(doc["offerings"][3]["identity_state"], "confirmed");
        assert_eq!(
            doc["offerings"][3]["model"],
            json!({"creator_id": "zhipu", "model_id": "glm-5.4"})
        );

        // 5. Dated official snapshot MUST NOT collapse into rolling gpt-5.4 (MODEL_REGISTRATION.md rule).
        assert_eq!(doc["offerings"][4]["identity_state"], "pending_identity");
    }
}
