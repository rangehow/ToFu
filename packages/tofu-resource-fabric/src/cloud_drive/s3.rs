use super::helpers::*;
use super::types::*;
use serde_json::Value;
use url::Url;

// ═══════════════════════════════════════════════════════════════════════════
// 7. S3-Compatible Object Storage (SigV4: Aliyun OSS / Tencent COS / R2 / S3 / MinIO)
// ═══════════════════════════════════════════════════════════════════════════

struct S3Endpoint {
    base_url: Url,
    base_prefix: String,
    region: String,
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
}

fn infer_s3_region(host: &str) -> String {
    let h = host.to_ascii_lowercase();
    if h.contains("r2.cloudflarestorage.com") {
        return "auto".into();
    }
    for part in h.split('.') {
        if let Some(r) = part.strip_prefix("oss-") {
            return r.to_owned();
        }
        if let Some(r) = part.strip_prefix("cos.") {
            return r.to_owned();
        }
        if part.starts_with("cn-")
            || part.starts_with("ap-")
            || part.starts_with("us-")
            || part.starts_with("eu-")
        {
            return part.to_owned();
        }
    }
    "us-east-1".into()
}

fn parse_s3_endpoint(config: &CloudDriveConfig) -> Result<S3Endpoint, CloudDriveError> {
    let raw_ep = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CloudDriveError::InvalidInput(
                "S3/OSS/COS/R2 HTTPS endpoint is required (e.g. https://bucket.oss-cn-hangzhou.aliyuncs.com)."
                    .into(),
            )
        })?;
    let parsed = Url::parse(raw_ep)
        .map_err(|_| CloudDriveError::InvalidInput("Invalid S3/OSS endpoint URL.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CloudDriveError::InvalidInput(
            "Native S3/OSS browsing requires an https:// or http:// bucket endpoint URL.".into(),
        ));
    }
    let raw_secret = clean_secret_str(config.secret.as_deref()).ok_or_else(|| {
        CloudDriveError::Auth(
            "S3/OSS credentials required in format AccessKeyId:SecretAccessKey.".into(),
        )
    })?;
    let (access_key, secret_key, session_token) =
        if let Ok(val) = serde_json::from_str::<Value>(&raw_secret) {
            let ak = val["access_key"]
                .as_str()
                .or_else(|| val["access_key_id"].as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            let sk = val["secret_key"]
                .as_str()
                .or_else(|| val["secret_access_key"].as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            let st = val["session_token"].as_str().map(ToOwned::to_owned);
            (ak, sk, st)
        } else if let Some((ak, sk)) = raw_secret.split_once(':') {
            (ak.trim().to_owned(), sk.trim().to_owned(), None)
        } else {
            return Err(CloudDriveError::Auth(
                "S3/OSS credential must be formatted as AccessKeyId:SecretAccessKey.".into(),
            ));
        };
    if access_key.is_empty() || secret_key.is_empty() {
        return Err(CloudDriveError::Auth(
            "Both AccessKeyId and SecretAccessKey are required.".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or("");
    let region = config
        .region
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| infer_s3_region(host));
    let mut base_url = parsed.clone();
    base_url.set_query(None);
    base_url.set_fragment(None);
    let base_prefix = parsed.path().trim_matches('/').to_owned();
    Ok(S3Endpoint {
        base_url,
        base_prefix,
        region,
        access_key,
        secret_key,
        session_token,
    })
}

pub fn sign_s3_request(
    method: &str,
    url: &Url,
    region: &str,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    body: &[u8],
    now_secs: i64,
) -> HttpRequest {
    let (date_stamp, amz_date) = sigv4_timestamps(now_secs);
    let payload_hash = sha256_hex(body);
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or("")),
        None => url.host_str().unwrap_or("").to_owned(),
    };
    let canonical_uri = if url.path().is_empty() {
        "/".to_owned()
    } else {
        url.path().to_owned()
    };
    let mut qpairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (percent_encode_uri(&k, true), percent_encode_uri(&v, true)))
        .collect();
    qpairs.sort();
    let canonical_qs = qpairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let mut hdrs = vec![
        ("host".to_owned(), host),
        ("x-amz-content-sha256".to_owned(), payload_hash.clone()),
        ("x-amz-date".to_owned(), amz_date.clone()),
    ];
    if let Some(tok) = session_token {
        hdrs.push(("x-amz-security-token".to_owned(), tok.to_owned()));
    }
    hdrs.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers = hdrs
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect::<String>();
    let signed_headers = hdrs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_qs}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(
        format!("AWS4{secret_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let auth_header = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    let mut out_headers = vec![
        ("authorization".into(), auth_header),
        ("x-amz-content-sha256".into(), payload_hash),
        ("x-amz-date".into(), amz_date),
    ];
    if let Some(tok) = session_token {
        out_headers.push(("x-amz-security-token".into(), tok.to_owned()));
    }
    HttpRequest {
        method: method.into(),
        url: url.as_str().to_owned(),
        headers: out_headers,
        body: body.to_vec(),
    }
}

pub fn parse_s3_list_objects_v2(xml: &str, dir_prefix: &str) -> Vec<CloudDriveEntry> {
    let mut entries = Vec::new();
    for cp in xml_tag_blocks(xml, "CommonPrefixes") {
        let Some(prefix) = xml_tag_text(cp, "Prefix") else {
            continue;
        };
        let rel = prefix.strip_prefix(dir_prefix).unwrap_or(&prefix);
        let name = rel.trim_end_matches('/').to_owned();
        if name.is_empty() {
            continue;
        }
        let item_path = format!("/{}", prefix.trim_matches('/'));
        entries.push(CloudDriveEntry {
            id: prefix,
            name,
            path: item_path,
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        });
    }
    for obj in xml_tag_blocks(xml, "Contents") {
        let Some(key) = xml_tag_text(obj, "Key") else {
            continue;
        };
        if key == dir_prefix || key.ends_with('/') {
            continue;
        }
        let rel = key.strip_prefix(dir_prefix).unwrap_or(&key);
        let name = rel.rsplit('/').next().unwrap_or(rel).to_owned();
        if name.is_empty() {
            continue;
        }
        let size = xml_tag_text(obj, "Size").and_then(|s| s.parse().ok());
        let modified = xml_tag_text(obj, "LastModified");
        entries.push(CloudDriveEntry {
            id: key.clone(),
            name,
            path: format!("/{}", key.trim_start_matches('/')),
            is_folder: false,
            size_bytes: size,
            mime_type: None,
            modified_time: modified,
            web_view_link: None,
        });
    }
    entries
}

fn s3_bucket_root_url(ep: &S3Endpoint) -> (Url, String) {
    // If host looks like virtual-hosted bucket (e.g. bucket.oss-cn-hangzhou.aliyuncs.com),
    // path segments are object key prefix. Otherwise (e.g. minio:9000/bucket/prefix), first segment is bucket.
    let host = ep.base_url.host_str().unwrap_or("");
    let is_path_style = host == "localhost"
        || host == "127.0.0.1"
        || host.parse::<std::net::IpAddr>().is_ok()
        || host.contains("r2.cloudflarestorage.com");
    let mut root = ep.base_url.clone();
    if is_path_style {
        let mut segs = ep.base_prefix.splitn(2, '/');
        let bucket = segs.next().unwrap_or("");
        let rest = segs.next().unwrap_or("").trim_matches('/').to_owned();
        root.set_path(&format!("/{bucket}"));
        (root, rest)
    } else {
        root.set_path("/");
        (root, ep.base_prefix.clone())
    }
}

pub(super) async fn s3_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    now_secs: i64,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let (mut url, prefix) = s3_bucket_root_url(&ep);
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([("list-type", "2"), ("max-keys", "1")]);
        if !prefix.is_empty() {
            qp.append_pair("prefix", &format!("{prefix}/"));
        }
    }
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "S3/OSS credentials rejected (HTTP 403). Check AccessKeyId:SecretAccessKey and region."
                .into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS ListObjectsV2 returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveQuota {
        account_label: Some(ep.region),
        used_bytes: None,
        total_bytes: None,
        drive_id: None,
        detail: Some(format!("S3/OSS SigV4 verified (HTTP {})", rep.status)),
        http_status: Some(rep.status),
    })
}

fn strip_s3_base_prefix(entries: Vec<CloudDriveEntry>, base_prefix: &str) -> Vec<CloudDriveEntry> {
    let bp = base_prefix.trim_matches('/');
    if bp.is_empty() {
        return entries;
    }
    let bp_slash = format!("/{bp}");
    entries
        .into_iter()
        .map(|mut e| {
            if e.path == bp_slash {
                e.path = "/".into();
            } else if let Some(rest) = e.path.strip_prefix(&bp_slash) {
                if rest.starts_with('/') {
                    e.path = rest.to_owned();
                }
            }
            e
        })
        .collect()
}

pub(super) async fn s3_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let (mut url, base_prefix) = s3_bucket_root_url(&ep);
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let sub = norm.trim_matches('/');
    let full_prefix = match (base_prefix.is_empty(), sub.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{base_prefix}/"),
        (true, false) => format!("{sub}/"),
        (false, false) => format!("{base_prefix}/{sub}/"),
    };
    let lim_s = limit.clamp(1, 200).to_string();
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([
            ("list-type", "2"),
            ("delimiter", "/"),
            ("max-keys", lim_s.as_str()),
        ]);
        if !full_prefix.is_empty() {
            qp.append_pair("prefix", &full_prefix);
        }
    }
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS list failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS list returned HTTP {}.", rep.status),
        });
    }
    Ok(strip_s3_base_prefix(
        parse_s3_list_objects_v2(&rep.text_lossy(), &full_prefix),
        &base_prefix,
    ))
}

pub(super) async fn s3_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let (mut url, base_prefix) = s3_bucket_root_url(&ep);
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([("list-type", "2"), ("max-keys", "500")]);
        if !base_prefix.is_empty() {
            qp.append_pair("prefix", &format!("{base_prefix}/"));
        }
    }
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS search returned HTTP {}.", rep.status),
        });
    }
    let needle = query.to_lowercase();
    Ok(strip_s3_base_prefix(
        parse_s3_list_objects_v2(&rep.text_lossy(), ""),
        &base_prefix,
    )
    .into_iter()
    .filter(|e| e.path.to_lowercase().contains(&needle))
    .take(limit)
    .collect())
}

fn s3_object_url(ep: &S3Endpoint, path: &str, folder_marker: bool) -> Result<Url, CloudDriveError> {
    let (mut root, base_prefix) = s3_bucket_root_url(ep);
    let segs = split_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut full = root.path().trim_end_matches('/').to_owned();
    if !base_prefix.is_empty() {
        for p in base_prefix.split('/') {
            full.push('/');
            full.push_str(&percent_encode_uri(p, true));
        }
    }
    for s in &segs {
        full.push('/');
        full.push_str(&percent_encode_uri(s, true));
    }
    if folder_marker && !full.ends_with('/') {
        full.push('/');
    }
    root.set_path(&full);
    Ok(root)
}

pub(super) async fn s3_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
    now_secs: i64,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = s3_object_url(&ep, &norm, false)?;
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS GetObject failed: {e}"),
        })?;
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "S3/OSS object '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS GetObject returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.trim_start_matches('/').to_owned(),
        name: norm.rsplit('/').next().unwrap_or("object").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: rep.header("content-type").map(ToOwned::to_owned),
        modified_time: rep.header("last-modified").map(ToOwned::to_owned),
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

pub(super) async fn s3_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = s3_object_url(&ep, &norm, false)?;
    let req = sign_s3_request(
        "PUT",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        content,
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS PutObject failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS PutObject returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm.trim_start_matches('/').to_owned()),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

pub(super) async fn s3_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = s3_object_url(&ep, &norm, true)?;
    let req = sign_s3_request(
        "PUT",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS mkdir failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS mkdir returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(format!("{}/", norm.trim_start_matches('/'))),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}
