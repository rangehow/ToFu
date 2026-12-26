//! Retained paper build viewers, byte-range artifact serving, leases, location, and layout handlers.

use super::*;

fn paper_build_cache_entry_exists(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
) -> bool {
    let cache_root = routes.data_dir().join("cache").join("paper-builds");
    if !cache_root.exists() {
        return false;
    }
    cache_root
        .join("builds")
        .join(owner_id.to_string())
        .join(document_id)
        .join(build_id)
        .exists()
        || cache_root
            .join(owner_id.to_string())
            .join(document_id)
            .join(build_id)
            .exists()
}

pub(super) async fn handle_build_viewers(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["operation", "viewer_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let viewer_id = match parsed
        .get("viewer_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 32))
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: viewer_id"),
                path,
                request_id,
            ));
        }
    };
    let operation = match parsed
        .get("operation")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "retain" | "renew" | "release"))
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: operation"),
                path,
                request_id,
            ));
        }
    };

    let cmd_id = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    payload.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    payload.insert("lease_id".to_owned(), Value::String(viewer_id));
    payload.insert("operation".to_owned(), Value::String(operation.clone()));

    match routes
        .command("paper.artifact.lease", payload, Some(cmd_id))
        .await
    {
        Ok(Value::Object(obj)) if obj.contains_key("receipt") => {
            let retained = obj
                .get("retained")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let expires = if retained {
                PAPER_VIEWER_LEASE_SECONDS
            } else {
                0
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"retained": retained, "expires_in_seconds": expires}),
                request_id,
            ))
        }
        Ok(_) => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let retained = operation == "retain";
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "retained": retained,
                        "expires_in_seconds": if retained {
                            PAPER_VIEWER_LEASE_SECONDS
                        } else {
                            0
                        },
                    }),
                    request_id,
                ));
            }
            if operation == "retain" {
                Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                    path,
                    request_id,
                ))
            } else {
                Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"retained": false, "expires_in_seconds": 0}),
                    request_id,
                ))
            }
        }
        Err(err) if err.code == "database_not_found" => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let retained = operation == "retain";
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "retained": retained,
                        "expires_in_seconds": if retained {
                            PAPER_VIEWER_LEASE_SECONDS
                        } else {
                            0
                        },
                    }),
                    request_id,
                ));
            }
            if operation == "retain" {
                Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                    path,
                    request_id,
                ))
            } else {
                Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"retained": false, "expires_in_seconds": 0}),
                    request_id,
                ))
            }
        }
        Err(err) => Some(storage_build_failure_response(
            method, &err, path, request_id,
        )),
    }
}

pub(super) enum ParsedByteRange {
    None,
    Satisfiable(usize, usize), // inclusive [start, end_exclusive)
    Unsatisfiable,
}

pub(super) fn parse_single_byte_range(header_val: &str, total_size: usize) -> ParsedByteRange {
    let trimmed = header_val.trim();
    let Some(rest) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return ParsedByteRange::None;
    };
    let spec = rest.trim();
    if spec.is_empty() || spec.contains(',') {
        // Multi-range requests fall back to full 200 (RFC 9110 §14.1.2).
        return ParsedByteRange::None;
    }
    let Some((raw_start, raw_end)) = spec.split_once('-') else {
        return ParsedByteRange::None;
    };
    let raw_start = raw_start.trim();
    let raw_end = raw_end.trim();
    if total_size == 0 {
        return ParsedByteRange::Unsatisfiable;
    }
    if raw_start.is_empty() {
        let Ok(suffix) = raw_end.parse::<usize>() else {
            return ParsedByteRange::None;
        };
        if suffix == 0 {
            return ParsedByteRange::Unsatisfiable;
        }
        let start = total_size.saturating_sub(suffix);
        return ParsedByteRange::Satisfiable(start, total_size);
    }
    let Ok(start) = raw_start.parse::<usize>() else {
        return ParsedByteRange::None;
    };
    if start >= total_size {
        return ParsedByteRange::Unsatisfiable;
    }
    if raw_end.is_empty() {
        return ParsedByteRange::Satisfiable(start, total_size);
    }
    let Ok(end_inclusive) = raw_end.parse::<usize>() else {
        return ParsedByteRange::None;
    };
    if end_inclusive < start {
        return ParsedByteRange::None;
    }
    let end_exclusive = (end_inclusive.saturating_add(1)).min(total_size);
    ParsedByteRange::Satisfiable(start, end_exclusive)
}

pub(super) async fn handle_build_artifact(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    name: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let content_type = match name {
        "document.pdf" => "application/pdf",
        "document.synctex.gz" => "application/gzip",
        "build.log" => "text/plain; charset=utf-8",
        "sources.json" => "application/json",
        _ => {
            return Some(v4_not_found(
                method,
                "paper_build_unavailable",
                path,
                request_id,
            ));
        }
    };

    let lease_id = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    let retain_cmd_id = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| lease_id.clone())
    );
    let mut lease_payload = Map::new();
    lease_payload.insert("user_id".to_owned(), Value::from(owner_id));
    lease_payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    lease_payload.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    lease_payload.insert("lease_id".to_owned(), Value::String(lease_id.clone()));
    lease_payload.insert("operation".to_owned(), Value::String("retain".to_owned()));

    let held = match routes
        .command("paper.artifact.lease", lease_payload, Some(retain_cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "build_lease_unavailable",
                        "The retained build lease is unavailable",
                    ),
                    path,
                    request_id,
                ));
            }
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) if err.code == "database_not_found" => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "build_lease_unavailable",
                        "The retained build lease is unavailable",
                    ),
                    path,
                    request_id,
                ));
            }
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) => {
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };

    async fn release_lease(
        routes: &NativeRoutes,
        owner_id: i64,
        doc: String,
        bid: String,
        lid: String,
    ) {
        let mut rel = Map::new();
        rel.insert("user_id".to_owned(), Value::from(owner_id));
        rel.insert("document_id".to_owned(), Value::String(doc));
        rel.insert("build_id".to_owned(), Value::String(bid));
        rel.insert("lease_id".to_owned(), Value::String(lid));
        rel.insert("operation".to_owned(), Value::String("release".to_owned()));
        let cid = format!(
            "paper.artifact.lease:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let _ = routes.command("paper.artifact.lease", rel, Some(cid)).await;
    }

    let Some(receipt) = held.get("receipt").and_then(Value::as_object) else {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: receipt"),
            path,
            request_id,
        ));
    };
    let receipt_owner = receipt.get("owner_user_id").and_then(Value::as_i64);
    let receipt_doc = receipt.get("document_id").and_then(Value::as_str);
    let receipt_bid = receipt.get("build_id").and_then(Value::as_str);
    if receipt_owner != Some(owner_id)
        || receipt_doc != Some(document_id)
        || receipt_bid != Some(build_id)
    {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new(
                "build_identity",
                "Retained receipt belongs to a different build",
            ),
            path,
            request_id,
        ));
    }

    let artifacts = receipt
        .get("artifacts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut first_seq: usize = 0;
    let mut found_meta: Option<(String, usize)> = None;
    for art in &artifacts {
        let Some(aobj) = art.as_object() else {
            continue;
        };
        let aname = aobj.get("name").and_then(Value::as_str).unwrap_or("");
        let asize = aobj.get("size_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        if aname == name {
            let asha = aobj
                .get("sha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            found_meta = Some((asha, asize));
            break;
        }
        first_seq += asize.div_ceil(PAPER_RETAINED_CHUNK_BYTES);
    }

    let Some((sha256, total_size)) = found_meta else {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_not_found", "Paper artifact is unavailable"),
            path,
            request_id,
        ));
    };

    let etag_header = format!("\"{sha256}\"");
    if if_none_match_matches(headers, &sha256, false) {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        let resp = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag_header)
            .header(CACHE_CONTROL, "private, max-age=0, must-revalidate")
            .header(ACCEPT_RANGES, "bytes")
            .header("X-Content-Type-Options", "nosniff")
            .header("X-Artifact-SHA256", &sha256)
            .header("X-Request-Id", request_id)
            .body(
                Full::new(Bytes::new())
                    .map_err(|never| match never {})
                    .boxed(),
            )
            .unwrap_or_else(|_| v4_internal_error(method, "response error", path, request_id));
        return Some(resp);
    }

    // Honor If-Range (exact strong ETag match only; mismatch ignores Range).
    let range_allowed = match headers.get("if-range").and_then(|v| v.to_str().ok()) {
        None => true,
        Some(ir) => ir.trim() == etag_header,
    };
    let (status, begin, end) = if range_allowed {
        match headers
            .get("range")
            .and_then(|v| v.to_str().ok())
            .map(|r| parse_single_byte_range(r, total_size))
        {
            None | Some(ParsedByteRange::None) => (StatusCode::OK, 0usize, total_size),
            Some(ParsedByteRange::Satisfiable(b, e)) => (StatusCode::PARTIAL_CONTENT, b, e),
            Some(ParsedByteRange::Unsatisfiable) => {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                let mut resp = crate::routes::v4_problem(
                    method,
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "http_error",
                    "Requested Range Not Satisfiable",
                    "The server cannot provide the requested range.",
                    path,
                    request_id,
                );
                if let Ok(cr) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
                    resp.headers_mut().insert(CONTENT_RANGE, cr);
                }
                if let Ok(et) = HeaderValue::from_str(&etag_header) {
                    resp.headers_mut().insert(ETAG, et);
                }
                resp.headers_mut()
                    .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                if let Ok(sh) = HeaderValue::from_str(&sha256) {
                    resp.headers_mut().insert(
                        http::header::HeaderName::from_static("x-artifact-sha256"),
                        sh,
                    );
                }
                return Some(resp);
            }
        }
    } else {
        (StatusCode::OK, 0usize, total_size)
    };

    let want_len = end.saturating_sub(begin);
    let mut out_bytes = Vec::new();
    if *method != Method::HEAD && want_len > 0 {
        out_bytes.reserve(want_len);
        let first_chunk = begin / PAPER_RETAINED_CHUNK_BYTES;
        let last_chunk = (end - 1) / PAPER_RETAINED_CHUNK_BYTES;
        for chunk_idx in first_chunk..=last_chunk {
            let mut rq = Map::new();
            rq.insert("user_id".to_owned(), Value::from(owner_id));
            rq.insert(
                "document_id".to_owned(),
                Value::String(document_id.to_owned()),
            );
            rq.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
            rq.insert("lease_id".to_owned(), Value::String(lease_id.clone()));
            rq.insert(
                "sequence".to_owned(),
                Value::from((first_seq + chunk_idx) as i64),
            );
            let chunk_val = match routes.query("paper.artifact.read", rq).await {
                Ok(v) => v,
                Err(err) => {
                    release_lease(
                        routes,
                        owner_id,
                        document_id.to_owned(),
                        build_id.to_owned(),
                        lease_id,
                    )
                    .await;
                    return Some(storage_build_failure_response(
                        method, &err, path, request_id,
                    ));
                }
            };
            let Some(b64) = chunk_val.get("data").and_then(Value::as_str) else {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("artifact_changed", "Retained paper chunk is invalid"),
                    path,
                    request_id,
                ));
            };
            let Some(decoded) = decode_standard_base64(b64) else {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("artifact_changed", "Retained paper chunk is invalid"),
                    path,
                    request_id,
                ));
            };
            let expected_chunk_len =
                PAPER_RETAINED_CHUNK_BYTES.min(total_size - chunk_idx * PAPER_RETAINED_CHUNK_BYTES);
            if decoded.len() != expected_chunk_len {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "artifact_changed",
                        "Retained paper chunk has an invalid length",
                    ),
                    path,
                    request_id,
                ));
            }
            let chunk_start = chunk_idx * PAPER_RETAINED_CHUNK_BYTES;
            let slice_lo = begin.saturating_sub(chunk_start);
            let slice_hi = (end - chunk_start).min(decoded.len());
            out_bytes.extend_from_slice(&decoded[slice_lo..slice_hi]);
        }
    }

    release_lease(
        routes,
        owner_id,
        document_id.to_owned(),
        build_id.to_owned(),
        lease_id,
    )
    .await;

    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, want_len.to_string())
        .header(ETAG, etag_header)
        .header(CACHE_CONTROL, "private, max-age=0, must-revalidate")
        .header(ACCEPT_RANGES, "bytes")
        .header("X-Content-Type-Options", "nosniff")
        .header("X-Artifact-SHA256", &sha256)
        .header("X-Request-Id", request_id);
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            CONTENT_RANGE,
            format!("bytes {begin}-{}/{total_size}", end - 1),
        );
    }
    let body_stream = if *method == Method::HEAD {
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed()
    } else {
        Full::new(Bytes::from(out_bytes))
            .map_err(|never| match never {})
            .boxed()
    };
    Some(
        builder
            .body(body_stream)
            .unwrap_or_else(|_| v4_internal_error(method, "response error", path, request_id)),
    )
}

async fn release_retained_build_lease(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
    lease_id: &str,
) {
    let mut rel = Map::new();
    rel.insert("user_id".to_owned(), Value::from(owner_id));
    rel.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    rel.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    rel.insert("lease_id".to_owned(), Value::String(lease_id.to_owned()));
    rel.insert("operation".to_owned(), Value::String("release".to_owned()));
    let cid = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let _ = routes.command("paper.artifact.lease", rel, Some(cid)).await;
}

async fn read_retained_artifact_bytes(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
    lease_id: &str,
    receipt: &Map<String, Value>,
    artifact_name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, RouteStorageError> {
    let Some(artifacts) = receipt.get("artifacts").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut first_seq = 0usize;
    let mut found_size: Option<usize> = None;
    for art in artifacts {
        let Some(aobj) = art.as_object() else {
            continue;
        };
        let aname = aobj.get("name").and_then(Value::as_str).unwrap_or("");
        let asize = aobj.get("size_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        if aname == artifact_name {
            found_size = Some(asize);
            break;
        }
        first_seq += asize.div_ceil(PAPER_RETAINED_CHUNK_BYTES);
    }
    let Some(total_size) = found_size else {
        return Ok(None);
    };
    let want = total_size.min(max_bytes);
    if want == 0 {
        return Ok(Some(Vec::new()));
    }
    let last_chunk = (want - 1) / PAPER_RETAINED_CHUNK_BYTES;
    let mut out = Vec::with_capacity(want);
    for chunk_idx in 0..=last_chunk {
        let mut rq = Map::new();
        rq.insert("user_id".to_owned(), Value::from(owner_id));
        rq.insert(
            "document_id".to_owned(),
            Value::String(document_id.to_owned()),
        );
        rq.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
        rq.insert("lease_id".to_owned(), Value::String(lease_id.to_owned()));
        rq.insert(
            "sequence".to_owned(),
            Value::from((first_seq + chunk_idx) as i64),
        );
        let chunk_val = routes.query("paper.artifact.read", rq).await?;
        let Some(b64) = chunk_val.get("data").and_then(Value::as_str) else {
            return Ok(None);
        };
        let Some(decoded) = decode_standard_base64(b64) else {
            return Ok(None);
        };
        let rem = want - out.len();
        out.extend_from_slice(&decoded[..decoded.len().min(rem)]);
    }
    Ok(Some(out))
}

enum LeaseOpenOutcome {
    Opened(Map<String, Value>, String),
    Error(Response<BoxBody>),
}

async fn open_retained_build_lease(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> LeaseOpenOutcome {
    // Mirror `packages/tofu-paper/src` / `_document`: validate hex identity before storage RPC.
    if build_id.len() != 32
        || !build_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_identity", "Invalid paper build identity"),
            path,
            request_id,
        ));
    }
    if document_id.len() != 64
        || !document_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_identity", "Invalid paper document identity"),
            path,
            request_id,
        ));
    }
    let lease_id = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    let retain_cmd_id = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| lease_id.clone())
    );
    let mut lease_payload = Map::new();
    lease_payload.insert("user_id".to_owned(), Value::from(owner_id));
    lease_payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    lease_payload.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    lease_payload.insert("lease_id".to_owned(), Value::String(lease_id.clone()));
    lease_payload.insert("operation".to_owned(), Value::String("retain".to_owned()));
    let held = match routes
        .command("paper.artifact.lease", lease_payload, Some(retain_cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let mut opened = Map::new();
                opened.insert("status".to_owned(), Value::String("success".to_owned()));
                opened.insert("version_verified".to_owned(), Value::Bool(true));
                return LeaseOpenOutcome::Opened(opened, lease_id);
            }
            return LeaseOpenOutcome::Error(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) if err.code == "database_not_found" => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let mut opened = Map::new();
                opened.insert("status".to_owned(), Value::String("success".to_owned()));
                opened.insert("version_verified".to_owned(), Value::Bool(true));
                return LeaseOpenOutcome::Opened(opened, lease_id);
            }
            return LeaseOpenOutcome::Error(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) => {
            return LeaseOpenOutcome::Error(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let Some(receipt) = held.get("receipt").and_then(Value::as_object).cloned() else {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: receipt"),
            path,
            request_id,
        ));
    };
    if receipt.get("owner_user_id").and_then(Value::as_i64) != Some(owner_id)
        || receipt.get("document_id").and_then(Value::as_str) != Some(document_id)
        || receipt.get("build_id").and_then(Value::as_str) != Some(build_id)
    {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
            path,
            request_id,
        ));
    }
    LeaseOpenOutcome::Opened(receipt, lease_id)
}

pub(super) async fn handle_build_location(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["file", "line"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(file) = parsed
        .get("file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 512)
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: file"),
            path,
            request_id,
        ));
    };
    let Some(line) = parsed
        .get("line")
        .and_then(is_strict_int)
        .filter(|&v| (1..=10_000_000).contains(&v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: line"),
            path,
            request_id,
        ));
    };

    let (receipt, lease_id) = match open_retained_build_lease(
        routes,
        owner_id,
        document_id,
        build_id,
        method,
        path,
        request_id,
    )
    .await
    {
        LeaseOpenOutcome::Opened(r, lid) => (r, lid),
        LeaseOpenOutcome::Error(resp) => return Some(resp),
    };

    let ok_status = receipt.get("status").and_then(Value::as_str) == Some("success")
        && receipt
            .get("version_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let empty_resp = json!({
        "build_id": build_id,
        "file": file,
        "line": line,
        "page": Value::Null,
        "rects": [],
    });
    if !ok_status {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    }

    let sources_bytes = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "sources.json",
        4 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let synctex_gz = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.synctex.gz",
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;

    let (Some(src_bytes), Some(gz_bytes)) = (sources_bytes, synctex_gz) else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    };
    let in_sources = serde_json::from_slice::<Value>(&src_bytes)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|arr| {
            arr.iter()
                .any(|row| row.get("path").and_then(Value::as_str) == Some(file))
        });
    if !in_sources {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("source_path", "Source file is not part of this paper build"),
            path,
            request_id,
        ));
    }
    let raw_bytes =
        match crate::routes::deflate::gunzip_bytes(&gz_bytes, MAX_SYNCTEX_DECOMPRESSED_BYTES) {
            Ok(b) => b,
            Err(_) => gz_bytes,
        };
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    let result = synctex_locate_json(&raw_str, build_id, file, line);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

pub(super) async fn handle_build_location_inverse(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["page", "h", "v"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(page) = parsed
        .get("page")
        .and_then(is_strict_int)
        .filter(|&v| (1..=100_000).contains(&v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: page"),
            path,
            request_id,
        ));
    };
    let Some(h) = parsed
        .get("h")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: h"),
            path,
            request_id,
        ));
    };
    let Some(v) = parsed
        .get("v")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: v"),
            path,
            request_id,
        ));
    };

    let (receipt, lease_id) = match open_retained_build_lease(
        routes,
        owner_id,
        document_id,
        build_id,
        method,
        path,
        request_id,
    )
    .await
    {
        LeaseOpenOutcome::Opened(r, lid) => (r, lid),
        LeaseOpenOutcome::Error(resp) => return Some(resp),
    };

    let ok_status = receipt.get("status").and_then(Value::as_str) == Some("success")
        && receipt
            .get("version_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let empty_resp = json!({
        "build_id": build_id,
        "page": page,
        "file": "",
        "line": Value::Null,
    });
    if !ok_status {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    }

    let synctex_gz = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.synctex.gz",
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;

    let Some(gz_bytes) = synctex_gz else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    };
    let raw_bytes =
        match crate::routes::deflate::gunzip_bytes(&gz_bytes, MAX_SYNCTEX_DECOMPRESSED_BYTES) {
            Ok(b) => b,
            Err(_) => gz_bytes,
        };
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    let result = synctex_inverse_json(&raw_str, build_id, page, h, v);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

fn collect_layout_sources(root: &Path, sources_bytes: &[u8]) -> Vec<(String, String)> {
    let mut sources: Vec<(String, String)> = Vec::new();
    if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(sources_bytes) {
        for row in arr {
            if sources.len() >= 64 {
                break;
            }
            let (Some(rel), Some(sha)) = (
                row.get("path").and_then(Value::as_str),
                row.get("sha256").and_then(Value::as_str),
            ) else {
                continue;
            };
            let low = rel.to_ascii_lowercase();
            if !(low.ends_with(".tex") || low.ends_with(".ltx")) {
                continue;
            }
            let Ok(data) = read_paper_source_bytes(root, &root.join(rel), None) else {
                continue;
            };
            if sha256_hex(&data) == sha {
                sources.push((rel.to_owned(), String::from_utf8_lossy(&data).into_owned()));
            }
        }
    }
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    sources
}

pub(super) async fn handle_build_layout(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    if !is_lower_hex_len(document_id, 64) {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("invalid_document_id", "Paper document id is malformed"),
            path,
            request_id,
        ));
    }
    let mut doc_q = Map::new();
    doc_q.insert("user_id".to_owned(), Value::from(owner_id));
    doc_q.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    let doc = match routes.query("paper.document.get", doc_q).await {
        Ok(Value::Object(obj)) if !obj.is_empty() => obj,
        Ok(_) => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) => {
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };

    let (receipt, lease_id) = match open_retained_build_lease(
        routes,
        owner_id,
        document_id,
        build_id,
        method,
        path,
        request_id,
    )
    .await
    {
        LeaseOpenOutcome::Opened(r, lid) => (r, lid),
        LeaseOpenOutcome::Error(resp) => return Some(resp),
    };

    let empty_resp = json!({
        "build_id": build_id,
        "pages": 0,
        "sections": [],
        "end": Value::Null,
    });
    if receipt.get("status").and_then(Value::as_str) != Some("success") {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    }

    let synctex_gz = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.synctex.gz",
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let sources_bytes = read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "sources.json",
        4 * 1024 * 1024,
    )
    .await
    .ok()
    .flatten();
    let pdf_bytes = read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.pdf",
        4 * 1024 * 1024,
    )
    .await
    .ok()
    .flatten();
    let log_bytes = read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "build.log",
        1024 * 1024,
    )
    .await
    .ok()
    .flatten();
    release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;

    let Some(gz_bytes) = synctex_gz else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    };

    // Resolve live local source root if local document.
    let local_source_spec: Option<(String, String)> = doc
        .get("source")
        .and_then(Value::as_object)
        .filter(|s| s.get("source").and_then(Value::as_str) == Some("local"))
        .and_then(|s| {
            let proj = s.get("project_root").and_then(Value::as_str)?.to_owned();
            let main_rel = s
                .get("main_file")
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .or_else(|| s.get("path").and_then(Value::as_str))?
                .to_owned();
            Some((proj, main_rel))
        });

    let build_id_owned = build_id.to_owned();
    let result = crate::spawn_blocking(move || {
        let source_root: Option<PathBuf> = local_source_spec.and_then(|(proj, main_rel)| {
            let root = std::fs::canonicalize(proj).ok()?;
            let joined = std::fs::canonicalize(root.join(main_rel)).ok()?;
            if !joined.starts_with(&root) {
                return None;
            }
            joined.parent().map(Path::to_path_buf)
        });
        let raw_bytes =
            crate::routes::deflate::gunzip_bytes(&gz_bytes, MAX_SYNCTEX_DECOMPRESSED_BYTES)
                .unwrap_or(gz_bytes);
        let raw_str = String::from_utf8_lossy(&raw_bytes);
        let parsed = parse_synctex_raw(&raw_str);
        let pages = parsed.max_page;

        let sources = match (source_root, sources_bytes) {
            (Some(root), Some(sb)) => collect_layout_sources(&root, &sb),
            _ => Vec::new(),
        };

        let mut rows: Vec<Value> = Vec::new();
        'outer: for (rel, text) in &sources {
            let stripped = strip_tex_comments_lines(text);
            let tags = parsed.tags_for_label(rel);
            if tags.is_empty() {
                continue;
            }
            for (line, level, title) in scan_build_layout_sections(&stripped) {
                let Some(page) = parsed.page_for_line(&tags, line) else {
                    continue;
                };
                rows.push(json!({
                    "level": level,
                    "title": title,
                    "file": rel,
                    "line": line,
                    "page": page,
                }));
                if rows.len() >= 128 {
                    break 'outer;
                }
            }
        }

        let page_height = pdf_bytes.as_deref().and_then(parse_pdf_mediabox_height);
        let text_bottom = log_bytes
            .as_deref()
            .and_then(|b| parse_geometry_text_bottom_bp(&String::from_utf8_lossy(b)));
        let end = if pages > 0 {
            if let Some(body_bottom) = parsed.body_bottom_on_page(pages, text_bottom) {
                if let Some(ph) = page_height.filter(|&h| h > 0.0) {
                    let fullness = (body_bottom / ph).clamp(0.0, 1.0);
                    let round4 = |x: f64| (x * 10000.0).round() / 10000.0;
                    let fullness_text = text_bottom
                        .filter(|&tb| tb != 0.0)
                        .map(|tb| round4(body_bottom / tb));
                    json!({
                        "page": pages,
                        "fullness_page": round4(fullness),
                        "fullness_text": fullness_text,
                    })
                } else {
                    json!({
                        "page": pages,
                        "fullness_page": Value::Null,
                        "fullness_text": Value::Null,
                    })
                }
            } else {
                Value::Null
            }
        } else {
            Value::Null
        };

        json!({
            "build_id": build_id_owned,
            "pages": pages,
            "sections": rows,
            "end": end,
        })
    })
    .await
    .unwrap_or(empty_resp);

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_layout_sources_allows_large_tex_and_rejects_symlinks_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
        let outside = std::fs::canonicalize(tmp.path()).unwrap().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Large .tex (> 256 KiB) must NOT be truncated or refused.
        let mut large_tex = "\\section{Intro}\n".to_owned();
        large_tex.push_str(&"a".repeat(300 * 1024));
        large_tex.push_str("\n\\section{End}\n");
        let large_bytes = large_tex.as_bytes();
        let large_sha = sha256_hex(large_bytes);
        std::fs::write(root.join("main.tex"), large_bytes).unwrap();

        let manifest = serde_json::to_vec(&json!([
            { "path": "main.tex", "sha256": large_sha }
        ]))
        .unwrap();
        let collected = collect_layout_sources(&root, &manifest);
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].0, "main.tex");
        assert_eq!(collected[0].1.len(), large_tex.len());
        assert!(collected[0].1.ends_with("\\section{End}\n"));

        #[cfg(unix)]
        {
            let secret = outside.join("secret.tex");
            std::fs::write(&secret, b"\\section{Secret}\n").unwrap();
            std::os::unix::fs::symlink(root.join("main.tex"), root.join("intra.tex")).unwrap();
            std::os::unix::fs::symlink(&secret, root.join("outer.tex")).unwrap();
            let sub = root.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            let nested = sub.join("part.tex");
            std::fs::write(&nested, b"\\section{Part}\n").unwrap();
            std::os::unix::fs::symlink(&sub, root.join("linked_dir")).unwrap();

            let sym_manifest = serde_json::to_vec(&json!([
                { "path": "intra.tex", "sha256": sha256_hex(large_bytes) },
                { "path": "outer.tex", "sha256": sha256_hex(b"\\section{Secret}\n") },
                { "path": "linked_dir/part.tex", "sha256": sha256_hex(b"\\section{Part}\n") }
            ]))
            .unwrap();
            assert!(collect_layout_sources(&root, &sym_manifest).is_empty());

            let fifo = root.join("pipe.tex");
            crate::test_fs_helpers::make_fifo(&fifo);
            let fifo_manifest = serde_json::to_vec(&json!([
                { "path": "pipe.tex", "sha256": sha256_hex(b"") }
            ]))
            .unwrap();
            let root_clone = root.clone();
            let res = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo,
                false,
                "collect_layout_sources FIFO",
                move || collect_layout_sources(&root_clone, &fifo_manifest),
            );
            assert!(res.is_empty());
        }
    }
}
