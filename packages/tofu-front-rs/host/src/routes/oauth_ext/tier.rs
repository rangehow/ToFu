//! Store the owner's subscription pricing preference through the routing CAS.

use crate::routes::model_routing::{
    empty_model_routing_document, model_routing_boundary, validate_stored_document,
};
use crate::routes::{
    now_seconds, random_hex, v4_internal_error, v4_json_response, v4_problem_with_code,
    v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Value};
use tofu_oauth::{accounts::accounts_apply_tier_change, subscriptions::TIER_FIELD};

pub(super) struct Selection<'a> {
    pub owner: i64,
    pub tenant: &'a str,
    pub provider: &'a str,
    pub expected: i64,
    pub tier: Option<&'a str>,
    pub clear: bool,
}

pub(super) async fn commit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    selection: Selection<'_>,
) -> Response<BoxBody> {
    let mut boundary = model_routing_boundary(selection.owner, selection.tenant);
    let current = match routes.query("model_routing.get", boundary.clone()).await {
        Ok(row) => row,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let (revision, mut document) = if current.is_null() {
        (0, empty_model_routing_document(0))
    } else {
        let Some((revision, doc)) = validate_stored_document(&current) else {
            return v4_internal_error(method, "Invalid model-routing authority", path, request_id);
        };
        (revision, Value::Object(doc.clone()))
    };
    if revision != selection.expected {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "model_routing_revision_conflict",
            "Subscription tier selections changed",
            path,
            request_id,
        );
    }
    let change = match accounts_apply_tier_change(
        &document,
        selection.provider,
        selection.tier,
        selection.clear,
    ) {
        Ok(change) => change,
        Err(err) => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "subscription_tier_invalid",
                err.message(),
                path,
                request_id,
            );
        }
    };
    if change["changed"] == false {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"revision":revision}),
            request_id,
        );
    }
    let (Some(next), Ok(command_id)) = (revision.checked_add(1), random_hex(16)) else {
        return v4_internal_error(
            method,
            "Could not commit subscription tier",
            path,
            request_id,
        );
    };

    document["revision"] = json!(next);
    document[TIER_FIELD] = change["selections"].clone();
    boundary.insert("expected_revision".into(), json!(revision));
    boundary.insert("updated_at".into(), json!(now_seconds()));
    boundary.insert("document".into(), document);
    match routes
        .command(
            "model_routing.commit",
            boundary,
            Some(format!("oauth.tier:{command_id}")),
        )
        .await
    {
        Ok(receipt) if receipt["revision"] == next => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"revision":next}),
            request_id,
        ),
        Ok(_) => v4_internal_error(method, "Invalid tier commit receipt", path, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}
