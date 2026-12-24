use super::helpers::*;
use super::types::*;
use serde_json::json;
use url::Url;

// ═══════════════════════════════════════════════════════════════════════════
// 5. AList / OpenList (`alist`) — Universal 40+ Cloud Drive Aggregator
// ═══════════════════════════════════════════════════════════════════════════

fn alist_base_url(config: &CloudDriveConfig) -> Result<String, CloudDriveError> {
    let raw = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CloudDriveError::InvalidInput("AList / OpenList endpoint URL is required.".into())
        })?;
    let normalized = if let Some(rest) = raw.strip_prefix("alist://") {
        format!("http://{rest}")
    } else {
        raw.to_owned()
    };
    let parsed = Url::parse(&normalized)
        .map_err(|_| CloudDriveError::InvalidInput("Invalid AList endpoint URL.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CloudDriveError::InvalidInput(
            "AList endpoint must use http:// or https://.".into(),
        ));
    }
    Ok(normalized.trim_end_matches('/').to_owned())
}

async fn alist_auth_token(
    base: &str,
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<Option<String>, CloudDriveError> {
    let Some(raw) = clean_secret_str(config.secret.as_deref()) else {
        return Ok(None);
    };
    if let Some((user, pass)) = raw.split_once(':') {
        if !user.trim().is_empty() && !pass.is_empty() && !raw.starts_with("alist-") {
            let rep = transport
                .send(
                    HttpRequest::post(format!("{base}/api/auth/login")).with_json(&json!({
                        "username": user.trim(),
                        "password": pass,
                    })),
                )
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("AList login failed: {e}"),
                })?;
            let j = rep.json();
            if j["code"].as_i64() != Some(200) {
                return Err(CloudDriveError::Auth(format!(
                    "AList login failed: {}",
                    j["message"].as_str().unwrap_or("invalid credentials")
                )));
            }
            return Ok(j["data"]["token"].as_str().map(ToOwned::to_owned));
        }
    }
    Ok(Some(strip_bearer_prefix(&raw)))
}

pub(super) async fn alist_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let mut req = HttpRequest::get(format!("{base}/api/me"));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Could not reach AList / OpenList at {base}: {e}"),
        })?;
    let body = rep.json();
    let code = body["code"].as_i64().unwrap_or(0);
    if code == 401 || rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth("AList authentication failed.".into()));
    }
    if !rep.is_success() || (code != 0 && code != 200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList probe failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let username = body["data"]["username"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok(CloudDriveQuota {
        account_label: username,
        used_bytes: None,
        total_bytes: None,
        drive_id: None,
        detail: Some("AList / OpenList connected".into()),
        http_status: Some(rep.status),
    })
}

pub(super) async fn alist_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req = HttpRequest::post(format!("{base}/api/fs/list")).with_json(&json!({
        "path": norm,
        "page": 1,
        "per_page": limit.clamp(1, 200),
        "refresh": false,
    }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList list failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList list failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let entries = body["data"]["content"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_owned();
                    let is_folder = row["is_dir"].as_bool().unwrap_or(false);
                    let item_path = join_remote_path(&norm, &name);
                    Some(CloudDriveEntry {
                        id: item_path.clone(),
                        name,
                        path: item_path,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: row["modified"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

pub(super) async fn alist_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let mut req = HttpRequest::post(format!("{base}/api/fs/search")).with_json(&json!({
        "parent": "/",
        "keywords": query,
        "scope": 0,
        "page": 1,
        "per_page": limit.clamp(1, 100),
    }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList search failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList search failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let entries = body["data"]["content"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_owned();
                    let parent = row["parent"].as_str().unwrap_or("/");
                    let is_folder = row["is_dir"].as_bool().unwrap_or(false);
                    let item_path = join_remote_path(parent, &name);
                    Some(CloudDriveEntry {
                        id: item_path.clone(),
                        name,
                        path: item_path,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: None,
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

pub(super) async fn alist_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req =
        HttpRequest::post(format!("{base}/api/fs/get")).with_json(&json!({ "path": norm }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList get failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::NotFound(format!(
            "AList file '{norm}' not found."
        )));
    }
    let data = &body["data"];
    if data["is_dir"].as_bool() == Some(true) {
        return Err(CloudDriveError::InvalidInput("Target is a folder.".into()));
    }
    let raw_url = data["raw_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("AList returned no raw_url.".into()))?;
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: data["name"]
            .as_str()
            .unwrap_or_else(|| norm.rsplit('/').next().unwrap_or("file"))
            .to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: data["size"].as_u64(),
        mime_type: None,
        modified_time: data["modified"].as_str().map(ToOwned::to_owned),
        web_view_link: None,
    };
    let dl = transport
        .send(HttpRequest::get(raw_url))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList download failed: {e}"),
        })?;
    if !dl.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(dl.status),
            message: format!("AList download returned HTTP {}.", dl.status),
        });
    }
    Ok(format_read_result(entry, &dl.body, max_bytes))
}

pub(super) async fn alist_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req =
        HttpRequest::post(format!("{base}/api/fs/mkdir")).with_json(&json!({ "path": norm }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList mkdir failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList mkdir failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

pub(super) async fn alist_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req = HttpRequest {
        method: "PUT".into(),
        url: format!("{base}/api/fs/put"),
        headers: vec![
            ("file-path".into(), percent_encode_uri(&norm, false)),
            ("content-type".into(), "application/octet-stream".into()),
        ],
        body: content.to_vec(),
    };
    if let Some(tok) = &token {
        req.headers.push(("authorization".into(), tok.clone()));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList upload failed: {e}"),
        })?;
    let body = rep.json();
    if !rep.is_success() || (body["code"].as_i64().unwrap_or(200) != 200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList upload failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}
