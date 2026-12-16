//! Read-only aggregated first-screen bootstrap route (`GET` / `HEAD /api/v4/bootstrap`).
//!
//! Eliminates the 6+ chained first-screen HTTP waterfall (identity, durable UI
//! language, readiness/auth mode, server config, model routing, folders,
//! conversation catalog header, pending resume) by executing the existing
//! single-authority domain read handlers concurrently in one conditional-GET
//! round-trip. All legacy individual endpoints remain 100% intact.

use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};

use crate::auth::AuthContext;
use crate::routes::{
    conversations, conversations_ext, folders, meta, model_routing, require_owner_id,
    server_config, users, v4_conditional_read_response, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;

const BOOTSTRAP_PATH: &str = "/api/v4/bootstrap";

async fn unwrap_v4_data_with_headers(
    resp: Option<Response<BoxBody>>,
) -> (Option<Value>, Option<Value>) {
    let Some(response) = resp else {
        return (None, None);
    };
    if !response.status().is_success() {
        return (None, None);
    }
    let etag = response
        .headers()
        .get(http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let total_count = response
        .headers()
        .get("x-total-count")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let hdr_meta = if etag.is_some() || total_count.is_some() {
        Some(json!({
            "etag": etag,
            "totalCount": total_count,
        }))
    } else {
        None
    };
    let Ok(collected) = response.into_body().collect().await else {
        return (None, None);
    };
    let bytes = collected.to_bytes();
    let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    (parsed.get("data").cloned().or(Some(parsed)), hdr_meta)
}

async fn unwrap_v4_data(resp: Option<Response<BoxBody>>) -> Option<Value> {
    unwrap_v4_data_with_headers(resp).await.0
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
    request_started_at_ms: i64,
) -> Option<Response<BoxBody>> {
    if path != BOOTSTRAP_PATH || !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(_owner_id) = require_owner_id(Some(ctx)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    // Pass empty headers to inner single-authority handlers so they skip gzip
    // and ETag short-circuits; the outer bootstrap response handles ETag/304/gzip.
    let inner_headers = HeaderMap::new();
    let empty_body: &[u8] = &[];
    let can_read_conversations = ctx.has_scope("conversations");

    let (
        identity_resp,
        ui_lang_resp,
        auth_mode_resp,
        server_config_resp,
        model_routing_resp,
        folders_resp,
        conversations_resp,
        pending_resume_resp,
    ) = tokio::join!(
        users::handle(
            routes,
            &Method::GET,
            "/api/v4/users/me",
            None,
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        users::handle(
            routes,
            &Method::GET,
            "/api/v4/users/me/ui-language",
            None,
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        meta::handle(
            routes,
            &Method::GET,
            "/api/v4/auth/mode",
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        server_config::handle(
            routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        model_routing::handle(
            routes,
            &Method::GET,
            "/api/v4/model-routing",
            None,
            &inner_headers,
            Some(ctx),
            request_id,
        ),
        folders::handle(
            routes,
            &Method::GET,
            "/api/v4/folders",
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        async {
            if can_read_conversations {
                conversations::handle(
                    routes,
                    &Method::GET,
                    "/api/v4/conversations",
                    // Align initial bootstrap page with the sidebar window page
                    // (`_CONV_WINDOW_PAGE = 50` in conversation_list.js); X-Total-Count
                    // preserves the full total for lazy infinite-scroll pagination.
                    Some("meta=1&limit=50"),
                    &inner_headers,
                    empty_body,
                    Some(ctx),
                    request_id,
                )
                .await
            } else {
                None
            }
        },
        async {
            if can_read_conversations {
                conversations_ext::handle(
                    routes,
                    &Method::GET,
                    "/api/v4/conversations/pending-resume",
                    None,
                    &inner_headers,
                    empty_body,
                    Some(ctx),
                    request_id,
                    request_started_at_ms,
                )
                .await
            } else {
                None
            }
        }
    );

    let (
        identity,
        ui_language,
        auth_mode,
        server_cfg,
        routing_doc,
        folder_list,
        (conv_catalog, conv_headers),
        pending_resume,
    ) = tokio::join!(
        unwrap_v4_data(identity_resp),
        unwrap_v4_data(ui_lang_resp),
        unwrap_v4_data(auth_mode_resp),
        unwrap_v4_data(server_config_resp),
        unwrap_v4_data(model_routing_resp),
        unwrap_v4_data(folders_resp),
        unwrap_v4_data_with_headers(conversations_resp),
        unwrap_v4_data(pending_resume_resp),
    );

    let storage_ready = identity.is_some() && routing_doc.is_some();
    let payload = json!({
        "ready": {
            "ok": storage_ready,
            "storageReady": storage_ready,
            "status": if storage_ready { StatusCode::OK.as_u16() } else { StatusCode::SERVICE_UNAVAILABLE.as_u16() },
        },
        "authMode": auth_mode,
        "identity": identity,
        "uiLanguage": ui_language,
        "serverConfig": server_cfg,
        "modelRouting": routing_doc,
        "folders": folder_list,
        "conversations": conv_catalog,
        "conversationsHeaders": conv_headers,
        "pendingResume": pending_resume,
    });

    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use serde_json::Map;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" | "model_routing.get" | "tenant.user.get" => Ok(Value::Null),
                "conversation.list" => {
                    Ok(json!({ "items": [], "total_count": 0, "has_more": false }))
                }
                "worker_job.active.list" => Ok(Value::Array(Vec::new())),
                _ => Ok(json!({})),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn bootstrap_requires_owner_and_aggregates_all_sections_in_one_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());

        let anon = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            &HeaderMap::new(),
            None,
            "req-anon",
            0,
        )
        .await
        .unwrap();
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

        let owner = AuthContext {
            key_id: "sess-1".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let ok = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            &HeaderMap::new(),
            Some(&owner),
            "req-ok",
            0,
        )
        .await
        .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let etag = ok
            .headers()
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let bytes = ok.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let data = &body["data"];
        assert_eq!(data["ready"]["ok"], true);
        assert_eq!(data["identity"]["authenticated"], true);
        assert_eq!(data["identity"]["ownerId"], 1);
        assert!(data["serverConfig"].is_object());
        assert!(data["modelRouting"].is_object());
        assert!(data["folders"]["items"].is_array());
        assert!(data["conversations"]["items"].is_array());
        assert!(data["pendingResume"]["conversations"].is_array());

        // Conditional GET honors ETag -> 304 Not Modified.
        let mut cond_headers = HeaderMap::new();
        cond_headers.insert(http::header::IF_NONE_MATCH, etag.parse().unwrap());
        let not_mod = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            &cond_headers,
            Some(&owner),
            "req-304",
            0,
        )
        .await
        .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
    }
}
