use super::helpers::*;
use super::stat;
use super::types::*;
use super::QUARK_UA;
use serde_json::Value;
use url::Url;

const BAIDU_OPENAPI_UA: &str = "pan.baidu.com";
const BAIDU_ALLOWED_DOWNLOAD_HOSTS: &[&str] = &["baidu.com", "baidupcs.com"];

// ═══════════════════════════════════════════════════════════════════════════
// 1. Baidu Netdisk (百度网盘) — Official Open API & BDUSS Web Cookie
// ═══════════════════════════════════════════════════════════════════════════

enum BaiduAuth {
    AccessToken(String),
    Cookie(String),
}

fn parse_baidu_auth(secret: Option<&str>) -> Result<BaiduAuth, CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth(
            "Baidu Netdisk credential missing. Provide Open API access_token or BDUSS web cookie."
                .into(),
        )
    })?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(BaiduAuth::AccessToken(tok.to_owned()));
        }
        if let Some(ck) = val["cookie"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(BaiduAuth::Cookie(strip_cookie_prefix(ck)));
        }
    }
    let cleaned_cookie = strip_cookie_prefix(&raw);
    if cleaned_cookie.contains("BDUSS=") || cleaned_cookie.contains("STOKEN=") {
        return Ok(BaiduAuth::Cookie(cleaned_cookie));
    }
    Ok(BaiduAuth::AccessToken(strip_bearer_prefix(&raw)))
}

fn baidu_check_errno(body: &Value, context: &str) -> Result<(), CloudDriveError> {
    let errno = body["errno"].as_i64().unwrap_or(0);
    if errno == 0 {
        return Ok(());
    }
    match errno {
        -6 | 111 | 110 | 2 => Err(CloudDriveError::Auth(format!(
            "Baidu Netdisk authorization expired or invalid (errno={errno}) during {context}."
        ))),
        -9 | 31066 => Err(CloudDriveError::NotFound(format!(
            "Baidu Netdisk path not found (errno={errno})."
        ))),
        _ => Err(CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu Netdisk {context} returned errno={errno}."),
        }),
    }
}

fn parse_baidu_entries(body: &Value) -> Vec<CloudDriveEntry> {
    body["list"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let path = row["path"].as_str()?.to_owned();
                    let name = row["server_filename"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(&path).to_owned());
                    let fs_id = row["fs_id"]
                        .as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| row["fs_id"].as_str().map(ToOwned::to_owned))
                        .unwrap_or_else(|| path.clone());
                    let is_folder = row["isdir"].as_i64().unwrap_or(0) == 1
                        || row["isdir"].as_bool() == Some(true);
                    let size_bytes = if is_folder {
                        None
                    } else {
                        row["size"].as_u64()
                    };
                    let modified_time = row["server_mtime"].as_i64().and_then(format_unix_ts);
                    Some(CloudDriveEntry {
                        id: fs_id,
                        name,
                        path,
                        is_folder,
                        size_bytes,
                        mime_type: None,
                        modified_time,
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) async fn baidu_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let (quota_req, uinfo_req) = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut qurl = Url::parse("https://pan.baidu.com/api/quota").expect("fixed URL");
            qurl.query_pairs_mut().extend_pairs([
                ("access_token", token.as_str()),
                ("checkfree", "1"),
                ("checkexpire", "1"),
            ]);
            let mut uurl =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/nas").expect("fixed URL");
            uurl.query_pairs_mut()
                .extend_pairs([("method", "uinfo"), ("access_token", token.as_str())]);
            (
                HttpRequest::get(qurl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA),
                Some(HttpRequest::get(uurl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA)),
            )
        }
        BaiduAuth::Cookie(cookie) => (
            HttpRequest::get("https://pan.baidu.com/api/quota?checkfree=1&checkexpire=1")
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA),
            None,
        ),
    };

    let reply = transport
        .send(quota_req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Could not reach Baidu Netdisk API: {e}"),
        })?;
    if reply.status == 401 || reply.status == 403 {
        return Err(CloudDriveError::Auth(
            "Baidu Netdisk rejected credentials (HTTP 401/403).".into(),
        ));
    }
    let body = reply.json();
    baidu_check_errno(&body, "quota")?;

    let mut account_label = None;
    if let Some(ureq) = uinfo_req {
        if let Ok(urep) = transport.send(ureq).await {
            if urep.is_success() {
                let ujson = urep.json();
                if ujson["errno"].as_i64().unwrap_or(0) == 0 {
                    let name = ujson["baidu_name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| ujson["netdisk_name"].as_str().filter(|s| !s.is_empty()));
                    let vip = match ujson["vip_type"].as_i64() {
                        Some(2) => Some("SVIP"),
                        Some(1) => Some("VIP"),
                        _ => None,
                    };
                    account_label = match (name, vip) {
                        (Some(n), Some(v)) => Some(format!("{n} · {v}")),
                        (Some(n), None) => Some(n.to_owned()),
                        _ => None,
                    };
                }
            }
        }
    }

    Ok(CloudDriveQuota {
        account_label,
        used_bytes: body["used"].as_u64(),
        total_bytes: body["total"].as_u64(),
        drive_id: None,
        detail: Some(match auth {
            BaiduAuth::AccessToken(_) => "Baidu Netdisk Open API connected".into(),
            BaiduAuth::Cookie(_) => "Baidu Netdisk Web Cookie connected".into(),
        }),
        http_status: Some(reply.status),
    })
}

pub(super) async fn baidu_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let dir = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let lim = limit.to_string();
    let req = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut url =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("method", "list"),
                ("access_token", token.as_str()),
                ("dir", dir.as_str()),
                ("order", "name"),
                ("start", "0"),
                ("limit", lim.as_str()),
            ]);
            HttpRequest::get(url.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA)
        }
        BaiduAuth::Cookie(cookie) => {
            let mut url = Url::parse("https://pan.baidu.com/api/list").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("dir", dir.as_str()),
                ("order", "name"),
                ("page", "1"),
                ("num", lim.as_str()),
                ("web", "1"),
                ("app_id", "250528"),
            ]);
            HttpRequest::get(url.as_str())
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA)
        }
    };
    let reply = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu Netdisk list failed: {e}"),
        })?;
    let body = reply.json();
    baidu_check_errno(&body, "list")?;
    Ok(parse_baidu_entries(&body))
}

pub(super) async fn baidu_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let lim = limit.to_string();
    let req = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut url =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("method", "search"),
                ("access_token", token.as_str()),
                ("key", query),
                ("dir", "/"),
                ("recursion", "1"),
                ("page", "1"),
                ("num", lim.as_str()),
            ]);
            HttpRequest::get(url.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA)
        }
        BaiduAuth::Cookie(cookie) => {
            let mut url = Url::parse("https://pan.baidu.com/api/search").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("key", query),
                ("dir", "/"),
                ("recursion", "1"),
                ("page", "1"),
                ("num", lim.as_str()),
                ("web", "1"),
                ("app_id", "250528"),
            ]);
            HttpRequest::get(url.as_str())
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA)
        }
    };
    let reply = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu Netdisk search failed: {e}"),
        })?;
    let body = reply.json();
    baidu_check_errno(&body, "search")?;
    Ok(parse_baidu_entries(&body))
}

pub(super) async fn baidu_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let explicit_fid = file_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| path.trim().strip_prefix("id:"))
        .map(ToOwned::to_owned);

    let entry = if let Some(fid) = explicit_fid.clone() {
        CloudDriveEntry {
            id: fid,
            name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
            path: norm.clone(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }
    } else {
        stat(config, transport, &norm, 0).await?.ok_or_else(|| {
            CloudDriveError::NotFound(format!("Baidu Netdisk file '{norm}' not found."))
        })?
    };
    if entry.is_folder {
        return Err(CloudDriveError::InvalidInput(format!(
            "'{norm}' is a folder in Baidu Netdisk."
        )));
    }

    let dl_reply = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut murl =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/multimedia").expect("fixed URL");
            let fsids = format!("[{}]", entry.id);
            murl.query_pairs_mut().extend_pairs([
                ("method", "filemetas"),
                ("access_token", token.as_str()),
                ("fsids", fsids.as_str()),
                ("dlink", "1"),
            ]);
            let meta_rep = transport
                .send(HttpRequest::get(murl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA))
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("Baidu filemetas failed: {e}"),
                })?;
            let meta_json = meta_rep.json();
            baidu_check_errno(&meta_json, "filemetas")?;
            let dlink = meta_json["list"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|item| item["dlink"].as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CloudDriveError::NotFound("Baidu Netdisk returned no download link.".into())
                })?;
            let mut durl = validate_upstream_transfer_url(
                dlink,
                BAIDU_ALLOWED_DOWNLOAD_HOSTS,
                "Baidu Netdisk download",
            )?;
            durl.query_pairs_mut().append_pair("access_token", token);
            transport
                .send(HttpRequest::get(durl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA))
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("Baidu download failed: {e}"),
                })?
        }
        BaiduAuth::Cookie(cookie) => {
            let mut durl =
                Url::parse("https://d.pcs.baidu.com/rest/2.0/pcs/file").expect("fixed URL");
            durl.query_pairs_mut().extend_pairs([
                ("method", "download"),
                ("path", entry.path.as_str()),
                ("app_id", "250528"),
            ]);
            transport
                .send(
                    HttpRequest::get(durl.as_str())
                        .with_header("cookie", cookie.clone())
                        .with_header("user-agent", BAIDU_OPENAPI_UA),
                )
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("Baidu Cookie download failed: {e}"),
                })?
        }
    };
    if !dl_reply.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(dl_reply.status),
            message: format!("Baidu Netdisk download returned HTTP {}.", dl_reply.status),
        });
    }
    Ok(format_read_result(entry, &dl_reply.body, max_bytes))
}

pub(super) async fn baidu_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if norm == "/" {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path to create.".into(),
        ));
    }
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("path", norm.as_str()),
            ("size", "0"),
            ("isdir", "1"),
            ("rtype", "1"),
        ])
        .finish();
    let req = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut url =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
            url.query_pairs_mut()
                .extend_pairs([("method", "create"), ("access_token", token.as_str())]);
            HttpRequest::post(url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_form(form)
        }
        BaiduAuth::Cookie(cookie) => {
            HttpRequest::post("https://pan.baidu.com/api/create?a=commit&app_id=250528")
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA)
                .with_form(form)
        }
    };
    let reply = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu mkdir failed: {e}"),
        })?;
    let body = reply.json();
    baidu_check_errno(&body, "mkdir")?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: body["fs_id"].as_u64().map(|n| n.to_string()),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

pub(super) async fn baidu_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if norm == "/" {
        return Err(CloudDriveError::InvalidInput(
            "Specify a file path to write.".into(),
        ));
    }
    let BaiduAuth::AccessToken(token) = auth else {
        return Err(CloudDriveError::Unsupported(
            "Writing files to Baidu Netdisk requires an Open API access_token (Cookie mode supports browsing, search, reading, and mkdir)."
                .into(),
        ));
    };
    let md5 = md5_hex(content);
    let block_list = format!("[\"{md5}\"]");
    let size_str = content.len().to_string();

    // 1. Precreate
    let mut pre_url = Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
    pre_url
        .query_pairs_mut()
        .extend_pairs([("method", "precreate"), ("access_token", token.as_str())]);
    let pre_form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("path", norm.as_str()),
            ("size", size_str.as_str()),
            ("isdir", "0"),
            ("autoinit", "1"),
            ("rtype", "3"),
            ("block_list", block_list.as_str()),
        ])
        .finish();
    let pre_rep = transport
        .send(
            HttpRequest::post(pre_url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_form(pre_form),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu precreate failed: {e}"),
        })?;
    let pre_json = pre_rep.json();
    baidu_check_errno(&pre_json, "precreate")?;
    if pre_json["return_type"].as_i64() == Some(2) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: pre_json["info"]["fs_id"].as_u64().map(|n| n.to_string()),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }
    let upload_id = pre_json["uploadid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Baidu precreate did not return an uploadid.".into(),
        })?;

    // 2. Superfile2 slice upload
    let mut up_url =
        Url::parse("https://d.pcs.baidu.com/rest/2.0/pcs/superfile2").expect("fixed URL");
    up_url.query_pairs_mut().extend_pairs([
        ("method", "upload"),
        ("access_token", token.as_str()),
        ("type", "tmpfile"),
        ("path", norm.as_str()),
        ("uploadid", upload_id),
        ("partseq", "0"),
    ]);
    let boundary = "tofu_baidu_upload_88f12c9a";
    let mut multipart = Vec::with_capacity(content.len() + 256);
    multipart.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    multipart.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n",
    );
    multipart.extend_from_slice(content);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let up_rep = transport
        .send(
            HttpRequest::post(up_url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_body(
                    format!("multipart/form-data; boundary={boundary}"),
                    multipart,
                ),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu slice upload failed: {e}"),
        })?;
    if !up_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(up_rep.status),
            message: format!("Baidu slice upload returned HTTP {}.", up_rep.status),
        });
    }

    // 3. Commit create
    let mut commit_url = Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
    commit_url
        .query_pairs_mut()
        .extend_pairs([("method", "create"), ("access_token", token.as_str())]);
    let commit_form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("path", norm.as_str()),
            ("size", size_str.as_str()),
            ("isdir", "0"),
            ("rtype", "3"),
            ("uploadid", upload_id),
            ("block_list", block_list.as_str()),
        ])
        .finish();
    let commit_rep = transport
        .send(
            HttpRequest::post(commit_url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_form(commit_form),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu create commit failed: {e}"),
        })?;
    let commit_json = commit_rep.json();
    baidu_check_errno(&commit_json, "create")?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: commit_json["fs_id"].as_u64().map(|n| n.to_string()),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}
