//! Manage credentials on an existing, owner-bound OpenAI companion credit link.

use crate::auth::AuthContext;
use crate::routes::fernet::{seal_bound_secret, secret_hint};
use crate::routes::model_routing::{model_routing_boundary, validate_stored_document};
use crate::routes::providers::MODEL_ROUTING_SECRET_PURPOSE;
use crate::routes::resource_endpoint_probe::ModelCatalogProbe;
use crate::routes::{
    is_strict_int, now_seconds, random_hex, tenant_id_str, v4_bad_request, v4_conflict,
    v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    NativeRoutes,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use tofu_model_routing::traversal::credential_authorization_val;
use tofu_oauth::accounts::{
    accounts_apply_plan_add, accounts_apply_plan_rekey, accounts_check_duplicate_subject,
    build_credential, credential_for_account, credit_subject_fingerprint, plan_access,
    secret_payload, validate_alias, ACCOUNT_FIELD,
};
use tofu_storage_client::CREDIT_ROTATION_STAGE_PREFIX;

const COMPANION: &str = "sub_credit_codex";
const BASE: &str = "https://api.openai.com/v1";
const CATALOG: &str = "https://api.openai.com/v1/models";

fn known_base(value: &str) -> bool {
    value.trim().trim_end_matches('/') == BASE
}

fn authorized_wires<'a>(document: &'a Value, credential: &Value) -> Vec<&'a str> {
    let Some(connections) = credential["authorization"]["connection_ids"].as_array() else {
        return Vec::new();
    };
    let [connection] = connections.as_slice() else {
        return Vec::new();
    };
    let Some(connection) = connection.as_str() else {
        return Vec::new();
    };
    let Some(access) = plan_access(document, COMPANION) else {
        return Vec::new();
    };
    let Some(access_id) = access.get("provider_access_id").and_then(Value::as_str) else {
        return Vec::new();
    };
    if credential["kind"] != "api_key" || credential["provider_access_id"] != access_id {
        return Vec::new();
    }
    let matching = |row: &Value| row["connection_id"] == connection;
    let mut bound = document["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| matching(row));
    let Some(endpoint) = bound.next() else {
        return Vec::new();
    };
    if bound.next().is_some()
        || endpoint["provider_access_id"] != access_id
        || !matches!(
            endpoint["protocol"].as_str(),
            Some("openai" | "openai_chat")
        )
        || !endpoint["base_url"].as_str().is_some_and(known_base)
    {
        return Vec::new();
    }
    let no_grants = BTreeMap::new();
    document["deployments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| matching(row))
        .filter_map(|deployment| {
            let wire = deployment["wire_model_id"]
                .as_str()
                .filter(|wire| !wire.is_empty())?;
            let offering = document["offerings"].as_array()?.iter().find(|row| {
                row["offering_id"] == deployment["offering_id"]
                    && row["provider_access_id"] == access_id
                    && row["identity_state"] == "confirmed"
                    && row["enabled"] == true
                    && row["stale"] != true
            })?;
            let model = (
                offering["model"]["creator_id"].as_str()?,
                offering["model"]["model_id"].as_str()?,
            );
            let (rejection, _) =
                credential_authorization_val(credential, connection, Some(model), wire, &no_grants)
                    .ok()?;
            rejection.is_none().then_some(wire)
        })
        .collect()
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    principal: &AuthContext,
    command: &Map<String, Value>,
) -> Response<BoxBody> {
    let unavailable = || {
        v4_not_found(
            method,
            "Subscription account or flow unavailable",
            path,
            request_id,
        )
    };
    let invalid = || {
        v4_internal_error(
            method,
            "Could not update subscription credit credential",
            path,
            request_id,
        )
    };
    let registration_required = || {
        v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "subscription_account_supply_unavailable",
            "First link requires one maintained, registered OpenAI text model",
            path,
            request_id,
        )
    };
    let network_unavailable = || {
        v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "subscription_account_verification_unavailable",
            "Could not verify the companion API key",
            path,
            request_id,
        )
    };
    let Some(key) = command
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| {
            !key.is_empty()
                && key.len() <= 16_384
                && key.bytes().all(|byte| byte.is_ascii_graphic())
        })
    else {
        return v4_bad_request(method, "Invalid companion API key", path, request_id);
    };
    if command.get("base_url").is_some_and(|url| {
        !url.as_str()
            .is_some_and(|text| text.trim().is_empty() || known_base(text))
    }) {
        return v4_bad_request(
            method,
            "This command requires the existing OpenAI companion endpoint",
            path,
            request_id,
        );
    }
    let alias = command.get("alias");
    if alias.is_some_and(|alias| !alias.is_string()) || validate_alias(alias).is_err() {
        return v4_bad_request(method, "Invalid account alias", path, request_id);
    }
    let expected = is_strict_int(&command["expected_revision"]).expect("validated revision");
    let account_id = (command["action"] == "reauth").then(|| {
        command["account_id"]
            .as_str()
            .expect("validated account ID")
    });
    let tenant = tenant_id_str(Some(principal));
    let scope = model_routing_boundary(owner, &tenant);
    let stored = match routes.query("model_routing.get", scope.clone()).await {
        Ok(stored) if stored.is_null() && expected == 0 && account_id.is_none() => {
            return registration_required()
        }
        Ok(stored) if stored.is_null() && expected == 0 => return unavailable(),
        Ok(stored) if stored.is_null() => {
            return v4_conflict(method, "Model-routing revision changed", path, request_id)
        }
        Ok(stored) => stored,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some((revision, document)) = validate_stored_document(&stored) else {
        return invalid();
    };
    if revision != expected {
        return v4_conflict(method, "Model-routing revision changed", path, request_id);
    }
    let mut document = Value::Object(document.clone());
    if account_id.is_none() && plan_access(&document, COMPANION).is_none() {
        let Some(registered) = super::credit_registration::prepare_first_link(routes, &document)
        else {
            return registration_required();
        };
        document = registered;
    }
    let rows = match document.get(ACCOUNT_FIELD) {
        Some(Value::Array(rows)) => rows.as_slice(),
        None if account_id.is_none() => &[],
        _ => return unavailable(),
    };
    let (credential, credential_id) = if let Some(account_id) = account_id {
        let mut matching = rows.iter().filter(|row| row["account_id"] == account_id);
        let Some(account) = matching
            .next()
            .filter(|row| row["provider"] == "codex" && row["method"] == "api_credit")
        else {
            return unavailable();
        };
        if matching.next().is_some() {
            return invalid();
        }
        let Some(credential) = credential_for_account(&document, COMPANION, account_id) else {
            return unavailable();
        };
        let Some(credential_id) = credential["credential_id"]
            .as_str()
            .filter(|id| !id.is_empty())
        else {
            return invalid();
        };
        if account["credential_id"] != credential_id {
            return unavailable();
        }
        if document["credentials"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["credential_id"] == credential_id)
            .count()
            != 1
        {
            return invalid();
        }
        let credential_id = credential_id.to_owned();
        (credential, credential_id)
    } else {
        let providers = document["providers"]
            .as_array()
            .expect("validated providers");
        let accesses = document["provider_accesses"]
            .as_array()
            .expect("validated provider accesses");
        if providers
            .iter()
            .filter(|row| row["provider_id"] == COMPANION)
            .count()
            != 1
            || accesses
                .iter()
                .filter(|row| row["provider_id"] == COMPANION)
                .count()
                != 1
        {
            return unavailable();
        }
        let Ok(credential_nonce) = random_hex(16) else {
            return invalid();
        };
        let credential_id = format!("cred_{credential_nonce}");
        let Ok(credential) = build_credential(&document, COMPANION, &credential_id, "") else {
            return unavailable();
        };
        (credential, credential_id)
    };
    let mut wires = authorized_wires(&document, &credential);
    wires.sort_unstable();
    wires.dedup();
    if wires.is_empty() {
        return v4_bad_request(
            method,
            "This command requires an authorized model on the existing OpenAI companion endpoint",
            path,
            request_id,
        );
    }
    if account_id.is_none()
        && (wires.len() != 1
            || !credential["authorization"]["models"]
                .as_array()
                .is_some_and(|models| models.len() == 1))
    {
        return v4_bad_request(
            method,
            "Adding a key requires one registered OpenAI model and wire",
            path,
            request_id,
        );
    }
    let subject = credit_subject_fingerprint("codex", key, BASE);
    let peers: Vec<_> = rows
        .iter()
        .filter(|row| row["provider"] == "codex")
        .cloned()
        .collect();
    if accounts_check_duplicate_subject(&peers, &subject, account_id, &[], true).is_err() {
        return v4_conflict(
            method,
            "Subscription account already linked",
            path,
            request_id,
        );
    }
    let Some(probe) = routes.resource_endpoint_probe.as_ref() else {
        return network_unavailable();
    };
    match probe
        .has_model(ModelCatalogProbe {
            owner: owner.try_into().expect("validated owner"),
            url: CATALOG,
            wire_models: &wires,
            bearer: Some(key),
            headers: &[],
        })
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return v4_bad_request(
                method,
                "The companion API key does not expose an authorized model",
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
    let update = if let Some(account_id) = account_id {
        accounts_apply_plan_rekey(
            &document,
            rows,
            "codex",
            "codex",
            account_id,
            &credential_id,
            &subject,
            alias,
            alias.is_some(),
            &reference,
            &hint,
            true,
            None,
        )
    } else {
        accounts_apply_plan_add(
            &document,
            &peers,
            "codex",
            "codex",
            &subject,
            alias,
            &credential_id,
            &reference,
            &hint,
            true,
        )
    };
    let Ok(update) = update else {
        return invalid();
    };
    let mut candidate = update["document"].clone();
    let response = if account_id.is_none() {
        let Some(id) = update["account_id"].as_str() else {
            return invalid();
        };
        let Some(added) = update["rows"]
            .as_array()
            .and_then(|new_rows| new_rows.last())
        else {
            return invalid();
        };
        let mut all_accounts = rows.to_vec();
        all_accounts.push(added.clone());
        candidate[ACCOUNT_FIELD] = json!(all_accounts);
        json!({"revision":next,"account_id":id})
    } else {
        candidate[ACCOUNT_FIELD] = update["rows"].clone();
        json!({"revision":next})
    };
    let config_dir = routes.config_dir();
    let payload = secret_payload(key);
    let seal_ref = reference.clone();
    let Ok(Ok(ciphertext)) = tokio::task::spawn_blocking(move || {
        seal_bound_secret(
            &config_dir,
            &payload,
            MODEL_ROUTING_SECRET_PURPOSE,
            owner,
            &seal_ref,
        )
    })
    .await
    else {
        return invalid();
    };
    let mut stage = scope.clone();
    stage.insert("secret_reference".into(), json!(reference));
    stage.insert("ciphertext".into(), json!(ciphertext));
    stage.insert("key_hint".into(), json!(hint));
    stage.insert("updated_at".into(), json!(now_seconds()));
    match routes
        .command(
            "model_routing.secret.put",
            stage,
            Some(format!("{CREDIT_ROTATION_STAGE_PREFIX}{nonce}")),
        )
        .await
    {
        Ok(receipt) if receipt["secret_reference"] == reference => {}
        Ok(_) => return invalid(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    }
    candidate["revision"] = json!(next);
    let mut commit = scope.clone();
    commit.insert("expected_revision".into(), json!(revision));
    commit.insert("document".into(), candidate);
    commit.insert("updated_at".into(), json!(now_seconds()));
    let retired = match routes
        .command(
            "model_routing.commit",
            commit,
            Some(format!("oauth.credit.commit:{nonce}")),
        )
        .await
    {
        Ok(receipt) if receipt["revision"] == next => update["old_reference"].as_str(),
        Ok(_) => return invalid(),
        Err(error) => {
            // An uncertain commit may still reference the staged generation. Only a
            // definite CAS rejection can schedule its guarded cleanup here.
            if error.code == "database_conflict" {
                cleanup_secret(routes, scope, &reference, &nonce).await;
            }
            return v4_storage_problem(method, &error, path, request_id, true);
        }
    };
    if let Some(retired) = retired.filter(|reference| !reference.is_empty()) {
        cleanup_secret(routes, scope, retired, &nonce).await;
    }
    routes.notify_model_routing_changed(owner);
    v4_json_response(method, StatusCode::OK, &response, request_id)
}

async fn cleanup_secret(
    routes: &NativeRoutes,
    mut scope: Map<String, Value>,
    reference: &str,
    nonce: &str,
) {
    scope.insert("secret_reference".into(), json!(reference));
    let _ = routes
        .command(
            "model_routing.secret.delete",
            scope,
            Some(format!("oauth.credit.cleanup:{nonce}")),
        )
        .await;
}
