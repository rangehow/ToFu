use super::helpers::*;
use super::types::*;
use super::QUARK_UA;
use base64::Engine as _;
use serde_json::{json, Value};
use url::Url;

const QUARK_REFERER: &str = "https://pan.quark.cn/";
const QUARK_ORIGIN: &str = "https://pan.quark.cn";
const QUARK_ALLOWED_DOWNLOAD_HOSTS: &[&str] = &["quark.cn", "uc.cn", "aliyuncs.com"];
const QUARK_COOKIE_HOSTS: &[&str] = &["quark.cn", "uc.cn"];
const QUARK_ALLOWED_OSS_HOSTS: &[&str] = &["aliyuncs.com", "quark.cn"];
const QUARK_OSS_UA: &str = "aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit";

// ═══════════════════════════════════════════════════════════════════════════
// 2. Quark Drive (夸克网盘) — Native PC Cloud Drive API (Cookie)
// ═══════════════════════════════════════════════════════════════════════════

fn parse_quark_cookie(secret: Option<&str>) -> Result<String, CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth(
            "Quark Drive Cookie missing. Paste your pan.quark.cn browser Cookie in the sealed secret field."
                .into(),
        )
    })?;
    let cookie = if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        val["cookie"]
            .as_str()
            .map(strip_cookie_prefix)
            .unwrap_or_else(|| strip_cookie_prefix(&raw))
    } else {
        strip_cookie_prefix(&raw)
    };
    if cookie.is_empty() {
        return Err(CloudDriveError::Auth("Quark Drive Cookie is empty.".into()));
    }
    Ok(cookie)
}

fn quark_request(method: &str, url: &str, cookie: &str) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        url: url.into(),
        headers: vec![
            ("cookie".into(), cookie.to_owned()),
            ("referer".into(), QUARK_REFERER.into()),
            ("origin".into(), QUARK_ORIGIN.into()),
            ("user-agent".into(), QUARK_UA.into()),
            ("accept".into(), "application/json, text/plain, */*".into()),
        ],
        body: Vec::new(),
    }
}

fn quark_check_reply(reply: &HttpReply, context: &str) -> Result<Value, CloudDriveError> {
    if reply.status == 401 || reply.status == 403 {
        return Err(CloudDriveError::Auth(format!(
            "Quark Drive Cookie expired or unauthorized during {context} (HTTP {}).",
            reply.status
        )));
    }
    let body = reply.json();
    let code = body["code"].as_i64().unwrap_or(0);
    if !reply.is_success() || (code != 0 && body["status"].as_i64() != Some(200)) {
        let msg = body["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("unexpected response");
        if code == 31001 || msg.to_lowercase().contains("login") || msg.contains("登录") {
            return Err(CloudDriveError::Auth(format!(
                "Quark Drive login session expired ({msg}); refresh your Cookie."
            )));
        }
        return Err(CloudDriveError::Upstream {
            status: Some(reply.status),
            message: format!("Quark Drive {context} failed (code={code}): {msg}"),
        });
    }
    Ok(body)
}

fn parse_quark_entries(body: &Value, parent_path: &str) -> Vec<CloudDriveEntry> {
    body["data"]["list"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let fid = row["fid"].as_str()?.trim().to_owned();
                    let name = row["file_name"].as_str()?.to_owned();
                    let is_folder = row["dir"].as_bool().unwrap_or(false)
                        || row["file_type"].as_i64() == Some(0);
                    let size_bytes = if is_folder {
                        None
                    } else {
                        row["size"].as_u64()
                    };
                    let modified_time = row["updated_at"]
                        .as_i64()
                        .or_else(|| row["l_updated_at"].as_i64())
                        .and_then(format_unix_ts);
                    Some(CloudDriveEntry {
                        id: fid,
                        path: join_remote_path(parent_path, &name),
                        name,
                        is_folder,
                        size_bytes,
                        mime_type: row["format_type"].as_str().map(ToOwned::to_owned),
                        modified_time,
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) async fn quark_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let rep = transport
        .send(quark_request(
            "GET",
            "https://drive-pc.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&fetch_subscribe=true&fetch_identity=true",
            &cookie,
        ))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Could not reach Quark Drive API: {e}"),
        })?;
    let body = quark_check_reply(&rep, "member")?;
    let data = &body["data"];
    let used = data["use_capacity"].as_u64();
    let total = data["total_capacity"].as_u64();
    let member_type = data["member_type"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("NORMAL"));

    let mut nickname: Option<String> = None;
    if let Ok(acc_rep) = transport
        .send(quark_request(
            "GET",
            "https://pan.quark.cn/account/info?fr=pc&platform=pc",
            &cookie,
        ))
        .await
    {
        if acc_rep.is_success() {
            let acc = acc_rep.json();
            nickname = acc["data"]["nickname"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    }
    let account_label = match (nickname, member_type) {
        (Some(n), Some(m)) => Some(format!("{n} · {m}")),
        (Some(n), None) => Some(n),
        (None, Some(m)) => Some(m.to_owned()),
        (None, None) => None,
    };

    Ok(CloudDriveQuota {
        account_label,
        used_bytes: used,
        total_bytes: total,
        drive_id: None,
        detail: Some("Quark Drive PC API connected".into()),
        http_status: Some(rep.status),
    })
}

async fn quark_list_fid(
    cookie: &str,
    transport: &dyn CloudHttpTransport,
    pdir_fid: &str,
    parent_path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let size = limit.clamp(1, 200).to_string();
    let mut url =
        Url::parse("https://drive-pc.quark.cn/1/clouddrive/file/sort").expect("fixed URL");
    url.query_pairs_mut().extend_pairs([
        ("pr", "ucpro"),
        ("fr", "pc"),
        ("pdir_fid", pdir_fid),
        ("_page", "1"),
        ("_size", size.as_str()),
        ("_fetch_total", "1"),
        ("_sort", "file_type:asc,updated_at:desc"),
    ]);
    let rep = transport
        .send(quark_request("GET", url.as_str(), cookie))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark Drive list failed: {e}"),
        })?;
    let body = quark_check_reply(&rep, "list")?;
    Ok(parse_quark_entries(&body, parent_path))
}

async fn quark_resolve_entry(
    cookie: &str,
    transport: &dyn CloudHttpTransport,
    raw_path: &str,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    if let Some(fid) = raw_path.trim().strip_prefix("id:") {
        let clean = fid.trim();
        if clean.is_empty() {
            return Err(CloudDriveError::InvalidInput("Invalid Quark fid.".into()));
        }
        return Ok(Some(CloudDriveEntry {
            id: clean.to_owned(),
            name: clean.to_owned(),
            path: raw_path.trim().to_owned(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let segments = split_remote_path(raw_path).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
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
    let mut cur_fid = "0".to_owned();
    let mut cur_path = "/".to_owned();
    let mut current: Option<CloudDriveEntry> = None;
    for (idx, seg) in segments.iter().enumerate() {
        let entries = quark_list_fid(cookie, transport, &cur_fid, &cur_path, 200).await?;
        let expect_dir = idx + 1 < segments.len();
        let found = entries
            .into_iter()
            .find(|e| e.name == *seg && (!expect_dir || e.is_folder));
        match found {
            Some(item) => {
                cur_fid = item.id.clone();
                cur_path = item.path.clone();
                current = Some(item);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

pub(super) async fn quark_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let (fid, display_path) = if let Some(explicit) = path.trim().strip_prefix("id:") {
        (explicit.trim().to_owned(), "/".to_owned())
    } else {
        let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
        let folder = quark_resolve_entry(&cookie, transport, &norm)
            .await?
            .ok_or_else(|| {
                CloudDriveError::NotFound(format!("Quark folder '{norm}' not found."))
            })?;
        if !folder.is_folder {
            return Err(CloudDriveError::InvalidInput(format!(
                "'{norm}' in Quark Drive is a file, not a folder."
            )));
        }
        (folder.id, norm)
    };
    quark_list_fid(&cookie, transport, &fid, &display_path, limit).await
}

pub(super) async fn quark_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let size = limit.clamp(1, 200).to_string();
    let mut url =
        Url::parse("https://drive-pc.quark.cn/1/clouddrive/file/search").expect("fixed URL");
    url.query_pairs_mut().extend_pairs([
        ("pr", "ucpro"),
        ("fr", "pc"),
        ("q", query),
        ("_page", "1"),
        ("_size", size.as_str()),
        ("_sort", "file_type:asc,updated_at:desc"),
    ]);
    let rep = transport
        .send(quark_request("GET", url.as_str(), &cookie))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark Drive search failed: {e}"),
        })?;
    let body = quark_check_reply(&rep, "search")?;
    Ok(parse_quark_entries(&body, "/"))
}

pub(super) async fn quark_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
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
        quark_resolve_entry(&cookie, transport, path)
            .await?
            .ok_or_else(|| CloudDriveError::NotFound(format!("Quark file '{path}' not found.")))?
    };
    if entry.is_folder {
        return Err(CloudDriveError::InvalidInput(
            "Target in Quark Drive is a folder.".into(),
        ));
    }
    let dl_meta_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/download?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({ "fids": [entry.id] })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark download link request failed: {e}"),
        })?;
    let dl_meta = quark_check_reply(&dl_meta_rep, "download")?;
    let download_url = dl_meta["data"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|row| row["download_url"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("Quark Drive returned no download_url.".into()))?;
    let validated_dl = validate_upstream_transfer_url(
        download_url,
        QUARK_ALLOWED_DOWNLOAD_HOSTS,
        "Quark Drive download",
    )?;
    let send_cookie = validated_dl
        .host_str()
        .is_some_and(|h| QUARK_COOKIE_HOSTS.iter().any(|s| host_matches_suffix(h, s)));
    let dl_req = if send_cookie {
        quark_request("GET", validated_dl.as_str(), &cookie)
    } else {
        HttpRequest::get(validated_dl.as_str()).with_header("user-agent", QUARK_UA)
    };
    let bytes_rep = transport
        .send(dl_req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark file download failed: {e}"),
        })?;
    if !bytes_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(bytes_rep.status),
            message: format!("Quark file download returned HTTP {}.", bytes_rep.status),
        });
    }
    Ok(format_read_result(entry, &bytes_rep.body, max_bytes))
}

async fn quark_ensure_folders(
    cookie: &str,
    transport: &dyn CloudHttpTransport,
    segments: &[String],
) -> Result<String, CloudDriveError> {
    let mut cur_fid = "0".to_owned();
    let mut cur_path = "/".to_owned();
    for seg in segments {
        let entries = quark_list_fid(cookie, transport, &cur_fid, &cur_path, 200).await?;
        if let Some(existing) = entries.into_iter().find(|e| e.is_folder && e.name == *seg) {
            cur_fid = existing.id;
            cur_path = existing.path;
            continue;
        }
        let rep = transport
            .send(
                quark_request(
                    "POST",
                    "https://drive-pc.quark.cn/1/clouddrive/file?pr=ucpro&fr=pc",
                    cookie,
                )
                .with_json(&json!({
                    "pdir_fid": cur_fid,
                    "file_name": seg,
                    "dir_path": "",
                    "dir_init_lock": false,
                })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Quark mkdir failed: {e}"),
            })?;
        let body = quark_check_reply(&rep, "mkdir")?;
        cur_fid = body["data"]["fid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CloudDriveError::Upstream {
                status: None,
                message: "Quark mkdir returned no fid.".into(),
            })?
            .to_owned();
        cur_path = join_remote_path(&cur_path, seg);
    }
    Ok(cur_fid)
}

pub(super) async fn quark_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path to create.".into(),
        ));
    }
    let fid = quark_ensure_folders(&cookie, transport, &segments).await?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: Some(fid),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

pub(super) async fn quark_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((file_name, dir_segs)) = segments.split_last() else {
        return Err(CloudDriveError::InvalidInput(
            "Specify a file path to write.".into(),
        ));
    };
    let parent_fid = quark_ensure_folders(&cookie, transport, dir_segs).await?;
    let now_ms = now_secs.saturating_mul(1000);

    // 1. Upload pre
    let pre_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/pre?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "ccp_hash_update": true,
                "dir_name": "",
                "file_name": file_name,
                "format_type": "text/plain",
                "l_created_at": now_ms,
                "l_updated_at": now_ms,
                "pdir_fid": parent_fid,
                "size": content.len(),
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/pre failed: {e}"),
        })?;
    let pre_json = quark_check_reply(&pre_rep, "upload/pre")?;
    let task_id = pre_json["data"]["task_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Quark upload/pre did not return task_id.".into(),
        })?;

    // 2. Hash check (supports instant rapid upload)
    let md5 = md5_hex(content);
    let sha1 = sha1_hex(content);
    let hash_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/update/hash?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "md5": md5,
                "sha1": sha1,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark update/hash failed: {e}"),
        })?;
    let hash_json = quark_check_reply(&hash_rep, "update/hash")?;
    if hash_json["data"]["finish"].as_bool() == Some(true) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: hash_json["data"]["fid"].as_str().map(ToOwned::to_owned),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }

    // 3. Direct upload auth + OSS PUT + OSS CompleteMultipartUpload + Quark finish
    let obj_key = pre_json["data"]["obj_key"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches('/');
    let bucket = pre_json["data"]["bucket"].as_str().unwrap_or("").trim();
    let upload_url_host = pre_json["data"]["upload_url"]
        .as_str()
        .unwrap_or("")
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let upload_id = pre_json["data"]["upload_id"].as_str().unwrap_or("").trim();
    let auth_info = pre_json["data"]["auth_info"].as_str().unwrap_or("");
    let valid_bucket = !bucket.is_empty()
        && bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let valid_key =
        !obj_key.is_empty() && !obj_key.contains("..") && !obj_key.contains(['?', '#', '\r', '\n']);
    let valid_upload_id =
        !upload_id.is_empty() && !upload_id.contains(['/', '?', '#', '&', '\r', '\n']);
    if !valid_bucket || !valid_key || upload_url_host.is_empty() || !valid_upload_id {
        return Err(CloudDriveError::Upstream {
            status: None,
            message: "Quark upload/pre returned incomplete or invalid OSS upload coordinates."
                .into(),
        });
    }
    let put_url_raw =
        format!("https://{bucket}.{upload_url_host}/{obj_key}?partNumber=1&uploadId={upload_id}");
    let put_url =
        validate_upstream_transfer_url(&put_url_raw, QUARK_ALLOWED_OSS_HOSTS, "Quark OSS upload")?;
    let oss_date = format_http_date_rfc1123(now_secs);
    let auth_meta = format!(
        "PUT\n\napplication/octet-stream\n{oss_date}\nx-oss-date:{oss_date}\nx-oss-user-agent:{QUARK_OSS_UA}\n/{bucket}/{obj_key}?partNumber=1&uploadId={upload_id}"
    );
    let auth_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/auth?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "auth_info": auth_info,
                "auth_meta": auth_meta,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/auth failed: {e}"),
        })?;
    let auth_json = quark_check_reply(&auth_rep, "upload/auth")?;
    let auth_key = auth_json["data"]["auth_key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Quark upload/auth did not return auth_key.".into(),
        })?;
    let put_rep = transport
        .send(HttpRequest {
            method: "PUT".into(),
            url: put_url.as_str().to_owned(),
            headers: vec![
                ("authorization".into(), auth_key.to_owned()),
                ("content-type".into(), "application/octet-stream".into()),
                ("x-oss-date".into(), oss_date.clone()),
                ("x-oss-user-agent".into(), QUARK_OSS_UA.into()),
            ],
            body: content.to_vec(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark OSS part upload failed: {e}"),
        })?;
    if !put_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(put_rep.status),
            message: format!("Quark OSS part upload returned HTTP {}.", put_rep.status),
        });
    }

    // Complete OSS multipart upload before notifying Quark's finish endpoint.
    let raw_etag = put_rep
        .header("etag")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("\"{}\"", md5.to_ascii_uppercase()));
    let etag_quoted = if raw_etag.starts_with('"') && raw_etag.ends_with('"') {
        raw_etag
    } else {
        format!("\"{raw_etag}\"")
    };
    let complete_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag_quoted}</ETag></Part></CompleteMultipartUpload>"
    );
    let complete_md5 = md5_base64(complete_xml.as_bytes());
    let callback_b64 = pre_json["data"]["callback"]
        .as_object()
        .and_then(|cb| serde_json::to_vec(cb).ok())
        .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
    let complete_auth_meta = if let Some(ref cb) = callback_b64 {
        format!(
            "POST\n{complete_md5}\napplication/xml\n{oss_date}\nx-oss-callback:{cb}\nx-oss-date:{oss_date}\nx-oss-user-agent:{QUARK_OSS_UA}\n/{bucket}/{obj_key}?uploadId={upload_id}"
        )
    } else {
        format!(
            "POST\n{complete_md5}\napplication/xml\n{oss_date}\nx-oss-date:{oss_date}\nx-oss-user-agent:{QUARK_OSS_UA}\n/{bucket}/{obj_key}?uploadId={upload_id}"
        )
    };
    let comp_auth_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/auth?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "auth_info": auth_info,
                "auth_meta": complete_auth_meta,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/auth (complete) failed: {e}"),
        })?;
    let comp_auth_json = quark_check_reply(&comp_auth_rep, "upload/auth (complete)")?;
    let comp_auth_key = comp_auth_json["data"]["auth_key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Quark upload/auth (complete) did not return auth_key.".into(),
        })?;
    let complete_url_raw =
        format!("https://{bucket}.{upload_url_host}/{obj_key}?uploadId={upload_id}");
    let complete_url = validate_upstream_transfer_url(
        &complete_url_raw,
        QUARK_ALLOWED_OSS_HOSTS,
        "Quark OSS complete",
    )?;
    let mut comp_headers = vec![
        ("authorization".into(), comp_auth_key.to_owned()),
        ("content-md5".into(), complete_md5),
        ("content-type".into(), "application/xml".into()),
        ("x-oss-date".into(), oss_date),
        ("x-oss-user-agent".into(), QUARK_OSS_UA.into()),
    ];
    if let Some(cb) = callback_b64 {
        comp_headers.push(("x-oss-callback".into(), cb));
    }
    let comp_rep = transport
        .send(HttpRequest {
            method: "POST".into(),
            url: complete_url.as_str().to_owned(),
            headers: comp_headers,
            body: complete_xml.into_bytes(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark OSS multipart complete failed: {e}"),
        })?;
    if !comp_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(comp_rep.status),
            message: format!(
                "Quark OSS multipart complete returned HTTP {}.",
                comp_rep.status
            ),
        });
    }

    let fin_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/finish?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "obj_key": obj_key,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/finish failed: {e}"),
        })?;
    let fin_json = quark_check_reply(&fin_rep, "upload/finish")?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: fin_json["data"]["fid"].as_str().map(ToOwned::to_owned),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}
