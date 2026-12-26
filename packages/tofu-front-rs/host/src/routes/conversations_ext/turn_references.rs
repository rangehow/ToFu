//! Admit explicit conversation references through the current owner's conversation scope.

use super::turn_submit::{attended_tenant, AdmissionError};
use super::{AuthContext, NativeRoutes};
use crate::routes::{
    v4_bad_request, v4_forbidden, v4_not_found, v4_storage_problem, RouteStorageError,
};
use crate::BoxBody;
use http::{Method, Response};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) enum ReferenceError {
    Invalid,
    Forbidden,
    Missing,
    Storage(RouteStorageError),
    Scope(AdmissionError),
}

impl ReferenceError {
    pub(super) fn response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        match self {
            Self::Invalid => {
                v4_bad_request(method, "Invalid conversation reference", path, request_id)
            }
            Self::Forbidden => v4_forbidden(
                method,
                "Missing required scope: conversations",
                path,
                request_id,
            ),
            Self::Missing => v4_not_found(
                method,
                "Referenced conversation not found",
                path,
                request_id,
            ),
            Self::Storage(error) => v4_storage_problem(method, &error, path, request_id, false),
            Self::Scope(error) => error.response(method, path, request_id),
        }
    }
}

pub(super) async fn owned_references(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    current: &str,
    references: Option<&Value>,
) -> Result<Option<Vec<Value>>, ReferenceError> {
    let Some(references) = references.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let refs = references.as_array().ok_or(ReferenceError::Invalid)?;
    if !refs.is_empty() {
        if !principal.has_scope("conversations") {
            return Err(ReferenceError::Forbidden);
        }
        attended_tenant(routes, principal, owner).map_err(ReferenceError::Scope)?;
    }
    let mut seen = BTreeSet::new();
    let ids: Vec<&str> = refs
        .iter()
        .map(|reference| {
            reference["id"]
                .as_str()
                .filter(|id| {
                    !id.is_empty()
                        && *id == id.trim()
                        && *id != current
                        && id.chars().count() <= 256
                        && seen.insert(*id)
                })
                .ok_or(ReferenceError::Invalid)
        })
        .collect::<Result<_, _>>()?;
    let mut owned = Vec::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(Some(owned));
    }
    let payloads: Vec<serde_json::Map<String, Value>> = ids
        .iter()
        .map(
            |id| match json!({"conv_id":id,"user_id":owner,"derive_messages":false}) {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            },
        )
        .collect();
    let results = routes
        .query_many_results("conversation.get", payloads)
        .await;
    for (id, result) in ids.into_iter().zip(results) {
        let doc = result.map_err(|error| match error.code.as_str() {
            "database_forbidden" | "database_not_found" => ReferenceError::Missing,
            _ => ReferenceError::Storage(error),
        })?;
        if doc.is_null() {
            return Err(ReferenceError::Missing);
        }
        let doc = doc.as_object().ok_or_else(|| {
            ReferenceError::Storage(RouteStorageError::new(
                "database_protocol_error",
                "conversation metadata is malformed",
                false,
                None,
                Some("conversation.get".into()),
            ))
        })?;
        let title = doc
            .get("metadata")
            .and_then(|meta| meta.get("title"))
            .or_else(|| doc.get("title"))
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .unwrap_or("(untitled)");
        owned.push(json!({"id":id,"title":title}));
    }
    Ok(Some(owned))
}
