//! Owner-scoped shared Resource Center credentials CRUD & summary projection.
//!
//! Eliminates duplicate secret entry across ALL Resource Center resources
//! (multiple S3/OSS/COS/R2 buckets, WebDAV/NAS/Nutstore directories, AList
//! gateways, domestic cloud drives, Git forges, Feishu/Yuque/Notion spaces,
//! ModelScope/HF repos, databases, and GPU clusters).
//!
//! Security invariants:
//! - Every credential is owner-scoped (`{owner}:{credential_id}`) and Fernet-
//!   sealed bound to `(owner, HUB_CREDENTIAL_SECRET_PURPOSE, credential_id)`.
//! - API responses NEVER return plaintext or ciphertext secrets—only safe
//!   redacted metadata (`account_hint`, `linked_resource_ids`, `provider_family`).
//! - Rotating a shared credential updates every linked resource immediately.
//! - Deleting a credential in active use is refused with `409 Conflict`
//!   (`credential_in_use`) unless `?force=true` is passed.

use crate::auth::AuthContext;
use crate::routes::fernet::seal_bound_secret_async;
use crate::routes::{
    now_millis, parse_json_body, parse_query_pairs, random_hex, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tofu_resource_fabric::hub::{
    clean_optional_text, clean_provider_family, clean_required_text, redact_secret_hint,
    valid_credential_id, CustomResourceRecord, ResourceCredentialRecord, ResourceCredentialSummary,
    HUB_CREDENTIALS_NAMESPACE, HUB_CREDENTIAL_SECRET_PURPOSE, MAX_ACCOUNT_HINT_LEN, MAX_NAME_LEN,
    MAX_NOTES_LEN,
};

use super::custom_items::{list_custom_records, put_custom_record};
use super::{integrity_err, json_map, require_admin_owner, require_read_owner};

const CREDENTIAL_PAGE_LIMIT: usize = 256;

const CREATE_CREDENTIAL_FIELDS: &[&str] = &[
    "id",
    "name",
    "provider_family",
    "secret",
    "account_hint",
    "notes",
];

const PATCH_CREDENTIAL_FIELDS: &[&str] = &[
    "name",
    "provider_family",
    "secret",
    "account_hint",
    "notes",
    "expected_version",
];

pub(super) async fn list_credential_records(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<(ResourceCredentialRecord, i64)>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut out = Vec::new();
    loop {
        let page = routes
            .query(
                "record.list",
                json_map(json!({
                    "namespace": HUB_CREDENTIALS_NAMESPACE,
                    "prefix": prefix,
                    "after_key": after,
                    "limit": CREDENTIAL_PAGE_LIMIT,
                    "user_id": owner,
                })),
            )
            .await?;
        let rows = page
            .as_array()
            .ok_or_else(|| integrity_err("Invalid resource credentials page"))?;
        for row in rows {
            let key = row["key"].as_str().unwrap_or_default();
            after = key.to_owned();
            let version = row["version"].as_i64().unwrap_or(1);
            let record: ResourceCredentialRecord =
                match serde_json::from_value(row["value"].clone()) {
                    Ok(parsed) => parsed,
                    Err(_) => continue,
                };
            if key == ResourceCredentialRecord::storage_key(owner, &record.id) {
                out.push((record, version));
            }
        }
        if rows.len() < CREDENTIAL_PAGE_LIMIT {
            break;
        }
    }
    out.sort_by(|a, b| {
        a.0.provider_family
            .cmp(&b.0.provider_family)
            .then_with(|| a.0.name.cmp(&b.0.name))
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    Ok(out)
}

pub(super) async fn get_credential_record(
    routes: &NativeRoutes,
    owner: i64,
    credential_id: &str,
) -> Result<Option<(ResourceCredentialRecord, i64)>, RouteStorageError> {
    if !valid_credential_id(credential_id) {
        return Ok(None);
    }
    let key = ResourceCredentialRecord::storage_key(owner, credential_id);
    let row = routes
        .query(
            "record.get",
            json_map(json!({
                "namespace": HUB_CREDENTIALS_NAMESPACE,
                "key": key,
                "user_id": owner,
            })),
        )
        .await?;
    if row.is_null() {
        return Ok(None);
    }
    let version = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| integrity_err("Invalid resource credential revision"))?;
    let record: ResourceCredentialRecord = serde_json::from_value(row["value"].clone())
        .map_err(|_| integrity_err("Invalid resource credential record"))?;
    Ok(Some((record, version)))
}

async fn put_credential_record(
    routes: &NativeRoutes,
    owner: i64,
    record: &ResourceCredentialRecord,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    let key = ResourceCredentialRecord::storage_key(owner, &record.id);
    let suffix = random_hex(12).map_err(integrity_err)?;
    let receipt = routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": HUB_CREDENTIALS_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
                "value": record,
            })),
            Some(format!("resource-cred-put:{suffix}")),
        )
        .await?;
    let version = receipt["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .unwrap_or(expected_version + 1);
    routes.notify_devices_changed(owner);
    Ok(version)
}

async fn delete_credential_record(
    routes: &NativeRoutes,
    owner: i64,
    credential_id: &str,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let key = ResourceCredentialRecord::storage_key(owner, credential_id);
    let suffix = random_hex(12).map_err(integrity_err)?;
    routes
        .command(
            "record.delete",
            json_map(json!({
                "namespace": HUB_CREDENTIALS_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
            })),
            Some(format!("resource-cred-del:{suffix}")),
        )
        .await?;
    routes.notify_devices_changed(owner);
    Ok(())
}

/// Internal helper used when a user saves a resource secret as a named reusable
/// credential directly from the Resource Store create/edit modal.
pub(super) async fn create_shared_credential_for_resource(
    routes: &NativeRoutes,
    owner: i64,
    name: String,
    provider_family: String,
    secret: &str,
    account_hint: Option<String>,
    notes: Option<String>,
) -> Result<(ResourceCredentialRecord, i64), (&'static str, &'static str)> {
    let hex = random_hex(8).map_err(|_| {
        (
            "credential_id_unavailable",
            "Could not generate shared credential identifier.",
        )
    })?;
    let id = format!("cred-{hex}");
    let sealed_secret = seal_bound_secret_async(
        &routes.config_dir(),
        secret,
        HUB_CREDENTIAL_SECRET_PURPOSE,
        owner,
        &id,
    )
    .await
    .map_err(|_| ("secret_seal_failed", "Could not encrypt shared credential."))?;
    let now = now_millis();
    let derived_hint = account_hint.or_else(|| redact_secret_hint(secret));
    let record = ResourceCredentialRecord {
        id,
        name,
        provider_family,
        account_hint: derived_hint,
        notes,
        sealed_secret,
        created_at_ms: now,
        updated_at_ms: now,
    };
    let version = put_credential_record(routes, owner, &record, 0)
        .await
        .map_err(|_| {
            (
                "credential_storage_failed",
                "Could not store shared resource credential.",
            )
        })?;
    Ok((record, version))
}

pub(super) fn credential_name_map(
    creds: &[(ResourceCredentialRecord, i64)],
) -> BTreeMap<String, String> {
    creds
        .iter()
        .map(|(rec, _)| (rec.id.clone(), rec.name.clone()))
        .collect()
}

pub(super) async fn build_credential_summaries(
    routes: &NativeRoutes,
    owner: i64,
    creds: &[(ResourceCredentialRecord, i64)],
    custom_items: &[(CustomResourceRecord, i64)],
    colab_summary: Option<&crate::routes::colab::ColabHubSummary>,
    gdrive_summary: Option<&crate::routes::gdrive::GdriveHubSummary>,
) -> Vec<ResourceCredentialSummary> {
    let mut out = Vec::with_capacity(creds.len() + 1);
    if let Some(google) =
        crate::routes::colab::shared_oauth_summary(routes, owner, colab_summary, gdrive_summary)
            .await
    {
        out.push(google);
    }
    let mut linked_by_cred: BTreeMap<&str, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for (item, _) in custom_items {
        if let Some(cid) = item.credential_id.as_deref() {
            let entry = linked_by_cred.entry(cid).or_default();
            entry.0.push(format!("custom:{}", item.id));
            entry.1.push(item.name.clone());
        }
    }
    for (rec, version) in creds {
        let (ids, names) = linked_by_cred.remove(rec.id.as_str()).unwrap_or_default();
        out.push(rec.to_summary(*version, ids, names));
    }
    out
}

pub(super) async fn handle_list_credentials(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let (creds_res, items_res, colab_res, gdrive_res) = tokio::join!(
        list_credential_records(routes, owner),
        list_custom_records(routes, owner),
        crate::routes::colab::hub_summary(routes, owner),
        crate::routes::gdrive::hub_summary(routes, owner),
    );
    let creds = match creds_res {
        Ok(list) => list,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let items = items_res.unwrap_or_default();
    let summaries = build_credential_summaries(
        routes,
        owner,
        &creds,
        &items,
        colab_res.ok().as_ref(),
        gdrive_res.ok().as_ref(),
    )
    .await;
    let payload = json!({ "credentials": summaries });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_create_credential(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let payload = match parse_json_body(body, headers, true, true, Some(CREATE_CREDENTIAL_FIELDS)) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let name = match clean_required_text(
        "name",
        payload.get("name").and_then(Value::as_str).unwrap_or(""),
        MAX_NAME_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let provider_family = match clean_provider_family(
        payload
            .get("provider_family")
            .and_then(Value::as_str)
            .unwrap_or("generic"),
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(secret) = payload
        .get("secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return v4_bad_request(
            method,
            "secret is required when creating a shared resource credential.",
            path,
            request_id,
        );
    };
    let account_hint = match clean_optional_text(
        "account_hint",
        payload.get("account_hint").and_then(Value::as_str),
        MAX_ACCOUNT_HINT_LEN,
    ) {
        Ok(v) => v.or_else(|| redact_secret_hint(secret)),
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let notes = match clean_optional_text(
        "notes",
        payload.get("notes").and_then(Value::as_str),
        MAX_NOTES_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let id = if let Some(explicit) = payload.get("id").and_then(Value::as_str) {
        let trimmed = explicit.trim().to_ascii_lowercase();
        if !valid_credential_id(&trimmed) {
            return v4_bad_request(
                method,
                "id must be 2..=64 lowercase alphanumeric characters, '-', '_' or '.'.",
                path,
                request_id,
            );
        }
        trimmed
    } else {
        match random_hex(8) {
            Ok(hex) => format!("cred-{hex}"),
            Err(_) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "credential_id_unavailable",
                    "Could not generate shared credential identifier.",
                    path,
                    request_id,
                )
            }
        }
    };

    match get_credential_record(routes, owner, &id).await {
        Ok(Some(_)) => {
            return v4_conflict(
                method,
                "A shared credential with this id already exists.",
                path,
                request_id,
            )
        }
        Ok(None) => {}
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }

    let sealed_secret = match seal_bound_secret_async(
        &routes.config_dir(),
        secret,
        HUB_CREDENTIAL_SECRET_PURPOSE,
        owner,
        &id,
    )
    .await
    {
        Ok(s) => s,
        Err(_) => {
            return v4_problem_with_code(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "secret_seal_failed",
                "Could not encrypt shared resource credential.",
                path,
                request_id,
            )
        }
    };
    let now = now_millis();
    let record = ResourceCredentialRecord {
        id,
        name,
        provider_family,
        account_hint,
        notes,
        sealed_secret,
        created_at_ms: now,
        updated_at_ms: now,
    };
    let version = match put_credential_record(routes, owner, &record, 0).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({ "credential": record.to_summary(version, Vec::new(), Vec::new()) }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_patch_credential(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    credential_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let payload = match parse_json_body(body, headers, true, true, Some(PATCH_CREDENTIAL_FIELDS)) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match get_credential_record(routes, owner, credential_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((mut record, current_version)) = found else {
        return v4_not_found(method, "Shared credential not found.", path, request_id);
    };
    if let Some(expected) = payload.get("expected_version").and_then(Value::as_i64) {
        if expected != current_version {
            return v4_conflict(
                method,
                "Shared credential was modified concurrently; refresh and retry.",
                path,
                request_id,
            );
        }
    }
    if let Some(raw) = payload.get("name").and_then(Value::as_str) {
        match clean_required_text("name", raw, MAX_NAME_LEN) {
            Ok(v) => record.name = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if let Some(raw) = payload.get("provider_family").and_then(Value::as_str) {
        match clean_provider_family(raw) {
            Ok(v) => record.provider_family = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("notes") {
        match clean_optional_text(
            "notes",
            payload.get("notes").and_then(Value::as_str),
            MAX_NOTES_LEN,
        ) {
            Ok(v) => record.notes = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    let explicit_hint = payload.contains_key("account_hint");
    if explicit_hint {
        match clean_optional_text(
            "account_hint",
            payload.get("account_hint").and_then(Value::as_str),
            MAX_ACCOUNT_HINT_LEN,
        ) {
            Ok(v) => record.account_hint = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if let Some(secret) = payload
        .get("secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        match seal_bound_secret_async(
            &routes.config_dir(),
            secret,
            HUB_CREDENTIAL_SECRET_PURPOSE,
            owner,
            &record.id,
        )
        .await
        {
            Ok(sealed) => {
                record.sealed_secret = sealed;
                if !explicit_hint {
                    if let Some(derived) = redact_secret_hint(secret) {
                        record.account_hint = Some(derived);
                    }
                }
            }
            Err(_) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "secret_seal_failed",
                    "Could not encrypt rotated shared resource credential.",
                    path,
                    request_id,
                )
            }
        }
    }
    record.updated_at_ms = now_millis();
    let new_version = match put_credential_record(routes, owner, &record, current_version).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let custom_items = list_custom_records(routes, owner).await.unwrap_or_default();
    let mut linked_ids = Vec::new();
    let mut linked_names = Vec::new();
    for (item, _) in &custom_items {
        if item.credential_id.as_deref() == Some(record.id.as_str()) {
            linked_ids.push(format!("custom:{}", item.id));
            linked_names.push(item.name.clone());
        }
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "credential": record.to_summary(new_version, linked_ids, linked_names) }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_delete_credential(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    credential_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_credential_record(routes, owner, credential_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, current_version)) = found else {
        return v4_not_found(method, "Shared credential not found.", path, request_id);
    };
    let force = parse_query_pairs(query)
        .into_iter()
        .any(|(k, v)| k == "force" && matches!(v.as_str(), "1" | "true" | "yes"));
    let custom_items = match list_custom_records(routes, owner).await {
        Ok(items) => items,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let referencing: Vec<(CustomResourceRecord, i64)> = custom_items
        .into_iter()
        .filter(|(item, _)| item.credential_id.as_deref() == Some(record.id.as_str()))
        .collect();
    if !referencing.is_empty() && !force {
        let names: Vec<&str> = referencing.iter().map(|(i, _)| i.name.as_str()).collect();
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "credential_in_use",
            &format!(
                "Shared credential '{}' is currently used by: {}. Unlink or pass ?force=true to delete.",
                record.name,
                names.join(", ")
            ),
            path,
            request_id,
        );
    }
    if force {
        let now = now_millis();
        for (mut item, ver) in referencing {
            item.credential_id = None;
            item.updated_at_ms = now;
            if let Err(err) = put_custom_record(routes, owner, &item, ver).await {
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        }
    }
    if let Err(err) = delete_credential_record(routes, owner, &record.id, current_version).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "deleted": true, "id": record.id }),
        request_id,
    )
}
