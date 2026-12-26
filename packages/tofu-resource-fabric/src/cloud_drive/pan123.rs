use super::helpers::*;
use super::types::*;
use serde_json::{json, Value};
use url::Url;

// ═══════════════════════════════════════════════════════════════════════════
// 4. 123Pan (123云盘) — Official Open API (`open-api.123pan.com`)
// ═══════════════════════════════════════════════════════════════════════════

async fn pan123_bearer(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<String, CloudDriveError> {
    let raw = clean_secret_str(config.secret.as_deref()).ok_or_else(|| {
        CloudDriveError::Auth(
            "123Pan credential missing. Provide Open API Bearer token or clientID:clientSecret."
                .into(),
        )
    })?;
    let creds = if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"].as_str().filter(|s| !s.is_empty()) {
            return Ok(tok.to_owned());
        }
        match (val["client_id"].as_str(), val["client_secret"].as_str()) {
            (Some(cid), Some(csec)) => Some((cid.to_owned(), csec.to_owned())),
            _ => None,
        }
    } else if let Some((cid, csec)) = raw.split_once(':') {
        if !cid.trim().is_empty() && !csec.trim().is_empty() && !raw.starts_with("eyJ") {
            Some((cid.trim().to_owned(), csec.trim().to_owned()))
        } else {
            None
        }
    } else {
        None
    };

    if let Some((client_id, client_secret)) = creds {
        let rep = transport
            .send(
                HttpRequest::post("https://open-api.123pan.com/api/v1/access_token")
                    .with_header("platform", "open_platform")
                    .with_json(&json!({
                        "clientID": client_id,
                        "clientSecret": client_secret,
                    })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("123Pan token exchange failed: {e}"),
            })?;
        let body = rep.json();
        if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
            return Err(CloudDriveError::Auth(
                "123Pan rejected clientID:clientSecret.".into(),
            ));
        }
        return body["data"]["accessToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| CloudDriveError::Auth("123Pan returned no accessToken.".into()));
    }
    Ok(strip_bearer_prefix(&raw))
}

pub(super) async fn pan123_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let rep = transport
        .send(
            HttpRequest::get("https://open-api.123pan.com/api/v1/user/info")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan user info failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "123Pan token invalid or expired.".into(),
        ));
    }
    let body = rep.json();
    if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "123Pan user/info failed: {}",
                body["message"].as_str().unwrap_or("unknown error")
            ),
        });
    }
    let d = &body["data"];
    let total = d["spacePermanent"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(d["spaceTemp"].as_u64().unwrap_or(0));
    Ok(CloudDriveQuota {
        account_label: d["nickname"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        used_bytes: d["spaceUsed"].as_u64(),
        total_bytes: (total > 0).then_some(total),
        drive_id: None,
        detail: Some("123Pan Open API connected".into()),
        http_status: Some(rep.status),
    })
}

async fn pan123_list_by_id(
    token: &str,
    parent_id: i64,
    parent_path: &str,
    search: Option<&str>,
    limit: usize,
    transport: &dyn CloudHttpTransport,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let mut url = Url::parse("https://open-api.123pan.com/api/v2/file/list").expect("fixed URL");
    let pid_str = parent_id.to_string();
    let lim_str = limit.clamp(1, 100).to_string();
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([
            ("parentFileId", pid_str.as_str()),
            ("limit", lim_str.as_str()),
        ]);
        if let Some(q) = search.filter(|s| !s.is_empty()) {
            qp.append_pair("searchData", q);
        }
    }
    let rep = transport
        .send(
            HttpRequest::get(url.as_str())
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan list failed: {e}"),
        })?;
    let body = rep.json();
    if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "123Pan file/list failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let list = body["data"]["fileList"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|row| row["trashed"].as_i64().unwrap_or(0) == 0)
                .filter_map(|row| {
                    let id = row["fileId"].as_i64()?.to_string();
                    let name = row["filename"].as_str()?.to_owned();
                    let is_folder = row["type"].as_i64() == Some(1);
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
                        mime_type: None,
                        modified_time: row["updateAt"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(list)
}

async fn pan123_resolve(
    token: &str,
    path: &str,
    transport: &dyn CloudHttpTransport,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    let segs = split_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if segs.is_empty() {
        return Ok(Some(CloudDriveEntry {
            id: "0".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let mut pid = 0i64;
    let mut cur_path = "/".to_owned();
    let mut current = None;
    for (idx, seg) in segs.iter().enumerate() {
        let items = pan123_list_by_id(token, pid, &cur_path, None, 100, transport).await?;
        let expect_dir = idx + 1 < segs.len();
        let found = items
            .into_iter()
            .find(|e| e.name == *seg && (!expect_dir || e.is_folder));
        match found {
            Some(it) => {
                pid = it.id.parse::<i64>().unwrap_or(0);
                cur_path = it.path.clone();
                current = Some(it);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

pub(super) async fn pan123_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    search: Option<&str>,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    if let Some(q) = search {
        return pan123_list_by_id(&token, 0, "/", Some(q), limit, transport).await;
    }
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let folder = pan123_resolve(&token, &norm, transport)
        .await?
        .ok_or_else(|| CloudDriveError::NotFound(format!("123Pan folder '{norm}' not found.")))?;
    let pid = folder.id.parse::<i64>().unwrap_or(0);
    pan123_list_by_id(&token, pid, &norm, None, limit, transport).await
}

pub(super) async fn pan123_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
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
        pan123_resolve(&token, path, transport)
            .await?
            .ok_or_else(|| CloudDriveError::NotFound(format!("123Pan file '{path}' not found.")))?
    };
    let mut url =
        Url::parse("https://open-api.123pan.com/api/v1/file/download_info").expect("fixed URL");
    url.query_pairs_mut().append_pair("fileId", &entry.id);
    let rep = transport
        .send(
            HttpRequest::get(url.as_str())
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan download_info failed: {e}"),
        })?;
    let body = rep.json();
    if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "123Pan download_info failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let dl_url = body["data"]["downloadUrl"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("123Pan returned no downloadUrl.".into()))?;
    let validated_dl = validate_upstream_transfer_url(dl_url, &[], "123Pan download")?;
    let raw = transport
        .send(HttpRequest::get(validated_dl.as_str()))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan download failed: {e}"),
        })?;
    if !raw.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(raw.status),
            message: format!("123Pan download returned HTTP {}.", raw.status),
        });
    }
    Ok(format_read_result(entry, &raw.body, max_bytes))
}

pub(super) async fn pan123_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segs = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    if segs.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path.".into(),
        ));
    }
    let mut pid = 0i64;
    let mut cur_path = "/".to_owned();
    for seg in &segs {
        let items = pan123_list_by_id(&token, pid, &cur_path, None, 100, transport).await?;
        if let Some(dir) = items.into_iter().find(|e| e.is_folder && e.name == *seg) {
            pid = dir.id.parse::<i64>().unwrap_or(0);
            cur_path = dir.path;
            continue;
        }
        let rep = transport
            .send(
                HttpRequest::post("https://open-api.123pan.com/upload/v1/file/mkdir")
                    .with_header("platform", "open_platform")
                    .with_header("authorization", format!("Bearer {token}"))
                    .with_json(&json!({ "name": seg, "parentID": pid })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("123Pan mkdir failed: {e}"),
            })?;
        let body = rep.json();
        if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
            return Err(CloudDriveError::Upstream {
                status: Some(rep.status),
                message: "123Pan mkdir failed.".into(),
            });
        }
        pid = body["data"]["dirID"].as_i64().unwrap_or(0);
        cur_path = join_remote_path(&cur_path, seg);
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: Some(pid.to_string()),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

pub(super) async fn pan123_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segs = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((file_name, dir_segs)) = segs.split_last() else {
        return Err(CloudDriveError::InvalidInput("Specify a file path.".into()));
    };
    let parent_id = if dir_segs.is_empty() {
        0i64
    } else {
        let parent_path = format!("/{}", dir_segs.join("/"));
        let created = pan123_mkdir(config, transport, &parent_path).await?;
        created.id.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
    };
    let etag = md5_hex(content);
    let create_rep = transport
        .send(
            HttpRequest::post("https://open-api.123pan.com/upload/v1/file/create")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "parentFileID": parent_id,
                    "filename": file_name,
                    "etag": etag,
                    "size": content.len(),
                    "duplicate": 2,
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan create upload failed: {e}"),
        })?;
    let body = create_rep.json();
    if !create_rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(create_rep.status),
            message: format!(
                "123Pan upload create failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    if body["data"]["reuse"].as_bool() == Some(true) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: body["data"]["fileID"].as_i64().map(|n| n.to_string()),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }
    let preupload_id = body["data"]["preuploadID"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "123Pan create upload returned no preuploadID.".into(),
        })?;
    let url_rep = transport
        .send(
            HttpRequest::post("https://open-api.123pan.com/upload/v1/file/get_upload_url")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({ "preuploadID": preupload_id, "sliceNo": 1 })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan get_upload_url failed: {e}"),
        })?;
    let url_json = url_rep.json();
    if !url_rep.is_success() || url_json["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(url_rep.status),
            message: format!(
                "123Pan get_upload_url failed: {}",
                url_json["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let presigned = url_json["data"]["presignedURL"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "123Pan returned no presignedURL.".into(),
        })?
        .to_owned();
    let validated_up = validate_upstream_transfer_url(&presigned, &[], "123Pan upload")?;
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
            message: format!("123Pan PUT failed: {e}"),
        })?;
    if !put_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(put_rep.status),
            message: format!("123Pan PUT returned HTTP {}.", put_rep.status),
        });
    }
    let comp_rep = transport
        .send(
            HttpRequest::post("https://open-api.123pan.com/upload/v1/file/upload_complete")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({ "preuploadID": preupload_id })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan upload_complete failed: {e}"),
        })?;
    let comp_json = comp_rep.json();
    if !comp_rep.is_success() || comp_json["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(comp_rep.status),
            message: format!(
                "123Pan upload_complete failed: {}",
                comp_json["message"].as_str().unwrap_or("error")
            ),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: comp_json["data"]["fileID"].as_i64().map(|n| n.to_string()),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}
