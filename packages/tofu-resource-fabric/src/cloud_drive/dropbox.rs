use super::helpers::*;
use super::types::*;
use serde_json::json;

// ═══════════════════════════════════════════════════════════════════════════
// 9. Dropbox (Dropbox API v2)
// ═══════════════════════════════════════════════════════════════════════════

pub(super) async fn dropbox_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/users/get_space_usage")
                .with_header("authorization", format!("Bearer {tok}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "Dropbox access token invalid or expired.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox API returned HTTP {}.", rep.status),
        });
    }
    let j = rep.json();
    Ok(CloudDriveQuota {
        account_label: None,
        used_bytes: j["used"].as_u64(),
        total_bytes: j["allocation"]["allocated"].as_u64(),
        drive_id: None,
        detail: Some("Dropbox API v2 connected".into()),
        http_status: Some(rep.status),
    })
}

pub(super) async fn dropbox_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let dbx_path = if norm == "/" { "" } else { norm.as_str() };
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/files/list_folder")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(&json!({ "path": dbx_path, "limit": limit.clamp(1, 200) })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox list failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox list returned HTTP {}.", rep.status),
        });
    }
    let entries = rep.json()["entries"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_owned();
                    let p = row["path_display"].as_str().unwrap_or(&name).to_owned();
                    let is_folder = row[".tag"].as_str() == Some("folder");
                    Some(CloudDriveEntry {
                        id: row["id"].as_str().unwrap_or(&p).to_owned(),
                        name,
                        path: p,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: row["server_modified"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

pub(super) async fn dropbox_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/files/search_v2")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(
                    &json!({ "query": query, "options": { "max_results": limit.clamp(1, 100) } }),
                ),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox search returned HTTP {}.", rep.status),
        });
    }
    let entries = rep.json()["matches"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let meta = &m["metadata"]["metadata"];
                    let name = meta["name"].as_str()?.to_owned();
                    let p = meta["path_display"].as_str().unwrap_or(&name).to_owned();
                    let is_folder = meta[".tag"].as_str() == Some("folder");
                    Some(CloudDriveEntry {
                        id: meta["id"].as_str().unwrap_or(&p).to_owned(),
                        name,
                        path: p,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            meta["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: meta["server_modified"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

pub(super) async fn dropbox_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let arg = serde_json::to_string(&json!({ "path": norm })).unwrap_or_default();
    let rep = transport
        .send(
            HttpRequest::post("https://content.dropboxapi.com/2/files/download")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_header("dropbox-api-arg", arg),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox download failed: {e}"),
        })?;
    if rep.status == 409 {
        return Err(CloudDriveError::NotFound(format!(
            "Dropbox file '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox download returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: None,
        modified_time: None,
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

pub(super) async fn dropbox_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let arg = serde_json::to_string(&json!({
        "path": norm,
        "mode": "overwrite",
        "autorename": false,
        "mute": false,
    }))
    .unwrap_or_default();
    let rep = transport
        .send(
            HttpRequest::post("https://content.dropboxapi.com/2/files/upload")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_header("dropbox-api-arg", arg)
                .with_body("application/octet-stream", content.to_vec()),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox upload failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox upload returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["id"].as_str().map(ToOwned::to_owned),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

pub(super) async fn dropbox_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/files/create_folder_v2")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(&json!({ "path": norm, "autorename": false })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox mkdir failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox mkdir returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["metadata"]["id"].as_str().map(ToOwned::to_owned),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}
