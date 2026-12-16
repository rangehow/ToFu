//! Paper-centric project detection, showcase overview, quick-switcher list, and
//! authenticated workspace asset serving:
//! - `GET` / `HEAD` `/api/v4/projects/{project_id}/paper-overview`
//! - `GET` / `HEAD` `/api/v4/paper/projects`
//! - `GET` / `HEAD` `/api/v4/paper/project-asset`
//!
//! All handlers enforce owner/tenant authz (`AGENTS.md` Principle 1), refuse
//! symlinks and path escapes via `paper_root_dir` / `paper_safe_path`, execute
//! filesystem and optional git reads inside `spawn_blocking`, and contain zero
//! production `.unwrap()`s.

use super::*;
use crate::routes::{is_personal_deployment, normalize_project_path, projects, router};
use base64::Engine as _;
use http::header::{HeaderName, CONTENT_SECURITY_POLICY, X_CONTENT_TYPE_OPTIONS};
use tofu_paper::project_overview::{
    analyze_paper_project, paper_asset_mime_type, stable_project_id, summarize_paper_project,
    CachedReviewHint, PaperOverviewInput, PaperProjectOverview, PaperProjectSummary,
    RetainedBuildHint,
};

const MAX_PROJECT_ID_CHARS: usize = 4096;
const MAX_ASSET_REL_CHARS: usize = 1024;

#[derive(Clone, Debug)]
struct OwnedProject {
    id: String,
    asset_token: String,
    canon_path: PathBuf,
    display_path: String,
    name: String,
}

fn project_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("project")
        .to_owned()
}

fn decode_project_id_as_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PROJECT_ID_CHARS {
        return None;
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') {
        return Some(trimmed.to_owned());
    }
    // Support URL-safe base64-encoded project paths (`URL_SAFE_NO_PAD` or `URL_SAFE`).
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let clean = text.trim();
    if clean.starts_with('/') || clean.starts_with('~') {
        Some(clean.to_owned())
    } else {
        None
    }
}

async fn collect_owned_project_paths(routes: &NativeRoutes, owner_id: i64) -> Vec<String> {
    let mut raw_paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Recent projects owned by this user.
    let mut recent_q = Map::new();
    recent_q.insert("user_id".to_owned(), Value::from(owner_id));
    if let Ok(Value::Array(items)) = routes.query("project.recent.list", recent_q).await {
        for item in items {
            if let Some(p) = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let norm = normalize_project_path(p);
                if !norm.is_empty() && seen.insert(norm) {
                    raw_paths.push(p.to_owned());
                }
            }
        }
    }

    // 2. Owned coordination bindings (projects visible in `#/world` & Coordinator).
    let mut after_key = String::new();
    loop {
        let Ok(rows) = router::coordination_binding_page_with_limit(
            routes,
            owner_id,
            &after_key,
            router::RECORD_LIST_PROTOCOL_MAX_PAGE,
        )
        .await
        else {
            break;
        };
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for row in &rows {
            if let Some(p) = row
                .get("value")
                .and_then(|v| v.get("projectPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let norm = normalize_project_path(p);
                if !norm.is_empty() && seen.insert(norm) {
                    raw_paths.push(p.to_owned());
                }
            }
        }
        if count < router::RECORD_LIST_PROTOCOL_MAX_PAGE
            || last_key.is_empty()
            || last_key == after_key
        {
            break;
        }
        after_key = last_key;
    }

    raw_paths
}

async fn resolve_owned_projects(routes: &NativeRoutes, owner_id: i64) -> Vec<OwnedProject> {
    let raw_paths = collect_owned_project_paths(routes, owner_id).await;
    crate::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut seen_canon: HashSet<PathBuf> = HashSet::new();
        for raw in raw_paths {
            let Ok(canon) = paper_root_dir(&raw) else {
                continue;
            };
            if !seen_canon.insert(canon.clone()) {
                continue;
            }
            let display_path = canon.to_string_lossy().into_owned();
            let norm = normalize_project_path(&display_path);
            let id = stable_project_id(&norm);
            let name = project_display_name(&canon);
            out.push(OwnedProject {
                asset_token: id.clone(),
                id,
                canon_path: canon,
                display_path,
                name,
            });
        }
        out
    })
    .await
    .unwrap_or_default()
}

async fn resolve_authorized_project(
    routes: &NativeRoutes,
    owner_id: i64,
    project_id_param: &str,
    query_path: Option<&str>,
    method: &Method,
    req_path: &str,
    request_id: &str,
) -> Result<OwnedProject, Response<BoxBody>> {
    let owned = resolve_owned_projects(routes, owner_id).await;

    // 1. Direct match against owned project stable ID.
    let trimmed_id = project_id_param.trim();
    if !trimmed_id.is_empty() && trimmed_id != "by-path" && trimmed_id != "active" {
        if let Some(found) = owned.iter().find(|p| p.id == trimmed_id) {
            return Ok(found.clone());
        }
    }

    // 2. Explicit `?path=...` query or decoded `{project_id}` path.
    let candidate_raw = query_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| decode_project_id_as_path(trimmed_id));

    let Some(raw) = candidate_raw else {
        return Err(v4_not_found(
            method,
            "Project not found",
            req_path,
            request_id,
        ));
    };

    if raw.chars().count() > MAX_PROJECT_ID_CHARS {
        return Err(v4_bad_request(
            method,
            "Project path exceeds maximum length",
            req_path,
            request_id,
        ));
    }

    let raw_clone = raw.clone();
    let resolved = crate::spawn_blocking(move || paper_root_dir(&raw_clone))
        .await
        .map_err(|_| {
            v4_internal_error(method, "Project resolution failed", req_path, request_id)
        })?;

    let canon = match resolved {
        Ok(dir) => dir,
        Err(err) => {
            return Err(v4_not_found(method, &err.message, req_path, request_id));
        }
    };

    if let Some(found) = owned.iter().find(|p| p.canon_path == canon) {
        return Ok(found.clone());
    }

    // Enterprise seam (`AGENTS.md` Principle 1): multi-user deployments require
    // explicit project ownership membership; personal local mode validates the
    // regular local directory via `paper_root_dir` (refusing symlinks).
    // TODO(enterprise): require registered project membership in multi-tenant mode.
    if !is_personal_deployment() {
        return Err(v4_forbidden(
            method,
            "Project is not registered for this owner",
            req_path,
            request_id,
        ));
    }

    let display_path = canon.to_string_lossy().into_owned();
    let norm = normalize_project_path(&display_path);
    let asset_token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&display_path);
    Ok(OwnedProject {
        id: stable_project_id(&norm),
        asset_token,
        name: project_display_name(&canon),
        canon_path: canon,
        display_path,
    })
}

async fn collect_retained_build_hints(
    routes: &NativeRoutes,
    owner_id: i64,
    project_path: &str,
) -> Vec<RetainedBuildHint> {
    let Some(coord_conv_id) =
        projects::coordinator_conversation_id(routes, owner_id, project_path).await
    else {
        return Vec::new();
    };
    let mut q = Map::new();
    q.insert("user_id".to_owned(), Value::from(owner_id));
    q.insert("conversation_id".to_owned(), Value::String(coord_conv_id));
    let Ok(Value::Object(proj)) = routes.query("paper.document.current", q).await else {
        return Vec::new();
    };
    let source = proj
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let main_file = source
        .get("main_file")
        .and_then(Value::as_str)
        .or_else(|| source.get("path").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    if main_file.is_empty() {
        return Vec::new();
    }
    let document_id = proj
        .get("document_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let status = proj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let receipt = proj.get("receipt").and_then(Value::as_object);
    let build_id = receipt
        .and_then(|r| r.get("build_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let compiled_at_ms = receipt
        .and_then(|r| r.get("finished_at_ms").or_else(|| r.get("created_at_ms")))
        .and_then(Value::as_i64);
    let page_count = receipt
        .and_then(|r| r.get("page_count"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    let has_pdf = receipt
        .and_then(|r| r.get("artifacts"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|a| a.get("name").and_then(Value::as_str) == Some("main.pdf"))
        });
    let pdf_url = if has_pdf && !document_id.is_empty() && !build_id.is_empty() {
        Some(format!(
            "/api/v4/paper/builds/{}/{}/artifacts/main.pdf",
            percent_encode_component(&document_id),
            percent_encode_component(&build_id),
        ))
    } else {
        None
    };
    let error_messages = receipt
        .and_then(|r| r.get("diagnostics"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|d| d.get("severity").and_then(Value::as_str) == Some("error"))
                .filter_map(|d| d.get("message").and_then(Value::as_str))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    vec![RetainedBuildHint {
        main_file,
        document_id,
        build_id,
        status,
        pdf_url,
        compiled_at_ms,
        page_count,
        error_messages,
    }]
}

async fn lookup_cached_review_hint(
    routes: &NativeRoutes,
    owner_id: i64,
    overview_pdf_path: Option<&Path>,
    project_root: &Path,
) -> Option<CachedReviewHint> {
    let pdf_path = overview_pdf_path?.to_path_buf();
    let root = project_root.to_path_buf();
    let paper_hash = crate::spawn_blocking(move || {
        let bytes = read_paper_source_bytes(&root, &pdf_path, None).ok()?;
        let (_, text) = tofu_paper::pdf_text::extract_pdf_text(&bytes);
        if text.trim().is_empty() {
            return None;
        }
        Some(paper_text_hash(&text))
    })
    .await
    .ok()??;

    for venue in ["neurips", "iclr", "icml", "acl", "emnlp", "cvpr", "generic"] {
        let lang_key = format!("review:{venue}:en");
        let mut q = Map::new();
        q.insert("user_id".to_owned(), Value::from(owner_id));
        q.insert("paper_hash".to_owned(), Value::String(paper_hash.clone()));
        q.insert("lang".to_owned(), Value::String(lang_key));
        if let Ok(Value::Object(row)) = routes.query("paper.report.get", q).await {
            if let Some(body) = row
                .get("content")
                .or_else(|| row.get("report"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(CachedReviewHint {
                    venue: Some(venue.to_ascii_uppercase()),
                    review_body: body.to_owned(),
                });
            }
        }
    }
    None
}

fn asset_url_prefix_for(project: &OwnedProject) -> String {
    let encoded_proj = percent_encode_component(&project.asset_token);
    format!("/api/v4/paper/project-asset?project={encoded_proj}&file=")
}

pub(super) async fn handle_project_paper_overview(
    routes: &NativeRoutes,
    project_id_param: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Project not found", path, request_id);
    }

    let query_path = query_param(query, "path");
    let project = match resolve_authorized_project(
        routes,
        owner_id,
        project_id_param,
        query_path.as_deref(),
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let retained_builds =
        collect_retained_build_hints(routes, owner_id, &project.display_path).await;
    let now_ms = now_millis();
    let asset_url_prefix = asset_url_prefix_for(&project);

    let input = PaperOverviewInput {
        project_id: project.id.clone(),
        project_path: project.canon_path.clone(),
        project_name: project.name.clone(),
        asset_url_prefix: asset_url_prefix.clone(),
        retained_builds: retained_builds.clone(),
        cached_review: None,
        now_ms,
    };

    let first_pass = match crate::spawn_blocking(move || analyze_paper_project(&input)).await {
        Ok(ov) => ov,
        Err(_) => {
            return v4_internal_error(method, "Paper project analysis failed", path, request_id);
        }
    };

    // If a primary PDF exists and no local review receipt was found, check cached Paper Mode reviews.
    let overview: PaperProjectOverview = if let Some(primary) = first_pass.manuscripts.first() {
        if primary.check_health.review_score.is_none() {
            let primary_pdf = primary
                .pdf_rel_path
                .as_deref()
                .map(|rel| project.canon_path.join(rel));
            if let Some(review_hint) = lookup_cached_review_hint(
                routes,
                owner_id,
                primary_pdf.as_deref(),
                &project.canon_path,
            )
            .await
            {
                let enriched_input = PaperOverviewInput {
                    project_id: project.id.clone(),
                    project_path: project.canon_path.clone(),
                    project_name: project.name.clone(),
                    asset_url_prefix,
                    retained_builds,
                    cached_review: Some(review_hint),
                    now_ms,
                };
                crate::spawn_blocking(move || analyze_paper_project(&enriched_input))
                    .await
                    .unwrap_or(first_pass)
            } else {
                first_pass
            }
        } else {
            first_pass
        }
    } else {
        first_pass
    };

    let Ok(payload) = serde_json::to_value(&overview) else {
        return v4_internal_error(
            method,
            "Failed to serialize paper overview",
            path,
            request_id,
        );
    };
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_paper_projects_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_conditional_read_response(
            method,
            headers,
            &json!({ "projects": [] }),
            request_id,
        );
    }

    let owned = resolve_owned_projects(routes, owner_id).await;
    let now_ms = now_millis();

    let summaries: Vec<PaperProjectSummary> = crate::spawn_blocking(move || {
        let mut out = Vec::new();
        for project in owned {
            let input = PaperOverviewInput {
                project_id: project.id.clone(),
                project_path: project.canon_path.clone(),
                project_name: project.name.clone(),
                asset_url_prefix: asset_url_prefix_for(&project),
                retained_builds: Vec::new(),
                cached_review: None,
                now_ms,
            };
            let overview = analyze_paper_project(&input);
            if let Some(summary) = summarize_paper_project(&overview) {
                out.push(summary);
            }
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.compiled_at_ms.unwrap_or(0)));
        out
    })
    .await
    .unwrap_or_default();

    let payload = json!({ "projects": summaries });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_paper_project_asset(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Paper asset not found", path, request_id);
    }

    let project_param = query_param(query, "project").unwrap_or_default();
    let path_param = query_param(query, "path");
    let Some(rel_file) = query_param(query, "file")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.chars().count() <= MAX_ASSET_REL_CHARS)
    else {
        return v4_bad_request(method, "file query parameter is required", path, request_id);
    };

    let Some(content_type) = paper_asset_mime_type(&rel_file) else {
        return v4_forbidden(
            method,
            "Asset file type is not allowed for paper previews",
            path,
            request_id,
        );
    };

    let project = match resolve_authorized_project(
        routes,
        owner_id,
        &project_param,
        path_param.as_deref(),
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let root_clone = project.canon_path.clone();
    let rel_clone = rel_file.clone();
    let safe_target = match crate::spawn_blocking(move || {
        let target = paper_safe_path(&root_clone, &rel_clone)?;
        let meta = std::fs::symlink_metadata(&target)
            .map_err(|_| PaperBuildErr::new("source_path", "Paper asset is unavailable"))?;
        if !meta.file_type().is_file() {
            return Err(PaperBuildErr::new(
                "source_path",
                "Paper asset must be a regular file",
            ));
        }
        Ok(target)
    })
    .await
    {
        Ok(Ok(target)) => target,
        Ok(Err(err)) => {
            return v4_not_found(method, &err.message, path, request_id);
        }
        Err(_) => {
            return v4_internal_error(method, "Failed to resolve paper asset", path, request_id);
        }
    };

    let mut extra_headers: Vec<(HeaderName, HeaderValue)> =
        vec![(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))];
    if content_type == "image/svg+xml" {
        extra_headers.push((CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox")));
    }

    serve_conditional_file(
        method,
        headers,
        &safe_target,
        content_type,
        "private, no-cache",
        &extra_headers,
        "Paper asset not found",
        path,
        request_id,
    )
    .await
}
