//! Register the first Codex companion supply against an already-admitted official model.

use crate::routes::model_routing::{pricing_rows_for, projection_inputs, release_dates_for};
use crate::routes::NativeRoutes;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tofu_model_routing::providers::build_discovered_provider_bundle;
use tofu_model_routing::registration::prepare_registration_document;
use tofu_oauth::accounts::{apply_bundle_to_document, ACCOUNT_FIELD};
use tofu_oauth::subscriptions::companion_api_preset;

const OPENAI_RECIPE: &str = include_str!("../../../../../../lib/model_info/data/openai.json");

pub(super) fn prepare_first_link(routes: &NativeRoutes, current: &Value) -> Option<Value> {
    let preset = companion_api_preset("codex");
    let provider_id = preset["provider_id"].as_str()?;
    if current["providers"]
        .as_array()?
        .iter()
        .any(|row| row["provider_id"] == provider_id)
        || current[ACCOUNT_FIELD]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["provider"] == "codex" && row["method"] == "api_credit")
    {
        return None;
    }

    let recipe: Value = serde_json::from_str(OPENAI_RECIPE).ok()?;
    let offerings = recipe["offering_recipes"].as_array()?;
    let inputs = projection_inputs(routes);
    let prices = pricing_rows_for(current.as_object()?, &inputs.official_pricing_rows);
    let mut models = current["models"].as_array()?.iter().filter(|model| {
        model["creator_id"] == "openai"
            && model["registration_state"] == "ready"
            && model["capabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|cap| cap == "text"))
            && model["model_id"].as_str().is_some_and(|id| {
                prices.contains_key(id)
                    && offerings.iter().any(|row| {
                        row["model_id"] == id
                            && row["capabilities"]
                                .as_array()
                                .is_some_and(|caps| caps.iter().any(|cap| cap == "text"))
                    })
            })
    });
    let model = models.next()?;
    if models.next().is_some() {
        return None;
    }
    let model_id = model["model_id"].as_str()?;
    let existing_model = std::slice::from_ref(model);
    let observed_candidate = json!([{ "model_id": model_id }]);
    let bundle = build_discovered_provider_bundle(
        &preset["provider_id"],
        &preset["label"],
        &recipe["brand"],
        &preset["default_base_url"],
        &observed_candidate,
        &preset["protocol"],
        existing_model,
        &[],
    )
    .ok()?;
    let candidate = apply_bundle_to_document(current, &bundle, true)["document"].clone();
    let releases = release_dates_for(current.as_object()?);
    let price_ids = prices.keys().cloned().collect();
    let prepared = prepare_registration_document(
        &candidate,
        current,
        &inputs.defaults,
        &[],
        &releases,
        &prices,
        &price_ids,
        &inputs.media_facts,
        &BTreeSet::new(),
    )
    .ok()?;
    let prepared_model = prepared["models"]
        .as_array()?
        .iter()
        .find(|row| row["creator_id"] == "openai" && row["model_id"] == model_id)?;
    if prepared_model["registration_state"] != "ready" {
        return None;
    }

    // Publish only the rows emitted by this bundle. Admission of a new
    // companion connection does not rewrite any existing owner's records.
    let mut updated = current.clone();
    for (collection, identity) in [
        ("providers", "provider_id"),
        ("provider_accesses", "provider_access_id"),
        ("connections", "connection_id"),
        ("offerings", "offering_id"),
        ("deployments", "deployment_id"),
    ] {
        let added = candidate[collection]
            .as_array()?
            .get(current[collection].as_array()?.len()..)?;
        let [added] = added else {
            return None;
        };
        let id = added[identity].as_str()?;
        let row = prepared[collection]
            .as_array()?
            .iter()
            .find(|row| row[identity] == id)?;
        if collection == "deployments"
            && (row["wire_model_id"] != model_id
                || row
                    .get("registration_issues")
                    .is_some_and(|issues| !issues.as_array().is_some_and(Vec::is_empty)))
        {
            return None;
        }
        updated[collection].as_array_mut()?.push(row.clone());
    }
    Some(updated)
}
