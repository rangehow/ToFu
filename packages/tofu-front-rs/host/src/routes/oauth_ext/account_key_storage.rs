//! Publish verified subscription credentials through the owner routing CAS.

use crate::routes::fernet::{seal_bound_secret, secret_hint};
use crate::routes::model_routing::model_routing_boundary;
use crate::routes::providers::MODEL_ROUTING_SECRET_PURPOSE;
use crate::routes::{now_seconds, v4_internal_error, v4_storage_problem, NativeRoutes};
use crate::BoxBody;
use http::{Method, Response};
use serde_json::{json, Map, Value};
use tofu_oauth::accounts::secret_payload;
use tofu_storage_client::CREDIT_ROTATION_STAGE_PREFIX;

pub(super) struct KeyUpdate<'a> {
    pub owner: i64,
    pub tenant: &'a str,
    pub key: &'a str,
    pub nonce: &'a str,
    pub reference: &'a str,
    pub revision: i64,
    pub next: i64,
    pub document: Value,
    pub retired_reference: Option<&'a str>,
}

pub(super) async fn publish(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    update: KeyUpdate<'_>,
) -> Result<(), Response<BoxBody>> {
    let KeyUpdate {
        owner,
        tenant,
        key,
        nonce,
        reference,
        revision,
        next,
        document: mut candidate,
        retired_reference,
    } = update;
    let invalid = || {
        v4_internal_error(
            method,
            "Could not update subscription credential",
            path,
            request_id,
        )
    };
    let scope = model_routing_boundary(owner, tenant);
    let hint = secret_hint(key);
    let config_dir = routes.config_dir();
    let payload = secret_payload(key);
    let seal_ref = reference.to_owned();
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
        return Err(invalid());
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
        Ok(_) => return Err(invalid()),
        Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, true)),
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
        Ok(receipt) if receipt["revision"] == next => retired_reference,
        Ok(_) => return Err(invalid()),
        Err(error) => {
            // An uncertain commit may still reference the staged generation. Only a
            // definite CAS rejection can schedule its guarded cleanup here.
            if error.code == "database_conflict" {
                cleanup_secret(routes, scope, reference, nonce).await;
            }
            return Err(v4_storage_problem(method, &error, path, request_id, true));
        }
    };
    if let Some(retired) = retired.filter(|reference| !reference.is_empty()) {
        cleanup_secret(routes, scope, retired, nonce).await;
    }
    routes.notify_model_routing_changed(owner);
    Ok(())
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
