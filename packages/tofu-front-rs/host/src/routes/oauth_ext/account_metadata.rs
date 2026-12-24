//! Updates or retires owned OAuth, local CLI, and Kimi Code plan accounts.

use super::super::model_routing::{model_routing_boundary, validate_stored_document};
use super::super::{
    is_strict_int, now_seconds, random_hex, tenant_id_str, v4_bad_request, v4_conflict,
    v4_json_response, v4_not_found, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use tofu_model_routing::providers::remove_provider_resources_in_place;
use tofu_oauth::accounts::{accounts_apply_update, credential_for_account, ACCOUNT_FIELD};

const KIMI_PLAN: &str = "kimi_code";

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    principal: &AuthContext,
    command: &Map<String, Value>,
) -> Option<Response<BoxBody>> {
    let action = command["action"].as_str().expect("validated action");
    let provider = command["provider"].as_str().expect("validated provider");
    if !matches!(provider, "claude" | "codex" | "kimi" | "antigravity") {
        return None;
    }
    let account_id = command["account_id"]
        .as_str()
        .expect("validated account id");
    let expected = is_strict_int(&command["expected_revision"]).expect("validated revision");
    if action == "rename" && !command.get("alias").is_some_and(Value::is_string) {
        return Some(v4_bad_request(
            method,
            "Invalid account alias",
            path,
            request_id,
        ));
    }
    let tenant = tenant_id_str(Some(principal));
    let mut boundary = model_routing_boundary(owner, &tenant);
    let invalid_document = || {
        v4_storage_problem(
            method,
            &RouteStorageError::new(
                "database_integrity",
                "Invalid account authority",
                false,
                None,
                None,
            ),
            path,
            request_id,
            false,
        )
    };
    let unavailable = || {
        v4_not_found(
            method,
            "Subscription account or flow unavailable",
            path,
            request_id,
        )
    };
    let stored = match routes.query("model_routing.get", boundary.clone()).await {
        Ok(stored) => stored,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, true)),
    };
    let (revision, document) = if stored.is_null() {
        (0, None)
    } else {
        let Some((revision, document)) = validate_stored_document(&stored) else {
            return Some(invalid_document());
        };
        (revision, Some(document))
    };
    if revision != expected {
        return Some(v4_conflict(
            method,
            "Model-routing revision changed",
            path,
            request_id,
        ));
    }
    let Some(document) = document else {
        return Some(unavailable());
    };
    let rows = match document.get(ACCOUNT_FIELD) {
        Some(Value::Array(rows)) => rows,
        Some(_) => return Some(invalid_document()),
        None => return Some(unavailable()),
    };
    let mut matches = rows.iter().filter(|row| {
        row["account_id"] == account_id
            && (row["provider"] == provider
                || (provider == "kimi"
                    && row["provider"] == KIMI_PLAN
                    && row["method"] == "api_key"))
    });
    let Some(account) = matches.next() else {
        let credit_pid = tofu_oauth::subscriptions::companion_credit_provider_id(provider);
        let doc_val = Value::Object(document.clone());
        if !credit_pid.is_empty()
            && credential_for_account(&doc_val, &credit_pid, account_id).is_some()
        {
            return None;
        }
        return Some(unavailable());
    };
    if matches.next().is_some() {
        return Some(invalid_document());
    }
    let is_kimi_plan = account["provider"] == KIMI_PLAN && account["method"] == "api_key";
    let mut candidate = Value::Object(document.clone());
    let plan_credential = if is_kimi_plan {
        // The maintained plan uses one access with independent account credentials.
        // The plan helper also addresses rows by ID, so reject ambiguous saved IDs.
        if rows
            .iter()
            .filter(|row| row["account_id"] == account_id)
            .count()
            != 1
            || document
                .get("provider_accesses")
                .and_then(Value::as_array)
                .is_none_or(|accesses| {
                    accesses
                        .iter()
                        .filter(|row| row["provider_id"] == KIMI_PLAN)
                        .count()
                        != 1
                })
        {
            return Some(invalid_document());
        }
        let Some(credential) =
            credential_for_account(&candidate, KIMI_PLAN, account_id).filter(|credential| {
                credential["credential_id"] == account["credential_id"]
                    && credential["kind"] == "api_key"
            })
        else {
            return Some(unavailable());
        };
        Some(credential)
    } else {
        match account.get("method") {
            None | Some(Value::Null) => {}
            Some(Value::String(method))
                if matches!(method.as_str(), "browser" | "device" | "local_cli") => {}
            _ => return None,
        }
        None
    };
    let (namespace, branch) = if is_kimi_plan {
        (KIMI_PLAN, "plan")
    } else {
        (provider, "oauth")
    };
    let update = match accounts_apply_update(
        &candidate,
        rows,
        namespace,
        namespace,
        account_id,
        action,
        command.get("alias"),
        branch,
        plan_credential.as_ref().and_then(Value::as_object),
        None,
    ) {
        Ok(update) => update,
        Err(error) => return Some(v4_bad_request(method, error.message(), path, request_id)),
    };
    let Some(next_revision) = revision.checked_add(1) else {
        return Some(invalid_document());
    };
    let mut retired_references = BTreeSet::new();
    if !is_kimi_plan && action == "remove" && account["method"] != "local_cli" {
        if let Some(reference) = account["secret_reference"]
            .as_str()
            .filter(|reference| reference.starts_with("oauth_"))
        {
            retired_references.insert(reference.to_owned());
        }
    }
    if update["document"].is_object() {
        candidate = update["document"].clone();
    }
    if let Some(references) = update["cleanup_references"].as_array() {
        retired_references.extend(
            references
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    }
    if update["remove_provider_id"] == KIMI_PLAN {
        retired_references.extend(remove_provider_resources_in_place(
            &mut candidate,
            KIMI_PLAN,
        ));
    }
    candidate["revision"] = json!(next_revision);
    candidate[ACCOUNT_FIELD] = update["rows"].clone();
    boundary.insert("expected_revision".into(), json!(revision));
    boundary.insert("updated_at".into(), json!(now_seconds()));
    boundary.insert("document".into(), candidate);
    let Ok(operation_id) = random_hex(16) else {
        return Some(invalid_document());
    };
    Some(
        match routes
            .command(
                "model_routing.commit",
                boundary,
                Some(format!("oauth.account.metadata:{operation_id}")),
            )
            .await
        {
            Ok(receipt) if receipt["revision"].as_i64() == Some(next_revision) => {
                if action == "remove" {
                    routes.notify_model_routing_changed(owner);
                }
                // The authority protects any generation still referenced after the account commit.
                for (index, reference) in retired_references.into_iter().enumerate() {
                    let mut cleanup = model_routing_boundary(owner, &tenant);
                    cleanup.insert("secret_reference".into(), json!(reference));
                    let _ = routes
                        .command(
                            "model_routing.secret.delete",
                            cleanup,
                            Some(format!(
                                "oauth.account.retired-secret:{operation_id}:{index}"
                            )),
                        )
                        .await;
                }
                v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"revision": next_revision}),
                    request_id,
                )
            }
            Ok(_) => invalid_document(),
            Err(error) => v4_storage_problem(method, &error, path, request_id, true),
        },
    )
}
