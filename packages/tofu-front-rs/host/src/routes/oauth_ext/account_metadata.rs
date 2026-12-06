//! Updates or retires existing owned OAuth or local CLI account rows.

use super::super::model_routing::{model_routing_boundary, validate_stored_document};
use super::super::{
    is_strict_int, now_seconds, random_hex, tenant_id_str, v4_bad_request, v4_conflict,
    v4_json_response, v4_not_found, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_oauth::accounts::{accounts_apply_update, ACCOUNT_FIELD};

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
    let mut matches = rows
        .iter()
        .filter(|row| row["provider"] == provider && row["account_id"] == account_id);
    let Some(account) = matches.next() else {
        return Some(unavailable());
    };
    if matches.next().is_some() {
        return Some(invalid_document());
    }
    match account.get("method") {
        None | Some(Value::Null) => {}
        Some(Value::String(method))
            if matches!(method.as_str(), "browser" | "device" | "local_cli") => {}
        _ => return None,
    }
    let retired_reference = if action == "remove" && account["method"] != "local_cli" {
        account["secret_reference"]
            .as_str()
            .filter(|reference| reference.starts_with("oauth_"))
    } else {
        None
    };
    let mut candidate = Value::Object(document.clone());
    let update = match accounts_apply_update(
        &candidate,
        rows,
        provider,
        provider,
        account_id,
        action,
        command.get("alias"),
        "oauth",
        None,
        None,
    ) {
        Ok(update) => update,
        Err(error) => return Some(v4_bad_request(method, error.message(), path, request_id)),
    };
    let Some(next_revision) = revision.checked_add(1) else {
        return Some(invalid_document());
    };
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
                if let Some(reference) = retired_reference {
                    // The committed revision retires the account. The authority protects
                    // any generation still referenced by another row during cleanup.
                    let mut cleanup = model_routing_boundary(owner, &tenant);
                    cleanup.insert("secret_reference".into(), json!(reference));
                    let _ = routes
                        .command(
                            "model_routing.secret.delete",
                            cleanup,
                            Some(format!("oauth.account.retired-secret:{operation_id}")),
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
