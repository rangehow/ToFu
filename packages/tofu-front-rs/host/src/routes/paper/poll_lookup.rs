//! Paper background-task poll, abort, PDF translate status, and artifact lookup handlers.

use super::*;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;

// ── Wave 6 Paper Poll/Abort/Lookup, PDF Translate Status & SyncTeX/Layout ──

pub(crate) async fn handle_paper_poll_idle(
    routes: &NativeRoutes,
    require_task_id: bool,
    not_found_msg: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tid = query_param(query, "task_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if require_task_id && tid.is_empty() {
        return Some(v4_bad_request(method, "task_id required", path, request_id));
    }
    if !tid.is_empty() {
        if let Some(task) = crate::routes::paper_pipeline::get_paper_task(
            routes,
            owner_id,
            &crate::routes::tenant_id_str(principal),
            &tid,
        )
        .await
        {
            return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
        }
    }
    Some(v4_not_found(method, not_found_msg, path, request_id))
}

pub(super) async fn handle_paper_task_stop(
    routes: &NativeRoutes,
    kind: crate::routes::paper_pipeline::CancellablePaperKind,
    task_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use crate::routes::paper_pipeline::{stop_paper_task, CancellablePaperKind, PaperTaskStop};
    if *method != Method::POST {
        return None;
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = crate::routes::tenant_id_str(principal);
    let (terminal, unavailable) = match kind {
        CancellablePaperKind::Report => (
            "Paper report has already finished",
            "Paper report stop could not be confirmed",
        ),
        CancellablePaperKind::Podcast => (
            "Paper podcast can no longer be stopped",
            "Paper podcast stop could not be confirmed",
        ),
    };
    Some(
        match stop_paper_task(routes, owner_id, &tenant, task_id, kind).await {
            PaperTaskStop::Confirmed => v4_json_response(
                method,
                StatusCode::OK,
                &json!({"aborted":true,"task_id":task_id}),
                request_id,
            ),
            PaperTaskStop::NotFound => v4_not_found(method, "not_found", path, request_id),
            PaperTaskStop::Terminal => crate::routes::v4_status_problem(
                method,
                StatusCode::CONFLICT,
                terminal,
                path,
                request_id,
            ),
            PaperTaskStop::Unavailable => crate::routes::v4_status_problem(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                unavailable,
                path,
                request_id,
            ),
        },
    )
}

pub(super) async fn handle_paper_abort_idle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = crate::routes::tenant_id_str(principal);
    if let Some(seg) = path.rsplit('/').next().filter(|s| !s.is_empty()) {
        if crate::routes::paper_pipeline::abort_paper_task(routes, owner_id, &tenant, seg).await {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "aborted": true, "task_id": seg }),
                request_id,
            ));
        }
    }
    Some(v4_not_found(method, "not_found", path, request_id))
}

pub(super) async fn handle_translate_pdf_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(crate::routes::tenant_id_str(principal)),
    );
    let row = match routes.query("model_routing.get", payload).await {
        Ok(val) => val,
        Err(error) => {
            return Some(v4_storage_problem(method, &error, path, request_id, false));
        }
    };
    let has_non_empty = |doc: &Map<String, Value>, key: &str| match doc.get(key) {
        Some(Value::Array(arr)) => !arr.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Null) | None => false,
        _ => true,
    };
    let has_providers = row
        .as_object()
        .and_then(|obj| obj.get("document"))
        .and_then(Value::as_object)
        .is_some_and(|doc| {
            has_non_empty(doc, "providers")
                || has_non_empty(doc, "connections")
                || has_non_empty(doc, "deployments")
                || has_non_empty(doc, "accesses")
        });
    if has_providers {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "ok": true,
                "configured": true,
                "reason": "",
            }),
            request_id,
        ));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "ok": true,
            "configured": false,
            "reason": "no_text_model_transport",
        }),
        request_id,
    ))
}

pub(super) fn handle_translate_lookup(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["lang", "paper_hash"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if phash.is_empty() || lang.is_empty() {
        return Some(v4_bad_request(
            method,
            "paper_hash and lang required",
            path,
            request_id,
        ));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"ok": false}),
        request_id,
    ))
}

async fn paper_has_any_report(routes: &NativeRoutes, owner_id: i64, phash: &str) -> bool {
    for lang in ["zh", "en"] {
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("paper_hash".to_owned(), Value::String(phash.to_owned()));
        payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
        if let Ok(Value::Object(row)) = routes.query("paper.report.get", payload).await {
            if row
                .get("report")
                .and_then(Value::as_str)
                .is_some_and(|r| !r.is_empty())
            {
                return true;
            }
        }
    }
    false
}

pub(super) async fn handle_report_lookup(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["include_cache", "lang", "paper_hash", "paper_text"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("en")
        .to_owned();
    let include_cache = parsed.get("include_cache").and_then(Value::as_bool) == Some(true);
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !include_cache || paper_text.is_empty() {
            return Some(v4_bad_request(
                method,
                "paper_hash required",
                path,
                request_id,
            ));
        }
        phash = paper_text_hash(paper_text);
    }
    let tenant = crate::routes::tenant_id_str(principal);
    if let Some(task) = crate::routes::paper_pipeline::lookup_paper_report_task(
        routes,
        owner_id,
        &tenant,
        &phash,
        &lang,
        include_cache,
    )
    .await
    {
        return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
    }
    if include_cache {
        let fallback_lang = match lang.as_str() {
            "en" => Some("zh"),
            "zh" => Some("en"),
            _ => None,
        };
        if let Some(report) =
            reopen_paper_report(routes, owner_id, &phash, &lang, fallback_lang).await
        {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &report,
                request_id,
            ));
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"ok": false}),
        request_id,
    ))
}

pub(super) async fn handle_podcast_lookup(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if !phash.is_empty() && !is_safe_hash_dir(&phash) {
        phash.clear();
    }
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !paper_text.is_empty() {
            phash = paper_text_hash(paper_text);
        }
    }
    if phash.is_empty() {
        return Some(v4_bad_request(
            method,
            "paper_hash or paper_text required",
            path,
            request_id,
        ));
    }
    let mode = parsed
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("short");
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("zh");
    if mode != "short" && mode != "full" {
        return Some(v4_bad_request(
            method,
            &format!("unknown mode: {mode}"),
            path,
            request_id,
        ));
    }
    if lang != "zh" && lang != "en" {
        return Some(v4_bad_request(
            method,
            &format!("unsupported lang: {lang}"),
            path,
            request_id,
        ));
    }
    let voice = parsed
        .get("voice")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|voice| !voice.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| podcast_default_voice(routes));
    if let Some(task) = crate::routes::paper_pipeline::podcast::find_live(
        routes,
        owner_id,
        &crate::routes::tenant_id_str(principal),
        &phash,
        mode,
        lang,
        &voice,
    )
    .await
    {
        return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
    }
    let raw = match routes
        .query(
            "paper.podcast.get",
            Map::from_iter([
                ("user_id".into(), json!(owner_id)),
                ("paper_hash".into(), json!(phash)),
                ("mode".into(), json!(mode)),
                ("lang".into(), json!(lang)),
                ("voice".into(), json!(voice)),
            ]),
        )
        .await
    {
        Ok(row) => row,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let status = raw["status"].as_str().unwrap_or("");
    let reply = if let Some(row) = raw
        .as_object()
        .filter(|_| matches!(status, "done" | "script_only"))
    {
        let mut data = cached_podcast_view(routes, owner_id, &phash, mode, lang, &voice, row);
        data["found"] = json!(true);
        data["cached"] = json!(true);
        data["status"] = json!(status);
        data["model"] = json!(row.get("model").and_then(Value::as_str).unwrap_or(""));
        data
    } else {
        let mut report_available = false;
        for report_lang in ["en", "zh"] {
            let report = routes
                .query(
                    "paper.report.reopen",
                    Map::from_iter([
                        ("user_id".into(), json!(owner_id)),
                        ("paper_hash".into(), json!(phash)),
                        ("preferred_lang".into(), json!(report_lang)),
                    ]),
                )
                .await;
            match report {
                Ok(row)
                    if row["report"]["report"]
                        .as_str()
                        .is_some_and(|body| !body.is_empty()) =>
                {
                    report_available = true;
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false))
                }
            }
        }
        if status == "interrupted" {
            json!({"found":true,"interrupted":true,"report_available":report_available})
        } else {
            let tenant = crate::routes::tenant_id_str(principal);
            match podcast_tts_models(routes, owner_id, &tenant).await {
                Ok(models) => {
                    json!({"found":false,"report_available":report_available,"tts_available":!models.is_empty()})
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false))
                }
            }
        }
    };
    Some(v4_json_response(method, StatusCode::OK, &reply, request_id))
}

fn find_disk_video_job(jobs_dir: &Path, phash: &str, owner_id: i64) -> Option<Value> {
    let Ok(entries) = std::fs::read_dir(jobs_dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let manifest_path = entry.path().join("job.json");
        let Ok(text) = read_regular_nofollow_to_string_bounded(
            &manifest_path,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) else {
            continue;
        };
        let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if m.get("paper_hash").and_then(Value::as_str) == Some(phash)
            && m.get("user_id").and_then(Value::as_i64) == Some(owner_id)
        {
            return Some(Value::Object(m));
        }
    }
    None
}

pub(super) async fn handle_video_lookup(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let phash = query_param(query, "paper_hash")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if phash.is_empty() {
        return Some(v4_bad_request(
            method,
            "paper_hash is required",
            path,
            request_id,
        ));
    }
    if let Some(task) = crate::routes::paper_pipeline::lookup_paper_task(
        routes,
        owner_id,
        &crate::routes::tenant_id_str(principal),
        "video",
        &phash,
    )
    .await
    {
        return Some(v4_conditional_read_response(
            method, headers, &task, request_id,
        ));
    }

    // Check on-disk motion_videos/jobs/*/job.json for any matching owner manifest.
    let motion_dir = std::env::var("TOFU_MOTION_VIDEO_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| routes.data_dir().join("motion_videos"));
    let jobs_dir = motion_dir.join("jobs");
    let phash_check = phash.clone();
    let disk_match =
        crate::spawn_blocking(move || find_disk_video_job(&jobs_dir, &phash_check, owner_id))
            .await
            .unwrap_or(None);
    if let Some(job) = disk_match {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "ok": true,
                "found": true,
                "job": job,
                "report_available": paper_has_any_report(routes, owner_id, &phash).await,
            }),
            request_id,
        ));
    }

    let has_rep = paper_has_any_report(routes, owner_id, &phash).await;
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "ok": true,
            "found": false,
            "report_available": has_rep,
        }),
        request_id,
    ))
}

pub(super) async fn handle_recommend_abort(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["task_id"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let tid = parsed
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if tid.is_empty() {
        return Some(v4_bad_request(method, "task_id required", path, request_id));
    }
    let tenant = crate::routes::tenant_id_str(principal);
    if crate::routes::paper_pipeline::abort_paper_task(routes, owner_id, &tenant, tid).await {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "aborted": true, "task_id": tid }),
            request_id,
        ));
    }
    Some(v4_not_found(method, "task not found", path, request_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_disk_video_job_scopes_owner_and_rejects_symlink_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = tmp.path().join("jobs");
        let j_ok = jobs.join("ok");
        let j_big = jobs.join("big");
        let j_link = jobs.join("link");
        let j_fifo = jobs.join("fifo");
        for d in [&j_ok, &j_big, &j_link, &j_fifo] {
            std::fs::create_dir_all(d).unwrap();
        }
        let phash = "abcdef0123456789";

        std::fs::write(
            j_ok.join("job.json"),
            json!({"id":"j1","paper_hash":phash,"user_id":7}).to_string(),
        )
        .unwrap();
        assert!(find_disk_video_job(&jobs, phash, 7).is_some());
        assert!(find_disk_video_job(&jobs, phash, 8).is_none());

        let prefix = r#"{"id":"big","paper_hash":"h_big","user_id":7,"pad":""#;
        let suffix = r#""}"#;
        std::fs::write(
            j_big.join("job.json"),
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        assert!(find_disk_video_job(&jobs, "h_big", 7).is_none());

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside_job.json");
            std::fs::write(
                &outside,
                json!({"id":"sym","paper_hash":"h_sym","user_id":7}).to_string(),
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside, j_link.join("job.json")).unwrap();
            assert!(find_disk_video_job(&jobs, "h_sym", 7).is_none());

            let fifo = j_fifo.join("job.json");
            crate::test_fs_helpers::make_fifo(&fifo);
            let jobs_clone = jobs.clone();
            let got = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo,
                false,
                "find_disk_video_job FIFO",
                move || find_disk_video_job(&jobs_clone, "h_fifo", 7),
            );
            assert!(got.is_none());
        }
    }
}
