//! Enroll and rotate plan keys on the owned maintained Kimi Code membership supply.

use super::account_key_storage::{publish, KeyUpdate};
use crate::auth::AuthContext;
use crate::routes::fernet::secret_hint;
use crate::routes::model_routing::{
    empty_model_routing_document, model_routing_boundary, pricing_rows_for, projection_inputs,
    release_dates_for, validate_stored_document,
};
use crate::routes::resource_endpoint_probe::ModelCatalogProbe;
use crate::routes::{
    is_strict_int, random_hex, tenant_id_str, v4_bad_request, v4_conflict, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use tofu_mcp_and_tooling::model_info::{
    context_and_release::op_static_context_profile, ModelInfoState,
};
use tofu_model_routing::domain::MANAGED_TIER_TAGS;
use tofu_model_routing::migration::plan_legacy_migration;
use tofu_model_routing::registration::prepare_registration_document;
use tofu_model_routing::traversal::credential_authorization_val;
use tofu_oauth::accounts::{
    account_id_for_credential, accounts_apply_plan_add, accounts_apply_plan_rekey,
    accounts_check_duplicate_subject, apply_bundle_to_document, build_credential, plan_credentials,
    subject_fingerprint, validate_alias, ACCOUNT_FIELD,
};

const PLAN: &str = "kimi_code";
const CREATOR: &str = "moonshot";
const MODEL: &str = "kimi-k3.1-pro";
const PLAN_RECIPE: &str = include_str!("../../../../../../lib/model_info/data/kimi_code.json");
const CREATOR_RECIPE: &str = include_str!("../../../../../../lib/model_info/data/kimi.json");

pub(super) async fn manage(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    principal: &AuthContext,
    command: &Map<String, Value>,
) -> Response<BoxBody> {
    let unavailable = || {
        v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "subscription_account_supply_unavailable",
            "Kimi Code requires an admitted model on its maintained membership endpoint",
            path,
            request_id,
        )
    };
    let invalid = || v4_internal_error(method, "Could not update Kimi Code key", path, request_id);
    let Some(key) = command
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| {
            !key.is_empty() && key.len() <= 16_384 && key.bytes().all(|b| b.is_ascii_graphic())
        })
    else {
        return v4_bad_request(method, "Invalid Kimi Code key", path, request_id);
    };
    let recipe: Value = serde_json::from_str(PLAN_RECIPE).expect("maintained Kimi Code recipe");
    let base = recipe["base_url"]
        .as_str()
        .expect("maintained Kimi Code URL");
    if command.get("base_url").is_some_and(|url| {
        !url.as_str()
            .is_some_and(|s| s.trim().is_empty() || s.trim().trim_end_matches('/') == base)
    }) {
        return v4_bad_request(
            method,
            "Use the official Kimi Code endpoint",
            path,
            request_id,
        );
    }
    let alias = command.get("alias");
    if alias.is_some_and(|alias| !alias.is_string()) || validate_alias(alias).is_err() {
        return v4_bad_request(method, "Invalid account alias", path, request_id);
    }

    let account_id = (command["action"] == "reauth").then(|| {
        command["account_id"]
            .as_str()
            .expect("validated account ID")
    });
    let account_not_found =
        || v4_not_found(method, "Kimi Code account unavailable", path, request_id);
    let expected = is_strict_int(&command["expected_revision"]).expect("validated revision");
    let tenant = tenant_id_str(Some(principal));
    let (revision, current) = match routes
        .query("model_routing.get", model_routing_boundary(owner, &tenant))
        .await
    {
        Ok(stored) if stored.is_null() => (0, empty_model_routing_document(0)),
        Ok(stored) => {
            let Some((revision, document)) = validate_stored_document(&stored) else {
                return invalid();
            };
            (revision, Value::Object(document.clone()))
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    if revision != expected {
        return v4_conflict(method, "Model-routing revision changed", path, request_id);
    }
    let rows = match current.get(ACCOUNT_FIELD) {
        Some(Value::Array(rows)) => rows.as_slice(),
        None => &[],
        _ => return invalid(),
    };
    let peers: Vec<_> = rows
        .iter()
        .filter(|row| row["provider"] == PLAN)
        .cloned()
        .collect();
    let subject = subject_fingerprint(PLAN, key);
    if accounts_check_duplicate_subject(&peers, &subject, account_id, &[], false).is_err() {
        return v4_conflict(method, "Kimi Code key already linked", path, request_id);
    }
    let has_supply = !peers.is_empty()
        || current["providers"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["provider_id"] == PLAN))
        || current["provider_accesses"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["provider_id"] == PLAN));
    let (registered, wire, selected_credential) = if has_supply {
        let Some(plan) = maintained_existing_plan(&current, &recipe) else {
            return unavailable();
        };
        let credentials = plan_credentials(&current, PLAN);
        if credentials.is_empty() || credentials.len() != peers.len() {
            return unavailable();
        }
        let mut selected = None;
        for credential in &credentials {
            let Some(id) = credential["credential_id"].as_str() else {
                return unavailable();
            };
            let stable_id = account_id_for_credential(PLAN, id);
            let Some(row) = only(peers.iter().filter(|row| {
                row["account_id"] == stable_id
                    && row["credential_id"] == id
                    && row["method"] == "api_key"
                    && row["subject_fingerprint"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
            })) else {
                return unavailable();
            };
            if only(
                current["credentials"]
                    .as_array()
                    .expect("validated credentials")
                    .iter()
                    .filter(|candidate| candidate["credential_id"] == id),
            )
            .is_none()
            {
                return unavailable();
            }
            if row["account_id"].as_str() == account_id {
                let scoped_reference = credential["secret_reference"]
                    .as_str()
                    .and_then(|value| value.strip_prefix("mrs_"))
                    .is_some_and(|nonce| {
                        nonce.len() == 32 && nonce.bytes().all(|c| c.is_ascii_hexdigit())
                    });
                if credential["kind"] != "api_key"
                    || !scoped_reference
                    || !credential_authorization_val(
                        credential,
                        plan.connection,
                        Some((CREATOR, MODEL)),
                        plan.wire,
                        &BTreeMap::new(),
                    )
                    .is_ok_and(|(rejection, _)| rejection.is_none())
                {
                    return unavailable();
                }
                selected = Some(id.to_owned());
            }
        }
        if account_id.is_some() && selected.is_none() {
            return account_not_found();
        }
        (current.clone(), plan.wire.to_owned(), selected)
    } else {
        if account_id.is_some() {
            return account_not_found();
        }
        let Some((registered, wire)) = prepare_supply(routes, &current, &recipe) else {
            return unavailable();
        };
        (registered, wire, None)
    };
    let network_unavailable = || {
        v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "subscription_account_verification_unavailable",
            "Could not verify the Kimi Code membership key",
            path,
            request_id,
        )
    };
    let Some(probe) = &routes.resource_endpoint_probe else {
        return network_unavailable();
    };
    // A console key has no OAuth device record. Send the shared Tofu client
    // identity without claiming any device-specific headers.
    let headers: Vec<_> = tofu_oauth::providers::kimi_identity_headers(
        include_str!("../../../../../../VERSION").trim(),
        "",
        "",
        "",
        "",
    )
    .into_iter()
    .filter(|(key, _)| matches!(key.as_str(), "User-Agent" | "X-Msh-Platform"))
    .filter_map(|(key, value)| Some((key, value.as_str()?.to_owned())))
    .collect();
    match probe
        .has_model(ModelCatalogProbe {
            owner: owner.try_into().expect("validated owner"),
            url: &format!("{base}/models"),
            wire_models: &[&wire],
            bearer: Some(key),
            headers: &headers,
        })
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return v4_bad_request(
                method,
                "The Kimi Code key does not expose an admitted membership model",
                path,
                request_id,
            )
        }
        Err(_) => return network_unavailable(),
    }

    let (Ok(nonce), Some(next)) = (random_hex(16), revision.checked_add(1)) else {
        return invalid();
    };
    let reference = format!("mrs_{nonce}");
    let hint = secret_hint(key);
    let update = if let (Some(account_id), Some(credential_id)) =
        (account_id, selected_credential.as_deref())
    {
        accounts_apply_plan_rekey(
            &registered,
            rows,
            PLAN,
            PLAN,
            account_id,
            credential_id,
            &subject,
            alias,
            alias.is_some(),
            &reference,
            &hint,
            false,
            None,
        )
    } else {
        let credential_id = format!("cred_{nonce}");
        // A new key must not inherit another configured face or model grant.
        let Ok(credential) = build_credential(&registered, PLAN, &credential_id, &reference) else {
            return unavailable();
        };
        let Some(plan) = maintained_existing_plan(&registered, &recipe) else {
            return unavailable();
        };
        if credential["authorization"]
            != json!({"connection_ids":[plan.connection],
            "models":[{"creator_id":CREATOR,"model_id":MODEL}]})
        {
            return unavailable();
        }
        accounts_apply_plan_add(
            &registered,
            &peers,
            PLAN,
            PLAN,
            &subject,
            alias,
            &credential_id,
            &reference,
            &hint,
            false,
        )
    };
    let Ok(update) = update else {
        return invalid();
    };
    let mut document = update["document"].clone();
    let response = if account_id.is_some() {
        document[ACCOUNT_FIELD] = update["rows"].clone();
        json!({"revision":next})
    } else {
        let Some(added) = update["rows"].as_array().and_then(|rows| rows.last()) else {
            return invalid();
        };
        document[ACCOUNT_FIELD] = json!(rows.iter().chain([added]).collect::<Vec<_>>());
        json!({"revision":next,"account_id": update["account_id"]})
    };
    if let Err(response) = publish(
        routes,
        method,
        path,
        request_id,
        KeyUpdate {
            owner,
            tenant: &tenant,
            key,
            nonce: &nonce,
            reference: &reference,
            revision,
            next,
            document,
            retired_reference: update["old_reference"].as_str(),
        },
    )
    .await
    {
        return response;
    }
    v4_json_response(method, StatusCode::OK, &response, request_id)
}

struct ExistingPlan<'a> {
    connection: &'a str,
    wire: &'a str,
}

fn only<'a>(mut matching: impl Iterator<Item = &'a Value>) -> Option<&'a Value> {
    let row = matching.next()?;
    matching.next().is_none().then_some(row)
}

fn maintained_existing_plan<'a>(
    document: &'a Value,
    recipe: &'a Value,
) -> Option<ExistingPlan<'a>> {
    let provider = only(
        document["providers"]
            .as_array()?
            .iter()
            .filter(|row| row["provider_id"] == PLAN),
    )?;
    if provider["brand"] != "kimi" {
        return None;
    }
    let access = only(
        document["provider_accesses"]
            .as_array()?
            .iter()
            .filter(|row| row["provider_id"] == PLAN),
    )?;
    if access["enabled"] != true {
        return None;
    }
    let access_id = access["provider_access_id"].as_str()?;
    let endpoint = only(
        document["connections"]
            .as_array()?
            .iter()
            .filter(|row| row["provider_access_id"] == access_id),
    )?;
    let connection = endpoint["connection_id"].as_str()?;
    if endpoint["base_url"] != recipe["base_url"]
        || endpoint["enabled"] == false
        || !matches!(
            endpoint["protocol"].as_str(),
            Some("openai" | "openai_chat")
        )
    {
        return None;
    }
    let offering = only(
        document["offerings"]
            .as_array()?
            .iter()
            .filter(|row| row["provider_access_id"] == access_id),
    )?;
    if offering["identity_state"] != "confirmed"
        || offering["enabled"] != true
        || offering["stale"] == true
        || offering["model"] != json!({"creator_id":CREATOR,"model_id":MODEL})
    {
        return None;
    }
    only(document["models"].as_array()?.iter().filter(|row| {
        row["creator_id"] == CREATOR
            && row["model_id"] == MODEL
            && row["registration_state"] == "ready"
    }))?;
    let deployment = only(
        document["deployments"]
            .as_array()?
            .iter()
            .filter(|row| row["connection_id"] == connection),
    )?;
    let plan_model = recipe["offering_recipes"]
        .as_array()?
        .iter()
        .find(|row| row["model_id"] == MODEL)?;
    let [wire] = plan_model["request_ids"].as_array()?.as_slice() else {
        return None;
    };
    let wire = wire.as_str()?;
    if deployment["wire_model_id"] != wire
        || deployment["offering_id"] != offering["offering_id"]
        || deployment["enabled"] == false
        || deployment
            .get("registration_issues")
            .is_some_and(|issues| !issues.as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    Some(ExistingPlan { connection, wire })
}

fn prepare_supply(
    routes: &NativeRoutes,
    current: &Value,
    recipe: &Value,
) -> Option<(Value, String)> {
    let mut plan_model = recipe["offering_recipes"]
        .as_array()?
        .iter()
        .find(|m| m["model_id"] == MODEL)?
        .clone();
    let [wire] = plan_model["request_ids"].as_array()?.as_slice() else {
        return None;
    };
    let wire = wire.as_str()?.to_owned();
    plan_model["capabilities"].as_array_mut()?.retain(|cap| {
        cap.as_str()
            .is_some_and(|cap| !MANAGED_TIER_TAGS.contains(&cap))
    });

    let inputs = projection_inputs(routes);
    let mut candidate = current.clone();
    let existing = candidate["models"]
        .as_array()?
        .iter()
        .find(|model| model["creator_id"] == CREATOR && model["model_id"] == MODEL)
        .cloned();
    let pending_model = existing.is_none();
    let model = match existing {
        Some(model) if model["registration_state"] == "ready" => model,
        Some(_) => return None,
        None => {
            let official: Value = serde_json::from_str(CREATOR_RECIPE).ok()?;
            let mut author = official["offering_recipes"]
                .as_array()?
                .iter()
                .find(|m| m["model_id"] == MODEL)?
                .clone();
            let context =
                op_static_context_profile(&ModelInfoState::default(), &json!({"model":MODEL}))
                    .ok()?;
            if context["source"] != "vendor_official" || context["exact"] != true {
                return None;
            }
            author["context_window"] = json!(context["window"].as_i64().filter(|n| *n > 0)?);
            let compiled = compile_recipe(official, author, &[], &inputs)?;
            if !candidate["creators"]
                .as_array()?
                .iter()
                .any(|creator| creator["creator_id"] == CREATOR)
            {
                let [creator] = compiled["creators"].as_array()?.as_slice() else {
                    return None;
                };
                if creator["creator_id"] != CREATOR {
                    return None;
                }
                candidate["creators"].as_array_mut()?.push(creator.clone());
            }
            let [model] = compiled["models"].as_array()?.as_slice() else {
                return None;
            };
            if model["creator_id"] != CREATOR || model["model_id"] != MODEL {
                return None;
            }
            candidate["models"].as_array_mut()?.push(model.clone());
            model.clone()
        }
    };
    let compiled = compile_recipe(recipe.clone(), plan_model, &[model], &inputs)?;
    let [provider] = compiled["providers"].as_array()?.as_slice() else {
        return None;
    };
    let [access] = compiled["provider_accesses"].as_array()?.as_slice() else {
        return None;
    };
    let [connection] = compiled["connections"].as_array()?.as_slice() else {
        return None;
    };
    let [offering] = compiled["offerings"].as_array()?.as_slice() else {
        return None;
    };
    let [deployment] = compiled["deployments"].as_array()?.as_slice() else {
        return None;
    };
    if provider["provider_id"] != PLAN
        || connection["base_url"] != recipe["base_url"]
        || !matches!(
            connection["protocol"].as_str(),
            Some("openai" | "openai_chat")
        )
        || offering["identity_state"] != "confirmed"
        || offering["model"] != json!({"creator_id":CREATOR,"model_id":MODEL})
        || deployment["wire_model_id"] != wire
    {
        return None;
    }
    let mut offering = offering.clone();
    offering["capabilities"].as_array_mut()?.retain(|cap| {
        cap.as_str()
            .is_some_and(|cap| !MANAGED_TIER_TAGS.contains(&cap))
    });
    let mut deployment = deployment.clone();
    deployment.as_object_mut()?.remove("enabled");
    deployment["probe_status"] = json!("unprobed");
    let bundle = json!({"provider":provider,"provider_access":access,"connections":[connection],
        "offerings":[offering],"deployments":[deployment]});
    candidate = apply_bundle_to_document(&candidate, &bundle, false)["document"].clone();

    let prices = pricing_rows_for(candidate.as_object()?, &inputs.official_pricing_rows);
    let releases = release_dates_for(candidate.as_object()?);
    let prepared = prepare_registration_document(
        &candidate,
        current,
        &inputs.defaults,
        &[],
        &releases,
        &prices,
        &prices.keys().cloned().collect(),
        &inputs.media_facts,
        &BTreeSet::new(),
    )
    .ok()?;
    let ready = prepared["models"].as_array()?.iter().find(|row| {
        row["creator_id"] == CREATOR
            && row["model_id"] == MODEL
            && row["registration_state"] == "ready"
    })?;
    if pending_model {
        *candidate["models"].as_array_mut()?.last_mut()? = ready.clone();
    }
    let admitted = prepared["deployments"].as_array()?.iter().find(|row| {
        row["deployment_id"] == deployment["deployment_id"]
            && row
                .get("registration_issues")
                .is_none_or(|issues| issues.as_array().is_some_and(Vec::is_empty))
    })?;
    *candidate["deployments"].as_array_mut()?.last_mut()? = admitted.clone();
    Some((candidate, wire))
}

fn compile_recipe(
    mut recipe: Value,
    model: Value,
    directory: &[Value],
    inputs: &crate::routes::model_routing::ProjectionInputs,
) -> Option<Value> {
    recipe["models"] = json!([model]);
    let plan = plan_legacy_migration(
        &json!({"providers":[recipe]}),
        &[],
        directory,
        &inputs.official_pricing_rows,
        &inputs.defaults,
        &[],
    )
    .ok()?;
    if plan["issues"]
        .as_array()?
        .iter()
        .any(|issue| issue["severity"] == "error")
    {
        return None;
    }
    Some(plan["document"].clone())
}
