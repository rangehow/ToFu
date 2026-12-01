//! One-way metadata provenance repair for pre-inheritance routing aggregates,
//! ported from `lib/model_routing/metadata_migration.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty, py_truthy, sha256_hex};
use crate::migration::{plan_legacy_migration, DEFAULT_CONTEXT_WINDOW};
use crate::model_defaults::{index_spelling_identities, unique_spelling_row, ModelDefaultsTable};
use crate::offering::{apply_inherited_model_fields_val, MODEL_METADATA_FIELDS};
use crate::rpc::RoutingError;

fn declared_provider_contexts(
    document: &Map<String, Value>,
    templates: &[Value],
) -> BTreeMap<String, BTreeMap<String, Value>> {
    let mut endpoints: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(conns) = document.get("connections").and_then(Value::as_array) {
        for c in conns {
            if let Some(cobj) = as_plain_object(c) {
                let aid = py_text_or_empty(cobj.get("provider_access_id"));
                let url = py_text_or_empty(cobj.get("base_url"))
                    .trim_end_matches('/')
                    .to_owned();
                endpoints.entry(aid).or_default().insert(url);
            }
        }
    }
    let mut by_url: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for tpl in templates {
        let Some(tobj) = as_plain_object(tpl) else {
            continue;
        };
        let turl = py_text_or_empty(tobj.get("base_url"))
            .trim_end_matches('/')
            .to_owned();
        if let Some(recipes) = tobj.get("offering_recipes").and_then(Value::as_array) {
            for r in recipes {
                let Some(robj) = as_plain_object(r) else {
                    continue;
                };
                let src = py_text_or_empty(robj.get("context_window_source"));
                if !src.is_empty()
                    && !matches!(
                        src.as_str(),
                        "family_estimate" | "vendor_official" | "repository_verified"
                    )
                {
                    let mid = py_text_or_empty(robj.get("model_id"));
                    let cw = robj.get("context_window").cloned().unwrap_or(Value::Null);
                    by_url.entry(turl.clone()).or_default().insert(mid, cw);
                }
            }
        }
    }
    let mut out: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for (access, urls) in endpoints {
        let mut merged = BTreeMap::new();
        for url in urls {
            if let Some(map) = by_url.get(&url) {
                for (mid, val) in map {
                    merged.insert(mid.clone(), val.clone());
                }
            }
        }
        out.insert(access, merged);
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile_offering_metadata(
    document: &mut Value,
    provider_templates: &[Value],
    legacy_receipt: Option<&Value>,
    historical_contexts: &Map<String, Value>,
    price_names: &Map<String, Value>,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Vec<Value>, RoutingError> {
    let Some(doc) = document.as_object_mut() else {
        return Ok(Vec::new());
    };
    let models_snapshot = doc
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut models: BTreeMap<(String, String), &Map<String, Value>> = BTreeMap::new();
    for m in &models_snapshot {
        if let Some(mobj) = as_plain_object(m) {
            models.insert(
                (
                    py_text_or_empty(mobj.get("creator_id")),
                    py_text_or_empty(mobj.get("model_id")),
                ),
                mobj,
            );
        }
    }
    let mut providers: BTreeMap<String, String> = BTreeMap::new();
    if let Some(arr) = doc.get("provider_accesses").and_then(Value::as_array) {
        for a in arr {
            if let Some(aobj) = as_plain_object(a) {
                providers.insert(
                    py_text_or_empty(aobj.get("provider_access_id")),
                    py_text_or_empty(aobj.get("provider_id")),
                );
            }
        }
    }
    let oauth_accesses: BTreeSet<String> = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|c| c.get("kind").and_then(Value::as_str) == Some("oauth"))
                .map(|c| py_text_or_empty(c.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();
    let mut deployments: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(arr) = doc.get("deployments").and_then(Value::as_array) {
        for d in arr {
            if let Some(dobj) = as_plain_object(d) {
                deployments
                    .entry(py_text_or_empty(dobj.get("offering_id")))
                    .or_default()
                    .push(py_text_or_empty(dobj.get("wire_model_id")));
            }
        }
    }

    let provider_contexts = declared_provider_contexts(doc, provider_templates);

    let mut receipt_fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(backup) = legacy_receipt
        .and_then(as_plain_object)
        .and_then(|r| r.get("receipt"))
        .and_then(as_plain_object)
        .and_then(|r| r.get("redacted_backup"))
        .and_then(as_plain_object)
    {
        if !backup.is_empty() {
            let empty_sc = json!({});
            let sc = backup.get("server_config").unwrap_or(&empty_sc);
            let byo = backup
                .get("byo_providers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let plan = plan_legacy_migration(
                sc,
                &byo,
                &models_snapshot,
                price_names,
                defaults,
                extra_thinking_formats,
            )?;
            if let Some(offs) = plan
                .get("document")
                .and_then(|d| d.get("offerings"))
                .and_then(Value::as_array)
            {
                for o in offs {
                    let oid = py_text_or_empty(o.get("offering_id"));
                    let fields: BTreeSet<String> = o
                        .get("inherited_model_fields")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    receipt_fields.insert(oid, fields);
                }
            }
        }
    }

    let mut changes = Vec::new();
    if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
        for off in offerings.iter_mut() {
            let Some(oobj) = off.as_object_mut() else {
                continue;
            };
            if oobj.contains_key("inherited_model_fields")
                || oobj.get("identity_state").and_then(Value::as_str) != Some("confirmed")
            {
                continue;
            }
            let Some(mref) = oobj.get("model").and_then(as_plain_object) else {
                continue;
            };
            let key = (
                py_text_or_empty(mref.get("creator_id")),
                py_text_or_empty(mref.get("model_id")),
            );
            let Some(&model) = models.get(&key) else {
                continue;
            };
            let mut reasons: BTreeMap<String, String> = BTreeMap::new();
            for &field in &MODEL_METADATA_FIELDS {
                if oobj.get(field) == model.get(field) {
                    reasons.insert(field.to_owned(), "matches_model".to_owned());
                }
            }
            let access_id = py_text_or_empty(oobj.get("provider_access_id"));
            let oid = py_text_or_empty(oobj.get("offering_id"));
            let off_ctx = oobj
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            let mod_ctx = model
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            if let Some(declared_ctx) = provider_contexts
                .get(&access_id)
                .and_then(|m| m.get(&key.1))
                .and_then(as_exact_i64)
            {
                if off_ctx == declared_ctx.min(mod_ctx) {
                    reasons.remove("context_window");
                }
            }
            if let Some(absent) = receipt_fields.get(&oid) {
                if absent.contains("context_window") && off_ctx == 128_000 {
                    reasons.insert(
                        "context_window".to_owned(),
                        "migration_receipt_missing_field".to_owned(),
                    );
                }
                if absent.contains("capabilities")
                    && oobj.get("capabilities") == Some(&json!(["text"]))
                {
                    reasons.insert(
                        "capabilities".to_owned(),
                        "migration_receipt_missing_field".to_owned(),
                    );
                }
            }
            let imported_digest =
                &sha256_hex(format!("{access_id}\0{}/{}", key.0, key.1).as_bytes())[..24];
            if oauth_accesses.contains(&access_id)
                && oid == format!("off_{imported_digest}")
                && off_ctx == 128_000
            {
                reasons.insert(
                    "context_window".to_owned(),
                    "legacy_subscription_default".to_owned(),
                );
            }
            let wires: BTreeSet<String> = deployments
                .get(&oid)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            if wires.len() == 1 {
                let wire = wires.into_iter().next().unwrap();
                let digest = &sha256_hex(format!("{access_id}\0{wire}").as_bytes())[..24];
                if oid == format!("csync-offering-{digest}") {
                    let prov_id = providers.get(&access_id).map(String::as_str).unwrap_or("");
                    let hist_key = format!("{prov_id}\0{wire}");
                    let historical = historical_contexts
                        .get(&hist_key)
                        .and_then(as_exact_i64)
                        .filter(|&w| w > 0)
                        .unwrap_or(32_768);
                    if oobj.get("capabilities") == Some(&json!(["text"]))
                        && !py_truthy(oobj.get("inference_profile"))
                    {
                        reasons.insert(
                            "capabilities".to_owned(),
                            "legacy_catalog_default".to_owned(),
                        );
                        if off_ctx == historical {
                            reasons.insert(
                                "context_window".to_owned(),
                                "legacy_catalog_default".to_owned(),
                            );
                        }
                    }
                }
            }
            let sorted_fields: Vec<Value> = reasons.keys().cloned().map(Value::String).collect();
            oobj.insert("inherited_model_fields".into(), Value::Array(sorted_fields));
            apply_inherited_model_fields_val(oobj, Some(model))?;
            let preserved_overrides: Vec<String> = MODEL_METADATA_FIELDS
                .iter()
                .filter(|&&f| !reasons.contains_key(f))
                .map(|&f| f.to_owned())
                .collect();
            let mut reasons_map = Map::new();
            for (k, v) in reasons {
                reasons_map.insert(k, Value::String(v));
            }
            changes.push(json!({
                "offering_id": oid,
                "inherited": Value::Object(reasons_map),
                "preserved_overrides": preserved_overrides,
            }));
        }
    }
    Ok(changes)
}

pub fn cutover_generated_model_contexts(
    document: &Value,
    receipt: Option<&Value>,
    price_names: &Map<String, Value>,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Vec<(String, String)>, RoutingError> {
    let Some(doc) = as_plain_object(document) else {
        return Ok(Vec::new());
    };
    let Some(record) = receipt
        .and_then(as_plain_object)
        .and_then(|r| r.get("receipt"))
        .and_then(as_plain_object)
    else {
        return Ok(Vec::new());
    };
    let Some(backup) = record.get("redacted_backup").and_then(as_plain_object) else {
        return Ok(Vec::new());
    };
    let doc_receipt_id = doc
        .get("migration")
        .and_then(as_plain_object)
        .and_then(|m| m.get("receipt_id"));
    if backup.is_empty()
        || record.get("status").and_then(Value::as_str) != Some("committed")
        || record.get("from_revision").and_then(as_exact_i64) != Some(0)
        || record.get("receipt_id") != doc_receipt_id
    {
        return Ok(Vec::new());
    }
    let candidates: BTreeSet<(String, String)> = doc
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|m| {
                    m.get("context_window").and_then(as_exact_i64) == Some(DEFAULT_CONTEXT_WINDOW)
                        && !py_truthy(m.get("registration_metadata"))
                })
                .map(|m| {
                    (
                        py_text_or_empty(m.get("creator_id")),
                        py_text_or_empty(m.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let empty_sc = json!({});
    let sc = backup.get("server_config").unwrap_or(&empty_sc);
    let byo = backup
        .get("byo_providers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let plan = plan_legacy_migration(sc, &byo, &[], price_names, defaults, extra_thinking_formats)?;
    let plan_doc = &plan["document"];

    let mut declared: BTreeMap<(String, String), Vec<bool>> = BTreeMap::new();
    if let Some(offs) = plan_doc.get("offerings").and_then(Value::as_array) {
        for off in offs {
            if let Some(mref) = off.get("model").and_then(as_plain_object) {
                let r = (
                    py_text_or_empty(mref.get("creator_id")),
                    py_text_or_empty(mref.get("model_id")),
                );
                let inherited_ctx = off
                    .get("inherited_model_fields")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("context_window")));
                declared.entry(r).or_default().push(!inherited_ctx);
            }
        }
    }
    let mut out = BTreeSet::new();
    if let Some(models) = plan_doc.get("models").and_then(Value::as_array) {
        for m in models {
            if m.get("context_window").and_then(as_exact_i64) == Some(DEFAULT_CONTEXT_WINDOW) {
                let r = (
                    py_text_or_empty(m.get("creator_id")),
                    py_text_or_empty(m.get("model_id")),
                );
                if candidates.contains(&r) {
                    if let Some(flags) = declared.get(&r) {
                        if !flags.is_empty() && !flags.iter().any(|&f| f) {
                            out.insert(r);
                        }
                    }
                }
            }
        }
    }
    Ok(out.into_iter().collect())
}

pub fn reconcile_generated_model_context(
    document: &mut Value,
    generated: &BTreeSet<(String, String)>,
    official_directory: &[Value],
) -> Result<Vec<Value>, RoutingError> {
    if generated.is_empty() {
        return Ok(Vec::new());
    }
    let Some(doc) = document.as_object_mut() else {
        return Ok(Vec::new());
    };
    let mut exact: BTreeMap<(String, String), &Value> = BTreeMap::new();
    for row in official_directory {
        exact.insert(
            (
                py_text_or_empty(row.get("creator_id")),
                py_text_or_empty(row.get("model_id")),
            ),
            row,
        );
    }
    let spelling = index_spelling_identities(official_directory);

    let mut updated_models: Vec<((String, String), Map<String, Value>)> = Vec::new();
    let mut changes = Vec::new();
    if let Some(models) = doc.get_mut("models").and_then(Value::as_array_mut) {
        for m in models.iter_mut() {
            let Some(mobj) = m.as_object_mut() else {
                continue;
            };
            let r = (
                py_text_or_empty(mobj.get("creator_id")),
                py_text_or_empty(mobj.get("model_id")),
            );
            if !generated.contains(&r)
                || mobj.get("context_window").and_then(as_exact_i64) != Some(DEFAULT_CONTEXT_WINDOW)
                || py_truthy(mobj.get("registration_metadata"))
            {
                continue;
            }
            let official = exact
                .get(&r)
                .copied()
                .or_else(|| unique_spelling_row(&spelling, Some(&r.0), &r.1));
            let Some(off_val) = official else {
                continue;
            };
            let Some(window) = off_val.get("context_window").and_then(as_exact_i64) else {
                continue;
            };
            if window <= 0 || window == DEFAULT_CONTEXT_WINDOW {
                continue;
            }
            mobj.insert("context_window".into(), Value::Number(window.into()));
            updated_models.push((r.clone(), mobj.clone()));
            changes.push(json!({
                "creator_id": r.0,
                "model_id": r.1,
                "official_model_id": py_text_or_empty(off_val.get("model_id")),
                "context_window": window,
            }));
        }
    }

    if !updated_models.is_empty() {
        if let Some(offerings) = doc.get_mut("offerings").and_then(Value::as_array_mut) {
            for (r, mobj) in &updated_models {
                let ref_val = json!({"creator_id": r.0, "model_id": r.1});
                for off in offerings.iter_mut() {
                    if let Some(oobj) = off.as_object_mut() {
                        if oobj.get("model") == Some(&ref_val) {
                            apply_inherited_model_fields_val(oobj, Some(mobj))?;
                        }
                    }
                }
            }
        }
    }

    Ok(changes)
}
