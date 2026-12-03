//! World model catalog sync, media-kind convergence, and retired-model pruning —
//! ported from `lib/model_routing/world_catalog.py` and `lib/model_routing/model_defaults.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::catalog::reconcile_catalog_identities;
use crate::creator_identity::{canonical_key, merge_keys};
use crate::display_names::{is_derived_display_name, resolve_display_name};
use crate::domain::empty_document;
use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty, py_truthy};
use crate::metadata_migration::{reconcile_generated_model_context, reconcile_offering_metadata};
use crate::migration::creator_row;
use crate::model_defaults::{apply_model_defaults, ModelDefaultsTable};
use crate::offering::inherited_model_fields_val;
use crate::registration::{
    caps_set, model_kind_for_caps, project_normalized_document, registration_missing_fields,
    task_capabilities_for_kind,
};
use crate::rpc::RoutingError;

const DEFAULT_CONTEXT_WINDOW: i64 = 128_000;

/// Port of `model_defaults.converge_media_kinds(document)`.
pub fn converge_media_kinds(
    document: &mut Value,
    media_facts: &BTreeMap<(String, String), Value>,
) -> Result<Vec<String>, RoutingError> {
    let Some(doc) = document.as_object_mut() else {
        return Ok(Vec::new());
    };
    let mut explicit: BTreeSet<(String, String)> = BTreeSet::new();
    if let Some(offerings) = doc.get("offerings").and_then(Value::as_array) {
        for row in offerings {
            let Some(oobj) = as_plain_object(row) else {
                continue;
            };
            let Some(mref) = oobj.get("model").and_then(as_plain_object) else {
                continue;
            };
            let inherited = inherited_model_fields_val(row)?;
            if !inherited.iter().any(|f| f == "capabilities") {
                explicit.insert((
                    py_text_or_empty(mref.get("creator_id")),
                    py_text_or_empty(mref.get("model_id")),
                ));
            }
        }
    }
    let mut converged = Vec::new();
    if let Some(models) = doc.get_mut("models").and_then(Value::as_array_mut) {
        for row in models.iter_mut() {
            let Some(mobj) = row.as_object_mut() else {
                continue;
            };
            let state = mobj.get("registration_state").and_then(Value::as_str);
            if !matches!(state, Some("pending_metadata" | "pending_validation")) {
                continue;
            }
            if mobj
                .get("registration_metadata")
                .is_some_and(|v| !v.is_null())
            {
                continue;
            }
            let creator_id = py_text_or_empty(mobj.get("creator_id"));
            let model_id = py_text_or_empty(mobj.get("model_id"));
            if explicit.contains(&(creator_id.clone(), model_id.clone())) {
                continue;
            }
            let Some(facts) = media_facts
                .get(&(creator_id, model_id.clone()))
                .and_then(as_plain_object)
            else {
                continue;
            };
            let Some(target_kind) = facts.get("kind").and_then(Value::as_str) else {
                continue;
            };
            let cur_caps = caps_set(mobj.get("capabilities"));
            if model_kind_for_caps(&cur_caps) == target_kind {
                continue;
            }
            if let Some(target_caps) = task_capabilities_for_kind(target_kind) {
                mobj.insert(
                    "capabilities".into(),
                    Value::Array(
                        target_caps
                            .iter()
                            .map(|c| Value::String((*c).to_owned()))
                            .collect(),
                    ),
                );
                mobj.entry("inference_profile".to_owned())
                    .or_insert_with(|| json!({"reasoning": {"support": "unsupported"}}));
                converged.push(model_id);
            }
        }
    }
    Ok(converged)
}

/// Port of `world_catalog._adopt_declared_name(model, template_row)`.
pub fn adopt_declared_name(
    model: &mut Map<String, Value>,
    template_row: Option<&Map<String, Value>>,
    price_names: &Map<String, Value>,
) -> bool {
    let model_id = py_text_or_empty(model.get("model_id"));
    let declared = template_row
        .and_then(|t| t.get("display_name"))
        .and_then(Value::as_str);
    let current = model.get("display_name").and_then(Value::as_str);
    let price = price_names
        .get(&crate::display_names::spelling_key(&model_id))
        .and_then(Value::as_str);
    let is_derived = match current {
        None => true,
        Some(name) => is_derived_display_name(name, &model_id, price),
    };
    if !is_derived {
        return false;
    }
    let resolved = resolve_display_name(&model_id, declared, price);
    if current == Some(resolved.as_str()) {
        return false;
    }
    model.insert("display_name".into(), Value::String(resolved));
    true
}

/// Port of `world_catalog._retired_model_keys(templates)`.
pub fn retired_model_keys(templates: &[Value]) -> BTreeSet<String> {
    let mut retired = BTreeSet::new();
    for template in templates {
        if let Some(arr) = template.get("retired_model_ids").and_then(Value::as_array) {
            for item in arr {
                let mid = py_text_or_empty(Some(item));
                let key = canonical_key(&mid);
                if !key.is_empty() {
                    retired.insert(key);
                }
            }
        }
    }
    retired
}

/// Port of `world_catalog._compile_world_catalog` assembly over compiled template bundles.
pub fn assemble_world_catalog(
    directory: &[Value],
    media_directory: &[Value],
    compiled_bundles: &[Value],
) -> Value {
    let mut creators: Map<String, Value> = Map::new();
    let mut models_order: Vec<(String, String)> = Vec::new();
    let mut models: BTreeMap<(String, String), Value> = BTreeMap::new();
    let mut supply: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();

    for row in directory {
        if let Some(obj) = as_plain_object(row) {
            let key = (
                py_text_or_empty(obj.get("creator_id")),
                py_text_or_empty(obj.get("model_id")),
            );
            if !models.contains_key(&key) {
                models_order.push(key.clone());
            }
            models.insert(key, row.clone());
        }
    }
    for row in media_directory {
        if let Some(obj) = as_plain_object(row) {
            let key = (
                py_text_or_empty(obj.get("creator_id")),
                py_text_or_empty(obj.get("model_id")),
            );
            if let std::collections::btree_map::Entry::Vacant(e) = models.entry(key.clone()) {
                models_order.push(key);
                e.insert(row.clone());
            }
        }
    }
    for item in compiled_bundles {
        let Some(pair) = item.as_array() else {
            continue;
        };
        if pair.len() < 2 {
            continue;
        }
        let tkey = py_text_or_empty(pair.first());
        let Some(bundle) = as_plain_object(&pair[1]) else {
            continue;
        };
        if let Some(arr) = bundle.get("creators").and_then(Value::as_array) {
            for row in arr {
                if let Some(cid) = row.get("creator_id").and_then(Value::as_str) {
                    creators
                        .entry(cid.to_owned())
                        .or_insert_with(|| row.clone());
                }
            }
        }
        if let Some(arr) = bundle.get("models").and_then(Value::as_array) {
            for row in arr {
                if let Some(obj) = as_plain_object(row) {
                    let key = (
                        py_text_or_empty(obj.get("creator_id")),
                        py_text_or_empty(obj.get("model_id")),
                    );
                    if let std::collections::btree_map::Entry::Vacant(e) = models.entry(key.clone())
                    {
                        models_order.push(key);
                        e.insert(row.clone());
                    }
                }
            }
        }
        let mut wires: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        if let Some(deps) = bundle.get("deployments").and_then(Value::as_array) {
            for dep in deps {
                if let Some(dobj) = as_plain_object(dep) {
                    let oid = py_text_or_empty(dobj.get("offering_id"));
                    let wire = dobj
                        .get("wire_model_id")
                        .cloned()
                        .unwrap_or(Value::String(String::new()));
                    wires.entry(oid).or_default().push(wire);
                }
            }
        }
        if let Some(offs) = bundle.get("offerings").and_then(Value::as_array) {
            for off in offs {
                let Some(oobj) = as_plain_object(off) else {
                    continue;
                };
                let Some(ref_obj) = oobj.get("model").and_then(as_plain_object) else {
                    continue;
                };
                let key = (
                    py_text_or_empty(ref_obj.get("creator_id")),
                    py_text_or_empty(ref_obj.get("model_id")),
                );
                let oid = py_text_or_empty(oobj.get("offering_id"));
                supply.entry(key).or_default().push(json!({
                    "template": tkey,
                    "wire_model_ids": wires.get(&oid).cloned().unwrap_or_default(),
                    "context_window": oobj.get("context_window").cloned().unwrap_or(Value::Null),
                    "capabilities": oobj.get("capabilities").cloned().unwrap_or_else(|| json!([])),
                    "actual_pricing": oobj.get("actual_pricing").cloned().unwrap_or(Value::Null),
                }));
            }
        }
    }
    for row in media_directory {
        if let Some(cid) = row.get("creator_id").and_then(Value::as_str) {
            creators
                .entry(cid.to_owned())
                .or_insert_with(|| creator_row(cid));
        }
    }
    let ordered_models: Vec<Value> = models_order
        .into_iter()
        .filter_map(|k| models.remove(&k))
        .collect();
    let supply_rows: Vec<Value> = supply
        .into_iter()
        .map(|((c, m), entries)| json!([c, m, entries]))
        .collect();
    json!({
        "creators": creators.into_values().collect::<Vec<Value>>(),
        "models": ordered_models,
        "supply": supply_rows,
    })
}

/// Filter compiled catalog models to publishable ones and inspect current document sync flags.
#[allow(clippy::too_many_arguments)]
pub fn wc_prepare_sync(
    current: &Value,
    creators: &[Value],
    models: &[Value],
    templates: &[Value],
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    release_dates: &Map<String, Value>,
    official_pricing_rows: &Map<String, Value>,
    pricing_model_ids: &BTreeSet<String>,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Result<Value, RoutingError> {
    let mut catalog = empty_document(0);
    if let Some(cobj) = catalog.as_object_mut() {
        cobj.insert("creators".into(), Value::Array(creators.to_vec()));
        cobj.insert("models".into(), Value::Array(models.to_vec()));
    }
    let normalized =
        crate::domain::normalize_document(&catalog, None, defaults, extra_thinking_formats)?;
    let projected = project_normalized_document(
        normalized,
        release_dates,
        official_pricing_rows,
        media_facts,
    );
    let mut publishable_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut withheld: Vec<Value> = Vec::new();
    if let Some(pmodels) = projected.get("models").and_then(Value::as_array) {
        for row in pmodels {
            if let Some(obj) = as_plain_object(row) {
                let c = py_text_or_empty(obj.get("creator_id"));
                let m = py_text_or_empty(obj.get("model_id"));
                let missing = registration_missing_fields(
                    row,
                    defaults,
                    pricing_model_ids,
                    media_facts,
                    registered_dialects,
                );
                if missing.is_empty() {
                    publishable_keys.insert((c, m));
                } else {
                    withheld.push(json!({"creator_id": c, "model_id": m, "missing": missing}));
                }
            }
        }
    }
    let publishable: Vec<Value> = models
        .iter()
        .filter(|r| {
            as_plain_object(r).is_some_and(|o| {
                publishable_keys.contains(&(
                    py_text_or_empty(o.get("creator_id")),
                    py_text_or_empty(o.get("model_id")),
                ))
            })
        })
        .cloned()
        .collect();

    let empty = Map::new();
    let doc = as_plain_object(current).unwrap_or(&empty);
    let unmarked_offerings = doc
        .get("offerings")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|o| {
                as_plain_object(o).is_some_and(|m| !m.contains_key("inherited_model_fields"))
            })
        });
    let mig = doc.get("migration").and_then(as_plain_object);
    let cutover_receipt_id = mig
        .map(|m| py_text_or_empty(m.get("receipt_id")))
        .unwrap_or_default();
    let context_repair_pending = !cutover_receipt_id.is_empty()
        && mig
            .and_then(|m| m.get("context_repair_receipt_id"))
            .and_then(Value::as_str)
            != Some(cutover_receipt_id.as_str());
    let defaulted_models = context_repair_pending
        && doc
            .get("models")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|r| {
                    as_plain_object(r).is_some_and(|m| {
                        m.get("context_window").and_then(as_exact_i64)
                            == Some(DEFAULT_CONTEXT_WINDOW)
                            && !py_truthy(m.get("registration_metadata"))
                    })
                })
            });
    let retired: Vec<Value> = retired_model_keys(templates)
        .into_iter()
        .map(Value::String)
        .collect();

    Ok(json!({
        "publishable_models": publishable,
        "withheld": withheld,
        "retired_keys": retired,
        "unmarked_offerings": unmarked_offerings,
        "cutover_receipt_id": cutover_receipt_id,
        "context_repair_pending": context_repair_pending,
        "defaulted_models": defaulted_models,
    }))
}

/// Apply one complete world-catalog sync mutation pass to `working` in Rust.
#[allow(clippy::too_many_arguments)]
pub fn wc_apply_sync_pass(
    mut working: Value,
    creators: &[Value],
    models: &[Value],
    templates: &[Value],
    retired_keys: &BTreeSet<String>,
    legacy_receipt: Option<&Value>,
    historical_contexts: &Map<String, Value>,
    generated_contexts: &BTreeSet<(String, String)>,
    official_directory: &[Value],
    cutover_receipt_id: &str,
    context_repair_pending: bool,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    price_names: &Map<String, Value>,
    media_facts: &BTreeMap<(String, String), Value>,
) -> Result<Value, RoutingError> {
    let mut catalog_keys: BTreeSet<String> = BTreeSet::new();
    let mut baseline: BTreeMap<(String, String), Value> = BTreeMap::new();
    for row in models {
        if let Some(obj) = as_plain_object(row) {
            let mid = py_text_or_empty(obj.get("model_id"));
            let dn = obj.get("display_name").and_then(Value::as_str);
            catalog_keys.extend(merge_keys(&mid, dn));
            baseline.insert((py_text_or_empty(obj.get("creator_id")), mid), row.clone());
        }
    }

    let is_prunable = |row: &Value| -> bool {
        let Some(obj) = as_plain_object(row) else {
            return false;
        };
        let mid = py_text_or_empty(obj.get("model_id"));
        let dn = obj.get("display_name").and_then(Value::as_str);
        let keys = merge_keys(&mid, dn);
        keys.iter().any(|k| retired_keys.contains(k))
            && !keys.iter().any(|k| catalog_keys.contains(k))
    };

    let mut pruned_count: usize = 0;
    let mut pruned_changed = false;
    if !retired_keys.is_empty() {
        if let Some(wmodels) = working.get_mut("models").and_then(Value::as_array_mut) {
            let mut kept = Vec::with_capacity(wmodels.len());
            for row in wmodels.drain(..) {
                if is_prunable(&row) {
                    pruned_count += 1;
                    pruned_changed = true;
                } else {
                    kept.push(row);
                }
            }
            *wmodels = kept;
        }
    }

    let mut present_creators: BTreeSet<String> = working
        .get("creators")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    r.get("creator_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut present_keys: BTreeSet<String> = BTreeSet::new();
    if let Some(wmodels) = working.get("models").and_then(Value::as_array) {
        for row in wmodels {
            if let Some(obj) = as_plain_object(row) {
                let mid = py_text_or_empty(obj.get("model_id"));
                let dn = obj.get("display_name").and_then(Value::as_str);
                present_keys.extend(merge_keys(&mid, dn));
            }
        }
    }

    let mut creators_added: usize = 0;
    if let Some(wcreators) = working.get_mut("creators").and_then(Value::as_array_mut) {
        for row in creators {
            if let Some(cid) = row.get("creator_id").and_then(Value::as_str) {
                if present_creators.insert(cid.to_owned()) {
                    wcreators.push(row.clone());
                    creators_added += 1;
                }
            }
        }
    }

    let mut models_added: usize = 0;
    if let Some(wmodels) = working.get_mut("models").and_then(Value::as_array_mut) {
        for row in models {
            if let Some(obj) = as_plain_object(row) {
                let mid = py_text_or_empty(obj.get("model_id"));
                let dn = obj.get("display_name").and_then(Value::as_str);
                let keys = merge_keys(&mid, dn);
                if keys.iter().any(|k| present_keys.contains(k)) {
                    continue;
                }
                present_keys.extend(keys);
                wmodels.push(row.clone());
                models_added += 1;
            }
        }
    }

    // Repair metadata (all 6 steps natively in Rust!)
    let kinds_converged = converge_media_kinds(&mut working, media_facts)?;
    let mut profiles_filled: usize = 0;
    let mut display_names_filled: usize = 0;
    if let Some(wmodels) = working.get_mut("models").and_then(Value::as_array_mut) {
        for row in wmodels.iter_mut() {
            let Some(mobj) = row.as_object_mut() else {
                continue;
            };
            let key = (
                py_text_or_empty(mobj.get("creator_id")),
                py_text_or_empty(mobj.get("model_id")),
            );
            let base = baseline.get(&key);
            if apply_model_defaults(mobj, base, defaults)? {
                profiles_filled += 1;
            }
            if adopt_declared_name(mobj, base.and_then(as_plain_object), price_names) {
                display_names_filled += 1;
            }
        }
    }
    let identities_bound = reconcile_catalog_identities(&mut working, None)?;
    let metadata_migrated = reconcile_offering_metadata(
        &mut working,
        templates,
        legacy_receipt,
        historical_contexts,
        price_names,
        defaults,
        extra_thinking_formats,
    )?
    .len();
    let repaired_contexts = if generated_contexts.is_empty() {
        Vec::new()
    } else {
        reconcile_generated_model_context(&mut working, generated_contexts, official_directory)?
    };

    let mut marked = false;
    if context_repair_pending {
        if let Some(mig) = working.get_mut("migration").and_then(Value::as_object_mut) {
            if mig.get("receipt_id").and_then(Value::as_str) == Some(cutover_receipt_id)
                && mig.get("context_repair_receipt_id").and_then(Value::as_str)
                    != Some(cutover_receipt_id)
            {
                mig.insert(
                    "context_repair_receipt_id".into(),
                    Value::String(cutover_receipt_id.to_owned()),
                );
                marked = true;
            }
        }
    }

    let changed = creators_added > 0
        || models_added > 0
        || pruned_changed
        || marked
        || profiles_filled > 0
        || display_names_filled > 0
        || identities_bound > 0
        || metadata_migrated > 0
        || !repaired_contexts.is_empty()
        || !kinds_converged.is_empty();

    Ok(json!({
        "document": working,
        "changed": changed,
        "summary": {
            "added": models_added,
            "creators_added": creators_added,
            "pruned": pruned_count,
            "profiles_filled": profiles_filled,
            "display_names_filled": display_names_filled,
            "identities_bound": identities_bound,
            "metadata_migrated": metadata_migrated,
            "model_contexts_repaired": repaired_contexts.len(),
            "media_kinds_converged": kinds_converged.len(),
        },
        "repaired_contexts": repaired_contexts,
        "converged_kinds": kinds_converged,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converge_media_kinds_updates_unevidenced_drafts_only() {
        let mut doc = json!({
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "tts-1",
                    "capabilities": ["text"],
                    "registration_state": "pending_metadata"
                },
                {
                    "creator_id": "openai",
                    "model_id": "gpt-5",
                    "capabilities": ["text"],
                    "registration_state": "ready"
                }
            ],
            "offerings": []
        });
        let mut facts = BTreeMap::new();
        facts.insert(
            ("openai".into(), "tts-1".into()),
            json!({"kind": "speech_synthesis"}),
        );
        let converged = converge_media_kinds(&mut doc, &facts).unwrap();
        assert_eq!(converged, vec!["tts-1"]);
        assert_eq!(doc["models"][0]["capabilities"], json!(["tts"]));
    }

    #[test]
    fn retired_keys_and_adopt_declared_name_work() {
        let templates = vec![json!({"retired_model_ids": ["DeepSeek-Chat"]})];
        let keys = retired_model_keys(&templates);
        assert!(keys.contains(&canonical_key("deepseek-chat")));

        let mut model =
            json!({"model_id": "deepseek-v4.1-flash", "display_name": "deepseek-v4.1-flash"})
                .as_object()
                .unwrap()
                .clone();
        let changed = adopt_declared_name(&mut model, None, &Map::new());
        assert!(changed);
        assert_eq!(model["display_name"], "DeepSeek V4.1 Flash");
    }
}
