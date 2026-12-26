use super::helpers::*;
use super::types::*;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::Value;
use url::Url;

// ═══════════════════════════════════════════════════════════════════════════
// 6. Native WebDAV (`webdav` / Nutstore 坚果云 / Nextcloud / NAS)
// ═══════════════════════════════════════════════════════════════════════════

fn webdav_base_url(config: &CloudDriveConfig) -> Result<Url, CloudDriveError> {
    let raw = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::InvalidInput("WebDAV endpoint URL is required.".into()))?;
    let http_url = if let Some(r) = raw
        .strip_prefix("webdavs://")
        .or_else(|| raw.strip_prefix("davs://"))
    {
        format!("https://{r}")
    } else if let Some(r) = raw
        .strip_prefix("webdav://")
        .or_else(|| raw.strip_prefix("dav://"))
    {
        format!("http://{r}")
    } else if let Some(r) = raw.strip_prefix("nutstore://") {
        format!(
            "https://dav.jianguoyun.com/dav/{}",
            r.trim_start_matches('/')
        )
    } else {
        raw.to_owned()
    };
    let mut url = Url::parse(&http_url)
        .map_err(|_| CloudDriveError::InvalidInput("Invalid WebDAV endpoint URL.".into()))?;
    if !url.path().ends_with('/') {
        let p = format!("{}/", url.path());
        url.set_path(&p);
    }
    Ok(url)
}

fn webdav_auth_header(secret: Option<&str>) -> Option<String> {
    let raw = clean_secret_str(secret)?;
    if raw.starts_with("Bearer ") || raw.starts_with("Basic ") {
        return Some(raw);
    }
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let (Some(u), Some(p)) = (val["username"].as_str(), val["password"].as_str()) {
            return Some(format!("Basic {}", BASE64_STD.encode(format!("{u}:{p}"))));
        }
        if let Some(tok) = val["token"].as_str() {
            return Some(format!("Bearer {tok}"));
        }
    }
    if raw.contains(':') {
        Some(format!("Basic {}", BASE64_STD.encode(raw)))
    } else {
        Some(format!("Bearer {raw}"))
    }
}

fn webdav_target_url(
    base: &Url,
    remote_path: &str,
    trailing_slash: bool,
) -> Result<Url, CloudDriveError> {
    let segs = split_remote_path(remote_path).map_err(CloudDriveError::InvalidInput)?;
    let mut url = base.clone();
    let mut full_path = base.path().trim_end_matches('/').to_owned();
    for seg in &segs {
        full_path.push('/');
        full_path.push_str(&percent_encode_uri(seg, true));
    }
    if trailing_slash && !full_path.ends_with('/') {
        full_path.push('/');
    }
    if full_path.is_empty() {
        full_path.push('/');
    }
    url.set_path(&full_path);
    Ok(url)
}

pub fn parse_webdav_multistatus(
    xml: &str,
    base: &Url,
    requested_dir: &str,
) -> (Vec<CloudDriveEntry>, Option<u64>, Option<u64>) {
    let base_path = base.path().trim_end_matches('/');
    let req_norm = normalize_remote_path(requested_dir).unwrap_or_else(|_| "/".into());
    let mut entries = Vec::new();
    let mut quota_used: Option<u64> = None;
    let mut quota_avail: Option<u64> = None;

    for block in xml_tag_blocks(xml, "response") {
        if quota_used.is_none() {
            quota_used = xml_tag_text(block, "quota-used-bytes").and_then(|s| s.parse().ok());
        }
        if quota_avail.is_none() {
            quota_avail = xml_tag_text(block, "quota-available-bytes").and_then(|s| s.parse().ok());
        }
        let Some(href_raw) = xml_tag_text(block, "href") else {
            continue;
        };
        let href_path = Url::parse(&href_raw)
            .map(|u| u.path().to_owned())
            .unwrap_or_else(|_| href_raw.clone());
        let decoded = percent_decode_utf8(&href_path);
        let rel = if !base_path.is_empty() {
            if decoded == base_path {
                "/"
            } else if let Some(rest) = decoded.strip_prefix(base_path) {
                if rest.starts_with('/') {
                    rest
                } else {
                    decoded.as_str()
                }
            } else {
                decoded.as_str()
            }
        } else {
            decoded.as_str()
        };
        let rel_norm = normalize_remote_path(rel).unwrap_or_else(|_| "/".into());
        if rel_norm == req_norm {
            continue;
        }
        let is_folder = !xml_tag_blocks(block, "collection").is_empty() || href_raw.ends_with('/');
        let name = xml_tag_text(block, "displayname")
            .filter(|s| !s.is_empty() && !s.contains('/'))
            .unwrap_or_else(|| {
                rel_norm
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&rel_norm)
                    .to_owned()
            });
        let size_bytes = if is_folder {
            None
        } else {
            xml_tag_text(block, "getcontentlength").and_then(|s| s.parse().ok())
        };
        let modified_time = xml_tag_text(block, "getlastmodified");
        let mime_type = xml_tag_text(block, "getcontenttype");
        entries.push(CloudDriveEntry {
            id: rel_norm.clone(),
            name,
            path: rel_norm,
            is_folder,
            size_bytes,
            mime_type,
            modified_time,
            web_view_link: None,
        });
    }
    (entries, quota_used, quota_avail)
}

pub(super) async fn webdav_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>"#;
    let mut req = HttpRequest {
        method: "PROPFIND".into(),
        url: base.as_str().to_owned(),
        headers: vec![
            ("depth".into(), "0".into()),
            (
                "content-type".into(),
                "application/xml; charset=utf-8".into(),
            ),
        ],
        body: body.as_bytes().to_vec(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "WebDAV credentials rejected (HTTP 401/403). Check username:app_password.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV PROPFIND returned HTTP {}.", rep.status),
        });
    }
    let (_, used, avail) = parse_webdav_multistatus(&rep.text_lossy(), &base, "/");
    let total = match (used, avail) {
        (Some(u), Some(a)) => Some(u.saturating_add(a)),
        _ => None,
    };
    Ok(CloudDriveQuota {
        account_label: None,
        used_bytes: used,
        total_bytes: total,
        drive_id: None,
        detail: Some(format!("WebDAV PROPFIND OK (HTTP {})", rep.status)),
        http_status: Some(rep.status),
    })
}

pub(super) async fn webdav_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, true)?;
    let mut req = HttpRequest {
        method: "PROPFIND".into(),
        url: url.as_str().to_owned(),
        headers: vec![
            ("depth".into(), "1".into()),
            ("content-type".into(), "application/xml; charset=utf-8".into()),
        ],
        body: br#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:allprop/></d:propfind>"#.to_vec(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV list failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth("WebDAV authorization failed.".into()));
    }
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "WebDAV path '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV list returned HTTP {}.", rep.status),
        });
    }
    let (mut entries, _, _) = parse_webdav_multistatus(&rep.text_lossy(), &base, &norm);
    entries.truncate(limit);
    Ok(entries)
}

pub(super) async fn webdav_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, false)?;
    let mut req = HttpRequest::get(url.as_str());
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req = req.with_header("authorization", auth);
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV read failed: {e}"),
        })?;
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "WebDAV file '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV GET returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: rep.header("content-type").map(ToOwned::to_owned),
        modified_time: rep.header("last-modified").map(ToOwned::to_owned),
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

pub(super) async fn webdav_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, true)?;
    let mut req = HttpRequest {
        method: "MKCOL".into(),
        url: url.as_str().to_owned(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV MKCOL failed: {e}"),
        })?;
    if !rep.is_success() && rep.status != 405 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV MKCOL returned HTTP {}.", rep.status),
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

pub(super) async fn webdav_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, false)?;
    let mut req = HttpRequest {
        method: "PUT".into(),
        url: url.as_str().to_owned(),
        headers: vec![("content-type".into(), "application/octet-stream".into())],
        body: content.to_vec(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV PUT failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV PUT returned HTTP {}.", rep.status),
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
