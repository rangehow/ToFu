//! Paper document source reading, selection, open, and discovery handlers.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_source(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["document_id", "path"]))
    {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let document_id = match parsed
        .get("document_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 64))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: document_id"),
                path,
                request_id,
            );
        }
    };
    let req_path = match parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 1024)
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: path"),
                path,
                request_id,
            );
        }
    };

    let mut q = Map::new();
    q.insert("user_id".to_owned(), Value::from(owner_id));
    q.insert("document_id".to_owned(), Value::String(document_id));
    let doc = match routes.query("paper.document.get", q).await {
        Ok(Value::Object(obj)) => obj,
        _ => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
                path,
                request_id,
            );
        }
    };
    let source = doc
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if source.get("source").and_then(Value::as_str) != Some("local") {
        return build_failure_response(
            method,
            &PaperBuildErr::new("source_path", "Only local paper sources can be read here"),
            path,
            request_id,
        );
    }
    let project_root = source
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let main_file = source
        .get("main_file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| source.get("path").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();

    let read_res = tokio::task::spawn_blocking(move || -> Result<Value, PaperBuildErr> {
        let root = paper_root_dir(&project_root)?;
        let main = paper_safe_path(&root, &main_file)?;
        let base = main
            .parent()
            .ok_or_else(|| PaperBuildErr::new("source_path", "Paper source is unavailable"))?;
        let target = paper_safe_path(base, &req_path)?;
        let suffix = target
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !PAPER_SOURCE_SUFFIXES.contains(&suffix.as_str()) {
            return Err(PaperBuildErr::new(
                "source_path",
                "File is not part of a paper source tree",
            ));
        }
        if !PAPER_TEXT_SUFFIXES.contains(&suffix.as_str()) {
            return Err(PaperBuildErr::new(
                "source_binary",
                "Binary paper source; download it from the project tree instead",
            ));
        }
        let data = read_paper_source_bytes(base, &target, Some(PAPER_SOURCE_VIEW_BYTES))?;
        let relative = path_to_posix_rel(base, &target)?;
        let main_rel = path_to_posix_rel(&root, &main)?;
        let content = String::from_utf8_lossy(&data).into_owned();
        Ok(json!({
            "path": relative,
            "content": content,
            "truncated": false,
            "size_bytes": data.len(),
            "main_file": main_rel,
        }))
    })
    .await
    .unwrap_or_else(|_| {
        Err(PaperBuildErr::new(
            "source_path",
            "Paper source is unavailable",
        ))
    });

    match read_res {
        Ok(val) => v4_json_response(method, StatusCode::OK, &val, request_id),
        Err(err) => build_failure_response(method, &err, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_select(
    routes: &NativeRoutes,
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
    if !paper_document_tenant_matches(routes, principal) {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "conv_id",
            "main_file",
            "mcp_server",
            "path",
            "project_id",
            "project_root",
            "source",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let overleaf_request = parsed.contains_key("project_id")
        || parsed.contains_key("mcp_server")
        || parsed.get("source").and_then(Value::as_str) == Some("overleaf");
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };
    if overleaf_request {
        let selected =
            select_retained_overleaf_document(routes, owner_id, principal, &conv_id, &parsed).await;
        return Some(match selected {
            Ok(selected) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({"selected": selected}),
                request_id,
            ),
            Err(Ok(error)) => build_failure_response(method, &error, path, request_id),
            Err(Err(error)) => storage_build_failure_response(method, &error, path, request_id),
        });
    }
    let rel_path = match parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 1024)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };
    let project_root = match parsed
        .get("project_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };
    if let Some(src) = parsed.get("source") {
        if src.as_str() != Some("local") {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    }
    let main_file = match parsed.get("main_file") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 1024 => Some(s.clone()),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };

    let (settings, _) = match get_owned_conversation_settings(routes, &conv_id, owner_id).await {
        Ok(pair) => pair,
        Err(Ok(berr)) => return Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => {
            return Some(storage_build_failure_response(
                method, &serr, path, request_id,
            ));
        }
    };
    let selected_doc = match validated_local_selection(
        &settings,
        &project_root,
        &rel_path,
        main_file.as_deref(),
    ) {
        Ok(v) => v,
        Err(berr) => return Some(build_failure_response(method, &berr, path, request_id)),
    };

    let cmd_id = format!(
        "paper.document.register:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut reg_payload = Map::new();
    reg_payload.insert("user_id".to_owned(), Value::from(owner_id));
    reg_payload.insert(
        "tenant_id".to_owned(),
        Value::String(crate::routes::tenant_id_str(principal)),
    );
    reg_payload.insert("source".to_owned(), selected_doc);
    let registered = match routes
        .command("paper.document.register", reg_payload, Some(cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Some(v4_internal_error(
                method,
                "invalid register response",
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
    let registered_doc_id = registered
        .get("source")
        .and_then(|s| s.get("document_id"))
        .or_else(|| registered.get("document_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let updated = cas_update_conv_settings(routes, &conv_id, owner_id, |current| {
        let mut fresh =
            validated_local_selection(current, &project_root, &rel_path, main_file.as_deref())?;
        if let Some(obj) = fresh.as_object_mut() {
            obj.insert(
                "document_id".to_owned(),
                Value::String(registered_doc_id.clone()),
            );
        }
        current.insert("paperDocument".to_owned(), fresh);
        Ok(())
    })
    .await;

    match updated {
        Ok(Some(final_settings)) => {
            let sel = final_settings
                .get("paperDocument")
                .cloned()
                .unwrap_or(Value::Null);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"selected": sel}),
                request_id,
            ))
        }
        Ok(None) => Some(build_failure_response(
            method,
            &PaperBuildErr::new(
                "document_not_found",
                "Paper conversation is unavailable or settings changed; retry",
            ),
            path,
            request_id,
        )),
        Err(Ok(berr)) => Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => Some(storage_build_failure_response(
            method, &serr, path, request_id,
        )),
    }
}

async fn select_retained_overleaf_document(
    routes: &NativeRoutes,
    owner_id: i64,
    principal: Option<&AuthContext>,
    conv_id: &str,
    request: &Map<String, Value>,
) -> Result<Value, Result<PaperBuildErr, RouteStorageError>> {
    let invalid = || {
        Ok(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperOverleafSelectRequestV1",
        ))
    };
    if request.contains_key("path")
        || request.contains_key("project_root")
        || request
            .get("source")
            .is_some_and(|source| source != "overleaf")
    {
        return Err(invalid());
    }
    let project_id = request
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|id| is_lower_hex_len(id, 24))
        .ok_or_else(invalid)?;
    let server = request
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|server| !server.is_empty() && server.chars().count() <= 160)
        .ok_or_else(invalid)?;
    let main = match request.get("main_file") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(main)) if !main.is_empty() && main.chars().count() <= 512 => {
            Value::String(validate_overleaf_main_file(main).map_err(Ok)?)
        }
        _ => return Err(invalid()),
    };

    let (settings, _) = get_owned_conversation_settings(routes, conv_id, owner_id).await?;
    let catalog = cached_overleaf_catalog(routes, principal, &settings)
        .await
        .ok_or_else(|| {
            Ok(PaperBuildErr::new(
                "overleaf_unavailable",
                "The owner Overleaf catalog is unavailable",
            ))
        })?;
    let not_found = || {
        PaperBuildErr::new(
            "document_not_found",
            "The retained Overleaf source is unavailable in this conversation",
        )
    };
    let exact_source = |settings: &Map<String, Value>| {
        cached_overleaf_documents(settings, &catalog)
            .into_iter()
            .find(|source| {
                source["mcp_server"] == server
                    && source["project_id"] == project_id
                    && source["main_file"] == main
            })
            .ok_or_else(not_found)
    };
    let mut selected = exact_source(&settings).map_err(Ok)?;
    let payload = Map::from_iter([
        ("user_id".to_owned(), Value::from(owner_id)),
        (
            "tenant_id".to_owned(),
            Value::String(crate::routes::tenant_id_str(principal)),
        ),
        ("sources".to_owned(), json!([selected])),
    ]);
    let identities = routes
        .query("paper.document.resolve", payload)
        .await
        .map_err(Err)?;
    let identity = identities
        .as_array()
        .filter(|rows| rows.len() == 1)
        .and_then(|rows| rows[0].as_str())
        .filter(|id| is_lower_hex_len(id, 64))
        .ok_or_else(|| Ok(not_found()))?;
    selected["document_id"] = json!(identity);

    let updated = cas_update_conv_settings(routes, conv_id, owner_id, |current| {
        exact_source(current)?;
        current.insert("paperDocument".to_owned(), selected.clone());
        Ok(())
    })
    .await?;
    if updated.is_none() {
        return Err(Ok(not_found()));
    }
    let (persisted, _) = get_owned_conversation_settings(routes, conv_id, owner_id).await?;
    if persisted.get("paperDocument") != Some(&selected) || exact_source(&persisted).is_err() {
        return Err(Ok(PaperBuildErr::new(
            "source_conflict",
            "The saved paper selection changed; select the document again",
        )));
    }
    Ok(selected)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_open(
    routes: &NativeRoutes,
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
    if routes.store.bound_tofudb_tenant().is_some()
        && !paper_document_tenant_matches(routes, principal)
    {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "document_id", "source"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: conv_id"),
                path,
                request_id,
            ));
        }
    };
    let req_doc_id = match parsed.get("document_id") {
        None => None,
        Some(Value::String(s)) if is_lower_hex_len(s, 64) => Some(s.clone()),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: document_id"),
                path,
                request_id,
            ));
        }
    };
    let req_source = match parsed.get("source") {
        None => None,
        Some(v) => {
            if let Err(err) = validate_paper_document_v1(v) {
                return Some(build_failure_response(method, &err, path, request_id));
            }
            Some(v.clone())
        }
    };

    let (settings, _) = match get_owned_conversation_settings(routes, &conv_id, owner_id).await {
        Ok(pair) => pair,
        Err(Ok(berr)) => return Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => {
            return Some(storage_build_failure_response(
                method, &serr, path, request_id,
            ));
        }
    };

    let effective_source = req_source
        .clone()
        .or_else(|| settings.get("paperDocument").cloned());

    let record_opt: Option<Map<String, Value>> = if let Some(ref doc_id) = req_doc_id {
        let mut q = Map::new();
        q.insert("user_id".to_owned(), Value::from(owner_id));
        q.insert(
            "tenant_id".to_owned(),
            Value::String(crate::routes::tenant_id_str(principal)),
        );
        q.insert("document_id".to_owned(), Value::String(doc_id.clone()));
        let rec = match routes.query("paper.document.get", q).await {
            Ok(Value::Object(obj)) => obj,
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
        if let Some(ref src) = req_source {
            let k1 = paper_source_binding_key(src);
            let k2 = rec.get("source").and_then(paper_source_binding_key);
            if k1.is_none() || k1 != k2 {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "document_not_found",
                        "Paper document does not match the requested source",
                    ),
                    path,
                    request_id,
                ));
            }
        }
        Some(rec)
    } else if let Some(ref src) = effective_source {
        if let Err(err) = validate_paper_document_v1(src) {
            return Some(build_failure_response(method, &err, path, request_id));
        }
        let mut q = Map::new();
        q.insert("user_id".to_owned(), Value::from(owner_id));
        q.insert(
            "tenant_id".to_owned(),
            Value::String(crate::routes::tenant_id_str(principal)),
        );
        q.insert("sources".to_owned(), Value::Array(vec![src.clone()]));
        let identity = match routes.query("paper.document.resolve", q).await {
            Ok(Value::Array(arr)) => arr.first().and_then(Value::as_str).map(str::to_owned),
            Ok(_) => None,
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        };
        let Some(identity) = identity else {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"document": Value::Null}),
                request_id,
            ));
        };
        if let Some(src_doc_id) = src.get("document_id").and_then(Value::as_str) {
            if src_doc_id != identity {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "document_not_found",
                        "Paper document does not match the saved source",
                    ),
                    path,
                    request_id,
                ));
            }
        }
        let mut gq = Map::new();
        gq.insert("user_id".to_owned(), Value::from(owner_id));
        gq.insert(
            "tenant_id".to_owned(),
            Value::String(crate::routes::tenant_id_str(principal)),
        );
        gq.insert("document_id".to_owned(), Value::String(identity));
        match routes.query("paper.document.get", gq).await {
            Ok(Value::Object(obj)) => Some(obj),
            Ok(_) => None,
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        }
    } else {
        let mut cq = Map::new();
        cq.insert("user_id".to_owned(), Value::from(owner_id));
        cq.insert("conversation_id".to_owned(), Value::String(conv_id));
        match routes.query("paper.document.current", cq).await {
            Ok(Value::Object(obj)) => Some(obj),
            Ok(_) => None,
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        }
    };

    let Some(mut record) = record_opt else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"document": Value::Null}),
            request_id,
        ));
    };
    let rec_source = record
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let src_kind = rec_source
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("");
    if src_kind == "research" {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new(
                "document_not_found",
                "Open this manuscript from its Research workspace",
            ),
            path,
            request_id,
        ));
    }
    let overleaf_source = src_kind == "overleaf";
    if overleaf_source {
        let authority_tenant = routes.store.bound_tenant_id().map(|id| id.to_string());
        let within_tenant = principal.is_some_and(|principal| {
            (principal.via_open_mode && principal.tenant_id.is_none())
                || principal.tenant_id == authority_tenant
        });
        let saved = settings.get("paperDocument");
        let retained_binding = saved.and_then(paper_source_binding_key);
        let saved_id = saved.and_then(|source| source.get("document_id"));
        if !within_tenant
            || retained_binding.is_none()
            || retained_binding != record.get("source").and_then(paper_source_binding_key)
            || saved_id.is_some_and(|id| record.get("document_id") != Some(id))
        {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "document_not_found",
                    "Paper document does not match the saved source",
                ),
                path,
                request_id,
            ));
        }
    }
    let proj_root = rec_source
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let remote_source = proj_root.starts_with("remote:");

    let can_compile = if overleaf_source || remote_source {
        false
    } else if !paper_references(&settings).iter().any(|r| r == proj_root) {
        false
    } else {
        let main_file = rec_source
            .get("main_file")
            .and_then(Value::as_str)
            .unwrap_or("");
        match paper_root_dir(proj_root).and_then(|root| paper_safe_path(&root, main_file)) {
            Ok(p) => p.is_file(),
            Err(_) => false,
        }
    };

    let receipt = record.remove("receipt").unwrap_or(Value::Null);
    let build = if let Some(rcpt_obj) = receipt.as_object() {
        let r_doc = rcpt_obj
            .get("document_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let r_bid = rcpt_obj
            .get("build_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        json!({
            "receipt": receipt,
            "superseded": false,
            "retained": true,
            "pdf_url": format!("/api/v1/paper/builds/{r_doc}/{r_bid}/artifacts/document.pdf"),
        })
    } else {
        Value::Null
    };
    record.insert("build".to_owned(), build);
    record.insert("can_compile".to_owned(), Value::Bool(can_compile));
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"document": Value::Object(record)}),
        request_id,
    ))
}

async fn cached_overleaf_catalog(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    settings: &Map<String, Value>,
) -> Option<Vec<Value>> {
    if !matches!(settings.get("mcpEnabled"), None | Some(Value::Bool(true)))
        || settings.get("paperOverleafSources")?.as_array()?.is_empty()
    {
        return None;
    }
    let principal = principal?.clone();
    let port = routes.task_execution()?.clone();
    tokio::task::spawn_blocking(move || port.mcp_catalog_snapshot(&principal))
        .await
        .ok()
        .flatten()
}

fn cached_overleaf_documents(settings: &Map<String, Value>, catalog: &[Value]) -> Vec<Value> {
    tofu_paper::overleaf_ops::discover_cached_overleaf_sources(
        &Value::Object(settings.clone()),
        catalog,
    )
    .map(|discovery| discovery.documents)
    .unwrap_or_default()
}

fn stale_paper_selection_diagnostic() -> Value {
    json!({
        "severity": "warning",
        "code": "selection_stale",
        "message": "Saved paper selection is unavailable; explicitly select a document",
        "file": "",
        "line": Value::Null,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_discover(
    routes: &NativeRoutes,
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
    if !paper_document_tenant_matches(routes, principal) {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "path", "project_root"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: conv_id"),
                path,
                request_id,
            ));
        }
    };
    let req_path = match parsed.get("path") {
        None => ".".to_owned(),
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 1024 => s.clone(),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: path"),
                path,
                request_id,
            ));
        }
    };
    let req_root = match parsed.get("project_root") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 4096 => Some(s.clone()),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: project_root"),
                path,
                request_id,
            ));
        }
    };

    let (settings, _) = match get_owned_conversation_settings(routes, &conv_id, owner_id).await {
        Ok(pair) => pair,
        Err(Ok(berr)) => return Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => {
            return Some(storage_build_failure_response(
                method, &serr, path, request_id,
            ));
        }
    };

    let catalog = cached_overleaf_catalog(routes, principal, &settings).await;
    let overleaf_documents = catalog
        .map(|catalog| cached_overleaf_documents(&settings, &catalog))
        .unwrap_or_default();
    let scan_result = if !overleaf_documents.is_empty()
        && req_root.is_none()
        && paper_references(&settings).is_empty()
    {
        Ok((Vec::new(), Vec::new()))
    } else {
        let scan_settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            scan_local_paper_documents(&scan_settings, req_root.as_deref(), &req_path)
        })
        .await
        .unwrap_or_else(|_| {
            Err(PaperBuildErr::new(
                "discovery_scan",
                "Paper source scan failed; results are incomplete",
            ))
        })
    };

    let (mut documents, mut diagnostics) = match scan_result {
        Ok(pair) => pair,
        Err(berr) => return Some(build_failure_response(method, &berr, path, request_id)),
    };
    let mut selected: Option<Value> = None;
    if let Some(saved) = settings.get("paperDocument") {
        let sel_res: Result<Value, PaperBuildErr> = (|| {
            validate_paper_document_v1(saved)?;
            let saved_obj = saved.as_object().ok_or_else(|| {
                PaperBuildErr::new("selection_stale", "Saved paper selection is unavailable")
            })?;
            if saved_obj.get("source").and_then(Value::as_str) == Some("overleaf") {
                let saved_key = paper_source_binding_key(saved);
                return overleaf_documents
                    .iter()
                    .find(|source| paper_source_binding_key(source) == saved_key)
                    .cloned()
                    .ok_or_else(|| {
                        PaperBuildErr::new(
                            "selection_stale",
                            "Saved Overleaf project is unavailable",
                        )
                    });
            }
            let pr = saved_obj
                .get("project_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let p = saved_obj.get("path").and_then(Value::as_str).unwrap_or("");
            let mf = saved_obj.get("main_file").and_then(Value::as_str);
            validated_local_selection(&settings, pr, p, mf)
        })();
        match sel_res {
            Ok(doc) => selected = Some(doc),
            Err(_) => diagnostics.push(stale_paper_selection_diagnostic()),
        }
    }
    documents.extend(overleaf_documents);

    if !documents.is_empty() {
        let mut rq = Map::new();
        rq.insert("user_id".to_owned(), Value::from(owner_id));
        rq.insert(
            "tenant_id".to_owned(),
            Value::String(crate::routes::tenant_id_str(principal)),
        );
        rq.insert("sources".to_owned(), Value::Array(documents.clone()));
        match routes.query("paper.document.resolve", rq).await {
            Ok(Value::Array(identities)) if identities.len() == documents.len() => {
                for (doc, id_val) in documents.iter_mut().zip(identities) {
                    if let (Some(obj), Some(id_str)) = (doc.as_object_mut(), id_val.as_str()) {
                        if !id_str.is_empty() {
                            obj.insert("document_id".to_owned(), Value::String(id_str.to_owned()));
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        }
    }

    // Offer only Overleaf sources that the document repository can reopen.
    documents.retain(|document| {
        document["source"] != "overleaf"
            || document["document_id"]
                .as_str()
                .is_some_and(|id| is_lower_hex_len(id, 64))
    });

    if let Some(ref sel) = selected {
        if let Some(sel_key) = paper_source_binding_key(sel) {
            let matched = documents
                .iter()
                .find(|d| paper_source_binding_key(d).as_deref() == Some(sel_key.as_str()));
            if sel["source"] == "overleaf" {
                let saved_id = settings
                    .get("paperDocument")
                    .and_then(|saved| saved.get("document_id"));
                selected = matched
                    .filter(|doc| saved_id.is_none_or(|id| doc.get("document_id") == Some(id)))
                    .cloned();
                if selected.is_none() {
                    diagnostics.push(stale_paper_selection_diagnostic());
                }
            } else if let Some(matched) = matched {
                selected = Some(matched.clone());
            }
        }
    } else if !settings.contains_key("paperDocument")
        && documents.len() == 1
        && documents[0]["source"] == "local"
        && diagnostics.is_empty()
    {
        selected = Some(documents[0].clone());
    }

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "documents": documents,
            "selected": selected.unwrap_or(Value::Null),
            "diagnostics": diagnostics,
            "overleaf_servers": [],
        }),
        request_id,
    ))
}
