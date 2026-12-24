use super::helpers::*;
use super::types::*;
use serde_json::{json, Value};

// ═══════════════════════════════════════════════════════════════════════════
// 8. OneDrive (Microsoft Graph `/v1.0/me/drive`)
// ═══════════════════════════════════════════════════════════════════════════

pub(super) async fn onedrive_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let rep = transport
        .send(
            HttpRequest::get("https://graph.microsoft.com/v1.0/me/drive")
                .with_header("authorization", format!("Bearer {tok}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "OneDrive access token invalid or expired.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive API returned HTTP {}.", rep.status),
        });
    }
    let j = rep.json();
    Ok(CloudDriveQuota {
        account_label: j["owner"]["user"]["displayName"]
            .as_str()
            .map(ToOwned::to_owned),
        used_bytes: j["quota"]["used"].as_u64(),
        total_bytes: j["quota"]["total"].as_u64(),
        drive_id: j["id"].as_str().map(ToOwned::to_owned),
        detail: Some("OneDrive Microsoft Graph API connected".into()),
        http_status: Some(rep.status),
    })
}

fn parse_onedrive_entries(body: &Value, parent_path: &str) -> Vec<CloudDriveEntry> {
    body["value"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let id = row["id"].as_str()?.to_owned();
                    let name = row["name"].as_str()?.to_owned();
                    let is_folder = row.get("folder").is_some_and(|v| !v.is_null());
                    Some(CloudDriveEntry {
                        id,
                        path: join_remote_path(parent_path, &name),
                        name,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: row["file"]["mimeType"].as_str().map(ToOwned::to_owned),
                        modified_time: row["lastModifiedDateTime"].as_str().map(ToOwned::to_owned),
                        web_view_link: row["webUrl"].as_str().map(ToOwned::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) async fn onedrive_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = if norm == "/" {
        format!(
            "https://graph.microsoft.com/v1.0/me/drive/root/children?$top={}",
            limit.clamp(1, 200)
        )
    } else {
        format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:{}:/children?$top={}",
            percent_encode_uri(&norm, false),
            limit.clamp(1, 200)
        )
    };
    let rep = transport
        .send(HttpRequest::get(url).with_header("authorization", format!("Bearer {tok}")))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive list failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive list returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_onedrive_entries(&rep.json(), &norm))
}

pub(super) async fn onedrive_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let q = percent_encode_uri(&query.replace('\'', "''"), true);
    let url = format!(
        "https://graph.microsoft.com/v1.0/me/drive/root/search(q='{q}')?$top={}",
        limit.clamp(1, 100)
    );
    let rep = transport
        .send(HttpRequest::get(url).with_header("authorization", format!("Bearer {tok}")))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive search returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_onedrive_entries(&rep.json(), "/"))
}

pub(super) async fn onedrive_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = format!(
        "https://graph.microsoft.com/v1.0/me/drive/root:{}:/content",
        percent_encode_uri(&norm, false)
    );
    let rep = transport
        .send(HttpRequest::get(url).with_header("authorization", format!("Bearer {tok}")))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive read failed: {e}"),
        })?;
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "OneDrive file '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive read returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: rep.header("content-type").map(ToOwned::to_owned),
        modified_time: None,
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

pub(super) async fn onedrive_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = format!(
        "https://graph.microsoft.com/v1.0/me/drive/root:{}:/content",
        percent_encode_uri(&norm, false)
    );
    let rep = transport
        .send(HttpRequest {
            method: "PUT".into(),
            url,
            headers: vec![
                ("authorization".into(), format!("Bearer {tok}")),
                ("content-type".into(), "application/octet-stream".into()),
            ],
            body: content.to_vec(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive upload failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive upload returned HTTP {}.", rep.status),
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

pub(super) async fn onedrive_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segs = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((name, parent_segs)) = segs.split_last() else {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path.".into(),
        ));
    };
    let url = if parent_segs.is_empty() {
        "https://graph.microsoft.com/v1.0/me/drive/root/children".to_owned()
    } else {
        let pp = format!("/{}", parent_segs.join("/"));
        format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:{}:/children",
            percent_encode_uri(&pp, false)
        )
    };
    let rep = transport
        .send(
            HttpRequest::post(url)
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(&json!({
                    "name": name,
                    "folder": {},
                    "@microsoft.graph.conflictBehavior": "rename",
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive mkdir failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive mkdir returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["id"].as_str().map(ToOwned::to_owned),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}
