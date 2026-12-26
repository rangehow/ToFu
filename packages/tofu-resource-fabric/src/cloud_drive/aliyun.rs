use super::helpers::*;
use super::types::*;
use serde_json::{json, Value};

// ═══════════════════════════════════════════════════════════════════════════
// 3. Aliyun Drive (阿里云盘) — Official Open API (`openapi.alipan.com`)
// ═══════════════════════════════════════════════════════════════════════════

const ALIYUN_TRANSFER_HOSTS: &[&str] = &[
    "alipan.com",
    "aliyundrive.net",
    "aliyundrive.com",
    "aliyuncs.com",
];

fn parse_aliyun_secret(secret: Option<&str>) -> Result<(String, Option<String>), CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth("Aliyun Drive Open API access_token is required.".into())
    })?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let drive_id = val["drive_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            return Ok((tok.to_owned(), drive_id));
        }
    }
    Ok((strip_bearer_prefix(&raw), None))
}

async fn aliyun_resolve_drive_id(
    config: &CloudDriveConfig,
    token: &str,
    transport: &dyn CloudHttpTransport,
) -> Result<(String, Option<String>), CloudDriveError> {
    let (_, secret_drive) = parse_aliyun_secret(config.secret.as_deref())?;
    if let Some(did) = secret_drive.or_else(|| config.cached_drive_id.clone()) {
        return Ok((did, None));
    }
    let rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/user/getDriveInfo")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({})),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive getDriveInfo failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "Aliyun Drive Open API token invalid or expired.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Aliyun Drive getDriveInfo returned HTTP {}.", rep.status),
        });
    }
    let body = rep.json();
    let drive_id = body["resource_drive_id"]
        .as_str()
        .or_else(|| body["default_drive_id"].as_str())
        .or_else(|| body["backup_drive_id"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Aliyun Drive returned no drive_id.".into(),
        })?
        .to_owned();
    let nick = body["nick_name"]
        .as_str()
        .or_else(|| body["name"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok((drive_id, nick))
}

pub(super) async fn aliyun_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, nick) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let mut used = None;
    let mut total = None;
    let mut status = 200u16;
    if let Ok(sp) = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/user/getSpaceInfo")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({})),
        )
        .await
    {
        status = sp.status;
        if sp.is_success() {
            let j = sp.json();
            used = j["personal_space_info"]["used_size"].as_u64();
            total = j["personal_space_info"]["total_size"].as_u64();
        }
    }
    Ok(CloudDriveQuota {
        account_label: nick,
        used_bytes: used,
        total_bytes: total,
        drive_id: Some(drive_id),
        detail: Some("Aliyun Drive Open API connected".into()),
        http_status: Some(status),
    })
}

fn parse_aliyun_entries(body: &Value, parent_path: &str) -> Vec<CloudDriveEntry> {
    body["items"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let id = row["file_id"].as_str()?.to_owned();
                    let name = row["name"].as_str()?.to_owned();
                    let is_folder = row["type"].as_str() == Some("folder");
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
                        mime_type: row["mime_type"].as_str().map(ToOwned::to_owned),
                        modified_time: row["updated_at"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn aliyun_list_by_id(
    token: &str,
    drive_id: &str,
    parent_file_id: &str,
    parent_path: &str,
    limit: usize,
    transport: &dyn CloudHttpTransport,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/list")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent_file_id,
                    "limit": limit.clamp(1, 200),
                    "order_by": "name",
                    "order_direction": "ASC",
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive list failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "Aliyun Drive token unauthorized.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Aliyun Drive list returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_aliyun_entries(&rep.json(), parent_path))
}

async fn aliyun_resolve(
    token: &str,
    drive_id: &str,
    path: &str,
    transport: &dyn CloudHttpTransport,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    let segments = split_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Ok(Some(CloudDriveEntry {
            id: "root".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let mut parent = "root".to_owned();
    let mut cur_path = "/".to_owned();
    let mut current = None;
    for (idx, seg) in segments.iter().enumerate() {
        let items = aliyun_list_by_id(token, drive_id, &parent, &cur_path, 200, transport).await?;
        let expect_dir = idx + 1 < segments.len();
        let found = items
            .into_iter()
            .find(|e| e.name == *seg && (!expect_dir || e.is_folder));
        match found {
            Some(it) => {
                parent = it.id.clone();
                cur_path = it.path.clone();
                current = Some(it);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

pub(super) async fn aliyun_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let folder = aliyun_resolve(&token, &drive_id, &norm, transport)
        .await?
        .ok_or_else(|| {
            CloudDriveError::NotFound(format!("Aliyun Drive folder '{norm}' not found."))
        })?;
    if !folder.is_folder {
        return Err(CloudDriveError::InvalidInput(
            "Target is not a folder.".into(),
        ));
    }
    aliyun_list_by_id(&token, &drive_id, &folder.id, &norm, limit, transport).await
}

pub(super) async fn aliyun_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let escaped = query.replace('\\', "\\\\").replace('\'', "\\'");
    let rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/search")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "query": format!("name match '{escaped}'"),
                    "limit": limit.clamp(1, 100),
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Aliyun Drive search returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_aliyun_entries(&rep.json(), "/"))
}

pub(super) async fn aliyun_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let entry = if let Some(fid) = file_id.map(str::trim).filter(|s| !s.is_empty()) {
        CloudDriveEntry {
            id: fid.to_owned(),
            name: path.rsplit('/').next().unwrap_or(fid).to_owned(),
            path: path.to_owned(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }
    } else {
        aliyun_resolve(&token, &drive_id, path, transport)
            .await?
            .ok_or_else(|| {
                CloudDriveError::NotFound(format!("Aliyun Drive file '{path}' not found."))
            })?
    };
    let dl_rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/getDownloadUrl")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "file_id": entry.id,
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive getDownloadUrl failed: {e}"),
        })?;
    if !dl_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(dl_rep.status),
            message: format!(
                "Aliyun Drive getDownloadUrl returned HTTP {}.",
                dl_rep.status
            ),
        });
    }
    let url = dl_rep.json()["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("Aliyun Drive returned no download URL.".into()))?
        .to_owned();
    let validated_dl =
        validate_upstream_transfer_url(&url, ALIYUN_TRANSFER_HOSTS, "Aliyun Drive download")?;
    let raw = transport
        .send(HttpRequest::get(validated_dl.as_str()))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive download failed: {e}"),
        })?;
    if !raw.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(raw.status),
            message: format!("Aliyun Drive download returned HTTP {}.", raw.status),
        });
    }
    Ok(format_read_result(entry, &raw.body, max_bytes))
}

async fn aliyun_ensure_folders(
    token: &str,
    drive_id: &str,
    segments: &[String],
    transport: &dyn CloudHttpTransport,
) -> Result<String, CloudDriveError> {
    let mut parent = "root".to_owned();
    let mut cur_path = "/".to_owned();
    for seg in segments {
        let items = aliyun_list_by_id(token, drive_id, &parent, &cur_path, 200, transport).await?;
        if let Some(dir) = items.into_iter().find(|e| e.is_folder && e.name == *seg) {
            parent = dir.id;
            cur_path = dir.path;
            continue;
        }
        let rep = transport
            .send(
                HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/create")
                    .with_header("authorization", format!("Bearer {token}"))
                    .with_json(&json!({
                        "drive_id": drive_id,
                        "parent_file_id": parent,
                        "name": seg,
                        "type": "folder",
                        "check_name_mode": "refuse",
                    })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Aliyun Drive mkdir failed: {e}"),
            })?;
        if !rep.is_success() {
            return Err(CloudDriveError::Upstream {
                status: Some(rep.status),
                message: format!("Aliyun Drive mkdir returned HTTP {}.", rep.status),
            });
        }
        parent = rep.json()["file_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CloudDriveError::Upstream {
                status: None,
                message: "Aliyun Drive mkdir returned no file_id.".into(),
            })?
            .to_owned();
        cur_path = join_remote_path(&cur_path, seg);
    }
    Ok(parent)
}

pub(super) async fn aliyun_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path.".into(),
        ));
    }
    let fid = aliyun_ensure_folders(&token, &drive_id, &segments, transport).await?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: Some(fid),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

pub(super) async fn aliyun_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((file_name, dir_segs)) = segments.split_last() else {
        return Err(CloudDriveError::InvalidInput("Specify a file path.".into()));
    };
    let parent = aliyun_ensure_folders(&token, &drive_id, dir_segs, transport).await?;
    let create_rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/create")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent,
                    "name": file_name,
                    "type": "file",
                    "check_name_mode": "auto_rename",
                    "size": content.len(),
                    "part_info_list": [{ "part_number": 1 }],
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive create upload failed: {e}"),
        })?;
    if !create_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(create_rep.status),
            message: format!(
                "Aliyun Drive create upload returned HTTP {}.",
                create_rep.status
            ),
        });
    }
    let cjson = create_rep.json();
    let file_id = cjson["file_id"].as_str().unwrap_or("").to_owned();
    let upload_id = cjson["upload_id"].as_str().unwrap_or("").to_owned();
    if cjson["rapid_upload"].as_bool() == Some(true) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: (!file_id.is_empty()).then_some(file_id),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }
    let up_url = cjson["part_info_list"][0]["upload_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Aliyun Drive create upload returned no part upload_url.".into(),
        })?;
    let validated_up =
        validate_upstream_transfer_url(up_url, ALIYUN_TRANSFER_HOSTS, "Aliyun Drive upload")?;
    let put_rep = transport
        .send(HttpRequest {
            method: "PUT".into(),
            url: validated_up.as_str().to_owned(),
            headers: Vec::new(),
            body: content.to_vec(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive PUT failed: {e}"),
        })?;
    if !put_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(put_rep.status),
            message: format!("Aliyun Drive PUT returned HTTP {}.", put_rep.status),
        });
    }
    let comp_rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/complete")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "file_id": file_id,
                    "upload_id": upload_id,
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive complete failed: {e}"),
        })?;
    if !comp_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(comp_rep.status),
            message: format!("Aliyun Drive complete returned HTTP {}.", comp_rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: (!file_id.is_empty()).then_some(file_id),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}
