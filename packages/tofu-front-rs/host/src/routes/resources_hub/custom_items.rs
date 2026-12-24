use crate::auth::AuthContext;
use crate::routes::fernet::seal_bound_secret_async;
use crate::routes::{
    now_millis, parse_json_body, random_hex, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use tofu_resource_fabric::hub::{
    clean_endpoint, clean_mount_path, clean_optional_text, clean_required_text, clean_subtype,
    provider_family_for_subtype, valid_credential_id, valid_item_id, CustomResourceRecord,
    HubCategory, HubResourceItem, HUB_ITEMS_NAMESPACE, HUB_SECRET_PURPOSE,
    MAX_CUSTOM_ITEMS_PER_OWNER, MAX_NAME_LEN, MAX_NOTES_LEN, MAX_PROVIDER_LEN, MAX_REGION_LEN,
    MAX_SUBSCRIPTION_LEN,
};

use super::credentials::{
    create_shared_credential_for_resource, credential_name_map, get_credential_record,
    list_credential_records,
};
use super::*;

pub(super) const ITEM_PAGE_LIMIT: usize = 256;
pub(super) const CREATE_FIELDS: &[&str] = &[
    "id",
    "category",
    "subtype",
    "name",
    "provider",
    "endpoint",
    "mount_path",
    "region",
    "access_mode",
    "linked_subscription",
    "tags",
    "notes",
    "enabled",
    "secret",
    "credential_id",
    "save_credential_name",
];

pub(super) const PATCH_FIELDS: &[&str] = &[
    "category",
    "subtype",
    "name",
    "provider",
    "endpoint",
    "mount_path",
    "region",
    "access_mode",
    "linked_subscription",
    "tags",
    "notes",
    "enabled",
    "secret",
    "credential_id",
    "save_credential_name",
    "clear_secret",
    "expected_version",
];

pub(super) async fn list_custom_records(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<(CustomResourceRecord, i64)>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut out = Vec::new();
    loop {
        let page = routes
            .query(
                "record.list",
                json_map(json!({
                    "namespace": HUB_ITEMS_NAMESPACE,
                    "prefix": prefix,
                    "after_key": after,
                    "limit": ITEM_PAGE_LIMIT,
                    "user_id": owner,
                })),
            )
            .await?;
        let rows = page
            .as_array()
            .ok_or_else(|| integrity_err("Invalid resource hub records page"))?;
        for row in rows {
            let key = row["key"].as_str().unwrap_or_default();
            after = key.to_owned();
            let version = row["version"].as_i64().unwrap_or(1);
            let record: CustomResourceRecord = match serde_json::from_value(row["value"].clone()) {
                Ok(parsed) => parsed,
                Err(_) => continue,
            };
            if key == CustomResourceRecord::storage_key(owner, &record.id) {
                out.push((record, version));
            }
        }
        if rows.len() < ITEM_PAGE_LIMIT {
            break;
        }
    }
    out.sort_by(|a, b| a.0.name.cmp(&b.0.name).then_with(|| a.0.id.cmp(&b.0.id)));
    Ok(out)
}

pub(super) async fn get_custom_record_pub(
    routes: &NativeRoutes,
    owner: i64,
    item_id: &str,
) -> Result<Option<(CustomResourceRecord, i64)>, RouteStorageError> {
    get_custom_record(routes, owner, item_id).await
}

pub(super) async fn get_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    item_id: &str,
) -> Result<Option<(CustomResourceRecord, i64)>, RouteStorageError> {
    if !valid_item_id(item_id) {
        return Ok(None);
    }
    let key = CustomResourceRecord::storage_key(owner, item_id);
    let row = routes
        .query(
            "record.get",
            json_map(json!({
                "namespace": HUB_ITEMS_NAMESPACE,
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
        .ok_or_else(|| integrity_err("Invalid resource hub item revision"))?;
    let record: CustomResourceRecord = serde_json::from_value(row["value"].clone())
        .map_err(|_| integrity_err("Invalid resource hub item record"))?;
    Ok(Some((record, version)))
}

pub(super) async fn put_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    let key = CustomResourceRecord::storage_key(owner, &record.id);
    let suffix = random_hex(12).map_err(integrity_err)?;
    let receipt = routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": HUB_ITEMS_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
                "value": record,
            })),
            Some(format!("resource-hub-put:{suffix}")),
        )
        .await?;
    let version = receipt["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .unwrap_or(expected_version + 1);
    routes.notify_devices_changed(owner);
    Ok(version)
}

pub(super) async fn delete_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    item_id: &str,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let key = CustomResourceRecord::storage_key(owner, item_id);
    let suffix = random_hex(12).map_err(integrity_err)?;
    routes
        .command(
            "record.delete",
            json_map(json!({
                "namespace": HUB_ITEMS_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
            })),
            Some(format!("resource-hub-del:{suffix}")),
        )
        .await?;
    routes.notify_devices_changed(owner);
    Ok(())
}

pub(super) async fn handle_list_items(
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
    let (records_res, creds_res) = tokio::join!(
        list_custom_records(routes, owner),
        list_credential_records(routes, owner),
    );
    let records = match records_res {
        Ok(records) => records,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let cred_names = credential_name_map(&creds_res.unwrap_or_default());
    let items: Vec<HubResourceItem> = records
        .into_iter()
        .map(|(record, version)| {
            let cname = record
                .credential_id
                .as_deref()
                .and_then(|id| cred_names.get(id))
                .map(String::as_str);
            record.to_hub_item_with_credential(version, cname)
        })
        .collect();
    let payload = json!({ "items": items });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_get_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    let cred_name = if let Some(cid) = record.credential_id.as_deref() {
        get_credential_record(routes, owner, cid)
            .await
            .ok()
            .flatten()
            .map(|(c, _)| c.name)
    } else {
        None
    };
    let value =
        json!({ "item": record.to_hub_item_with_credential(version, cred_name.as_deref()) });
    v4_conditional_read_response(method, headers, &value, request_id)
}

pub(super) async fn handle_create_item(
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
    let payload = match parse_json_body(body, headers, true, true, Some(CREATE_FIELDS)) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let existing = match list_custom_records(routes, owner).await {
        Ok(list) => list,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if existing.len() >= MAX_CUSTOM_ITEMS_PER_OWNER {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "resource_hub_limit_reached",
            "Maximum custom resource count reached for this owner.",
            path,
            request_id,
        );
    }

    let category = match payload
        .get("category")
        .and_then(Value::as_str)
        .and_then(HubCategory::parse)
    {
        Some(cat) => cat,
        None => return v4_bad_request(
            method,
            "category must be one of nodes, compute, storage, knowledge, network, subscriptions.",
            path,
            request_id,
        ),
    };
    let subtype = match clean_subtype(
        payload
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("custom"),
    ) {
        Ok(v) => v,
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
    let provider = match clean_optional_text(
        "provider",
        payload.get("provider").and_then(Value::as_str),
        MAX_PROVIDER_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let endpoint = match clean_endpoint(payload.get("endpoint").and_then(Value::as_str)) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let mount_path = match clean_mount_path(payload.get("mount_path").and_then(Value::as_str)) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    if let Some(raw_mount) = mount_path.as_deref() {
        if let Err((status, code, msg)) =
            cloud_ops::validate_local_mount_path(routes, principal, owner, raw_mount).await
        {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    }
    let region = match clean_optional_text(
        "region",
        payload.get("region").and_then(Value::as_str),
        MAX_REGION_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let linked_subscription = match clean_optional_text(
        "linked_subscription",
        payload.get("linked_subscription").and_then(Value::as_str),
        MAX_SUBSCRIPTION_LEN,
    ) {
        Ok(v) => v,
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
    let access_mode = match parse_access_mode(payload.get("access_mode")) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let tags = match parse_tags(payload.get("tags")) {
        Ok(v) => v.unwrap_or_default(),
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let id = if let Some(explicit) = payload.get("id").and_then(Value::as_str) {
        let trimmed = explicit.trim().to_ascii_lowercase();
        if !valid_item_id(&trimmed) {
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
            Ok(hex) => format!("res-{hex}"),
            Err(_) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "resource_id_unavailable",
                    "Could not generate resource identifier.",
                    path,
                    request_id,
                )
            }
        }
    };

    if existing.iter().any(|(r, _)| r.id == id) {
        return v4_conflict(
            method,
            "A resource with this id already exists.",
            path,
            request_id,
        );
    }

    let explicit_cred_id = match payload.get("credential_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) if raw.trim().is_empty() => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim().to_ascii_lowercase();
            if !valid_credential_id(&trimmed) {
                return v4_bad_request(method, "Invalid credential_id.", path, request_id);
            }
            Some(trimmed)
        }
        _ => return v4_bad_request(method, "credential_id must be a string.", path, request_id),
    };
    let save_cred_name = match clean_optional_text(
        "save_credential_name",
        payload.get("save_credential_name").and_then(Value::as_str),
        MAX_NAME_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_secret = payload
        .get("secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let mut credential_id: Option<String> = None;
    let mut credential_name: Option<String> = None;
    let mut sealed_secret: Option<String> = None;

    if let Some(cid) = explicit_cred_id {
        match get_credential_record(routes, owner, &cid).await {
            Ok(Some((cred, _))) => {
                credential_id = Some(cred.id);
                credential_name = Some(cred.name);
            }
            Ok(None) => {
                return v4_not_found(
                    method,
                    "Selected shared credential was not found.",
                    path,
                    request_id,
                )
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    } else if let Some(secret) = raw_secret {
        if let Some(shared_name) = save_cred_name {
            let family = provider_family_for_subtype(&subtype).to_owned();
            match create_shared_credential_for_resource(
                routes,
                owner,
                shared_name,
                family,
                secret,
                None,
                None,
            )
            .await
            {
                Ok((cred, _)) => {
                    credential_id = Some(cred.id);
                    credential_name = Some(cred.name);
                }
                Err((code, detail)) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        code,
                        detail,
                        path,
                        request_id,
                    )
                }
            }
        } else {
            match seal_bound_secret_async(
                &routes.config_dir(),
                secret,
                HUB_SECRET_PURPOSE,
                owner,
                &id,
            )
            .await
            {
                Ok(sealed) => sealed_secret = Some(sealed),
                Err(_) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "secret_seal_failed",
                        "Could not encrypt resource credential.",
                        path,
                        request_id,
                    )
                }
            }
        }
    }

    let now = now_millis();
    let record = CustomResourceRecord {
        id,
        category,
        subtype,
        name,
        provider,
        endpoint,
        mount_path,
        region,
        access_mode,
        linked_subscription,
        tags,
        notes,
        enabled,
        credential_id,
        sealed_secret,
        last_probe: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let version = match put_custom_record(routes, owner, &record, 0).await {
        Ok(ver) => ver,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({ "item": record.to_hub_item_with_credential(version, credential_name.as_deref()) }),
        request_id,
    )
}

pub(super) async fn handle_patch_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let payload = match parse_json_body(body, headers, true, true, Some(PATCH_FIELDS)) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((mut record, current_version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if let Some(expected) = payload.get("expected_version").and_then(Value::as_i64) {
        if expected != current_version {
            return v4_conflict(
                method,
                "Resource item was modified concurrently; refresh and retry.",
                path,
                request_id,
            );
        }
    }

    if let Some(cat_raw) = payload.get("category").and_then(Value::as_str) {
        match HubCategory::parse(cat_raw) {
            Some(cat) => record.category = cat,
            None => return v4_bad_request(method, "Invalid category.", path, request_id),
        }
    }
    if let Some(sub_raw) = payload.get("subtype").and_then(Value::as_str) {
        match clean_subtype(sub_raw) {
            Ok(v) => record.subtype = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if let Some(name_raw) = payload.get("name").and_then(Value::as_str) {
        match clean_required_text("name", name_raw, MAX_NAME_LEN) {
            Ok(v) => record.name = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("provider") {
        match clean_optional_text(
            "provider",
            payload.get("provider").and_then(Value::as_str),
            MAX_PROVIDER_LEN,
        ) {
            Ok(v) => record.provider = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("endpoint") {
        match clean_endpoint(payload.get("endpoint").and_then(Value::as_str)) {
            Ok(v) => record.endpoint = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("mount_path") {
        let cleaned = match clean_mount_path(payload.get("mount_path").and_then(Value::as_str)) {
            Ok(v) => v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        };
        if let Some(raw_mount) = cleaned.as_deref() {
            if let Err((status, code, msg)) =
                cloud_ops::validate_local_mount_path(routes, principal, owner, raw_mount).await
            {
                return v4_problem_with_code(method, status, code, &msg, path, request_id);
            }
        }
        record.mount_path = cleaned;
    }
    if payload.contains_key("region") {
        match clean_optional_text(
            "region",
            payload.get("region").and_then(Value::as_str),
            MAX_REGION_LEN,
        ) {
            Ok(v) => record.region = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("linked_subscription") {
        match clean_optional_text(
            "linked_subscription",
            payload.get("linked_subscription").and_then(Value::as_str),
            MAX_SUBSCRIPTION_LEN,
        ) {
            Ok(v) => record.linked_subscription = v,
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
    if payload.contains_key("access_mode") {
        match parse_access_mode(payload.get("access_mode")) {
            Ok(v) => record.access_mode = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("tags") {
        match parse_tags(payload.get("tags")) {
            Ok(v) => record.tags = v.unwrap_or_default(),
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
        record.enabled = enabled;
    }
    let save_cred_name = match clean_optional_text(
        "save_credential_name",
        payload.get("save_credential_name").and_then(Value::as_str),
        MAX_NAME_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let mut credential_name: Option<String> = None;
    if payload.get("clear_secret").and_then(Value::as_bool) == Some(true) {
        record.sealed_secret = None;
        record.credential_id = None;
    } else if payload.contains_key("credential_id") {
        match payload.get("credential_id") {
            Some(Value::Null) => record.credential_id = None,
            Some(Value::String(raw)) if raw.trim().is_empty() => record.credential_id = None,
            Some(Value::String(raw)) => {
                let cid = raw.trim().to_ascii_lowercase();
                if !valid_credential_id(&cid) {
                    return v4_bad_request(method, "Invalid credential_id.", path, request_id);
                }
                match get_credential_record(routes, owner, &cid).await {
                    Ok(Some((cred, _))) => {
                        record.credential_id = Some(cred.id);
                        record.sealed_secret = None;
                        credential_name = Some(cred.name);
                    }
                    Ok(None) => {
                        return v4_not_found(
                            method,
                            "Selected shared credential was not found.",
                            path,
                            request_id,
                        )
                    }
                    Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
                }
            }
            _ => {
                return v4_bad_request(
                    method,
                    "credential_id must be a string or null.",
                    path,
                    request_id,
                )
            }
        }
    } else if let Some(secret) = payload
        .get("secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Some(shared_name) = save_cred_name {
            let family = provider_family_for_subtype(&record.subtype).to_owned();
            match create_shared_credential_for_resource(
                routes,
                owner,
                shared_name,
                family,
                secret,
                None,
                None,
            )
            .await
            {
                Ok((cred, _)) => {
                    record.credential_id = Some(cred.id);
                    record.sealed_secret = None;
                    credential_name = Some(cred.name);
                }
                Err((code, detail)) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        code,
                        detail,
                        path,
                        request_id,
                    )
                }
            }
        } else {
            match seal_bound_secret_async(
                &routes.config_dir(),
                secret,
                HUB_SECRET_PURPOSE,
                owner,
                &record.id,
            )
            .await
            {
                Ok(sealed) => {
                    record.sealed_secret = Some(sealed);
                    record.credential_id = None;
                }
                Err(_) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "secret_seal_failed",
                        "Could not encrypt resource credential.",
                        path,
                        request_id,
                    )
                }
            }
        }
    }

    if credential_name.is_none() {
        if let Some(cid) = record.credential_id.as_deref() {
            credential_name = get_credential_record(routes, owner, cid)
                .await
                .ok()
                .flatten()
                .map(|(c, _)| c.name);
        }
    }

    record.updated_at_ms = now_millis();
    let version = match put_custom_record(routes, owner, &record, current_version).await {
        Ok(ver) => ver,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "item": record.to_hub_item_with_credential(version, credential_name.as_deref()) }),
        request_id,
    )
}

pub(super) async fn handle_delete_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((_, version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if let Err(err) = delete_custom_record(routes, owner, item_id, version).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "deleted": true, "id": item_id }),
        request_id,
    )
}

pub(super) async fn handle_discover(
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
    let existing = match list_custom_records(routes, owner).await {
        Ok(records) => records,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let candidates = cloud_ops::discover_local_candidates(&existing).await;
    let payload = json!({
        "candidates": candidates,
        "scanned_at_ms": now_millis(),
    });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_probe_all(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let records = match list_custom_records(routes, owner).await {
        Ok(list) => list,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let enabled_records: Vec<(CustomResourceRecord, i64)> =
        records.into_iter().filter(|(rec, _)| rec.enabled).collect();
    let futures: Vec<_> = enabled_records
        .iter()
        .map(|(rec, _)| cloud_ops::probe_custom_record(routes, principal, owner, rec))
        .collect();
    let probes = futures_util::future::join_all(futures).await;

    let mut online = 0usize;
    let mut attention = 0usize;
    let mut offline = 0usize;
    let mut results = Vec::with_capacity(enabled_records.len());

    for ((mut rec, version), probe) in enabled_records.into_iter().zip(probes) {
        if probe.status.is_available() {
            online += 1;
        } else if probe.status.needs_attention() {
            attention += 1;
        } else {
            offline += 1;
        }
        rec.last_probe = Some(probe.clone());
        rec.updated_at_ms = now_millis();
        let new_version = put_custom_record(routes, owner, &rec, version)
            .await
            .unwrap_or(version);
        results.push(json!({
            "id": rec.id,
            "name": rec.name,
            "item": rec.to_hub_item(new_version),
            "probe": probe,
        }));
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "probed": results.len(),
            "online": online,
            "attention": attention,
            "offline": offline,
            "results": results,
        }),
        request_id,
    )
}

pub(super) async fn handle_probe_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((mut record, version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };

    let probe = cloud_ops::probe_custom_record(routes, principal, owner, &record).await;

    record.last_probe = Some(probe.clone());
    record.updated_at_ms = now_millis();
    let new_version = match put_custom_record(routes, owner, &record, version).await {
        Ok(ver) => ver,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "item": record.to_hub_item(new_version), "probe": probe }),
        request_id,
    )
}
