//! Paper document validation, Overleaf management, research open, and reading-state handlers.

use super::*;

// ── Wave 5 Podcast Status, Report Export & Paper Builds / Documents ──

pub(super) fn is_lower_hex_len(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn paper_document_tenant_matches(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
) -> bool {
    principal
        .and_then(|principal| principal.tenant_id.as_deref())
        .is_none_or(|tenant| {
            routes
                .store
                .bound_tofudb_tenant()
                .is_some_and(|bound_tenant| tenant == bound_tenant.to_string())
        })
}

#[allow(clippy::result_large_err)]
pub(super) fn require_tasks_scope(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("tasks") {
        return Err(v4_forbidden(
            method,
            "Missing required scope: tasks",
            path,
            request_id,
        ));
    }
    Ok(owner_id)
}

#[derive(Debug, Clone)]
pub(super) struct PaperBuildErr {
    pub(super) code: &'static str,
    pub(super) message: String,
}

impl PaperBuildErr {
    pub(super) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub(super) fn build_failure_response(
    method: &Method,
    err: &PaperBuildErr,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = match err.code {
        "document_not_found" | "build_not_found" | "proposal_not_found" => StatusCode::NOT_FOUND,
        "build_busy"
        | "cache_busy"
        | "cache_limit"
        | "build_stopped"
        | "desktop_unavailable"
        | "overleaf_timeout"
        | "overleaf_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "desktop_capability" | "overleaf_capability" | "source_conflict" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };
    v4_problem_with_code(method, status, err.code, &err.message, path, request_id)
}

pub(super) fn storage_build_failure_response(
    method: &Method,
    err: &RouteStorageError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = match err.code.as_str() {
        "database_not_found" => StatusCode::NOT_FOUND,
        "database_forbidden" => StatusCode::FORBIDDEN,
        "database_conflict" => StatusCode::CONFLICT,
        "database_validation" | "database_invalid_payload" => StatusCode::BAD_REQUEST,
        "database_busy"
        | "database_timeout"
        | "database_unavailable"
        | "database_closed"
        | "database_overloaded" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        return crate::routes::v4_internal_error(method, "Internal server error", path, request_id);
    }
    v4_problem_with_code(method, status, &err.code, &err.message, path, request_id)
}

// ── Paper Documents & Retained Builds Helpers ─────────────────────────

fn validate_overleaf_source_entry(val: &Value) -> Result<(String, String), PaperBuildErr> {
    let Some(obj) = val.as_object() else {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperOverleafSourceV1",
        ));
    };
    if obj.len() != 4 {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperOverleafSourceV1",
        ));
    }
    let project_id = obj
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 24))
        .ok_or_else(|| {
            PaperBuildErr::new("build_contract", "Invalid paper build field: project_id")
        })?;
    let mcp_server = obj
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
        .ok_or_else(|| {
            PaperBuildErr::new("build_contract", "Invalid paper build field: mcp_server")
        })?;
    match obj.get("main_file") {
        Some(Value::Null) => {}
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 512 => {
            if validate_overleaf_main_file(s).is_err() {
                return Err(PaperBuildErr::new(
                    "overleaf_binding",
                    "Invalid Overleaf main document selection",
                ));
            }
        }
        _ => {
            return Err(PaperBuildErr::new(
                "build_contract",
                "Invalid paper build field: main_file",
            ));
        }
    }
    let caps = obj
        .get("capabilities")
        .and_then(Value::as_object)
        .filter(|c| c.len() == 3)
        .ok_or_else(|| {
            PaperBuildErr::new("build_contract", "Invalid paper build field: capabilities")
        })?;
    for role in ["build", "read", "release"] {
        let cap = caps
            .get(role)
            .and_then(Value::as_object)
            .filter(|c| c.len() == 2)
            .ok_or_else(|| {
                PaperBuildErr::new(
                    "build_contract",
                    format!("Invalid paper build field: capabilities.{role}"),
                )
            })?;
        let name_ok = cap
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 512);
        let hash_ok = cap
            .get("contract_hash")
            .and_then(Value::as_str)
            .is_some_and(|s| is_lower_hex_len(s, 64));
        if !name_ok || !hash_ok {
            return Err(PaperBuildErr::new(
                "build_contract",
                format!("Invalid paper build field: capabilities.{role}"),
            ));
        }
    }
    Ok((mcp_server.to_owned(), project_id.to_owned()))
}

pub(super) fn validate_overleaf_main_file(raw: &str) -> Result<String, PaperBuildErr> {
    if raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.chars().any(|c| (c as u32) < 32)
    {
        return Err(PaperBuildErr::new(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(PaperBuildErr::new(
                "overleaf_main_file",
                "Choose a relative Overleaf main document",
            ));
        }
        parts.push(seg);
    }
    let norm = parts.join("/");
    let low = norm.to_ascii_lowercase();
    if !low.ends_with(".tex") && !low.ends_with(".ltx") {
        return Err(PaperBuildErr::new(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    }
    Ok(norm)
}

fn validate_overleaf_sources_list(
    settings: &Map<String, Value>,
) -> Result<Vec<Value>, PaperBuildErr> {
    let values = match settings.get("paperOverleafSources") {
        None => return Ok(Vec::new()),
        Some(Value::Array(arr)) if arr.len() <= PAPER_OVERLEAF_SOURCES_LIMIT => arr,
        _ => {
            return Err(PaperBuildErr::new(
                "overleaf_binding",
                "Invalid Overleaf project selections",
            ));
        }
    };
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(values.len());
    for entry in values {
        let key = validate_overleaf_source_entry(entry)?;
        if !seen.insert(key) {
            return Err(PaperBuildErr::new(
                "overleaf_binding",
                "Duplicate Overleaf project selection",
            ));
        }
        out.push(entry.clone());
    }
    Ok(out)
}

pub(super) async fn get_owned_conversation_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
) -> Result<(Map<String, Value>, i64), Result<PaperBuildErr, RouteStorageError>> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let raw = routes
        .query("conversation.get", payload)
        .await
        .map_err(Err)?;
    let Some(conv) = raw.as_object() else {
        return Err(Ok(PaperBuildErr::new(
            "document_not_found",
            "Paper conversation is unavailable",
        )));
    };
    let meta = conv
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(conv);
    let settings = meta
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let settings_version = meta
        .get("settingsVersion")
        .or_else(|| meta.get("settings_version"))
        .or_else(|| meta.get("rev"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok((settings, settings_version))
}

pub(super) async fn cas_update_conv_settings<F>(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
    mut mutate: F,
) -> Result<Option<Map<String, Value>>, Result<PaperBuildErr, RouteStorageError>>
where
    F: FnMut(&mut Map<String, Value>) -> Result<(), PaperBuildErr>,
{
    for _ in 0..4 {
        let mut get_payload = Map::new();
        get_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        get_payload.insert("user_id".to_owned(), Value::from(owner_id));
        get_payload.insert("derive_messages".to_owned(), Value::Bool(false));
        let raw = routes
            .query("conversation.get", get_payload)
            .await
            .map_err(Err)?;
        let Some(conv) = raw.as_object() else {
            return Ok(None);
        };
        let meta = conv
            .get("metadata")
            .and_then(Value::as_object)
            .unwrap_or(conv);
        let original_settings = meta
            .get("settings")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut settings = original_settings.clone();
        mutate(&mut settings).map_err(Ok)?;
        let cmd_id = format!(
            "conversation.settings.update:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let mut upd = Map::new();
        upd.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        upd.insert("user_id".to_owned(), Value::from(owner_id));
        upd.insert("updates".to_owned(), Value::Object(settings.clone()));
        upd.insert("replace".to_owned(), Value::Bool(true));
        upd.insert(
            "expected_settings".to_owned(),
            Value::Object(original_settings),
        );
        match routes
            .command("conversation.settings.update", upd, Some(cmd_id))
            .await
        {
            Ok(Value::Object(res)) => {
                if res.get("missing").and_then(Value::as_bool) == Some(true) {
                    return Ok(None);
                }
                if res.get("applied").and_then(Value::as_bool) == Some(false)
                    || res.get("updated").and_then(Value::as_bool) == Some(false)
                {
                    continue;
                }
                let final_settings = res
                    .get("settings")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or(settings);
                return Ok(Some(final_settings));
            }
            Ok(Value::Null) => return Ok(None),
            Ok(_) => return Ok(Some(settings)),
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) if err.code == "database_not_found" => return Ok(None),
            Err(err) => return Err(Err(err)),
        }
    }
    Ok(None)
}

pub(super) fn paper_references(settings: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(p) = settings.get("projectPath").and_then(Value::as_str) {
        if !p.trim().is_empty() && seen.insert(p.to_owned()) {
            out.push(p.to_owned());
        }
    }
    if let Some(arr) = settings.get("projectPaths").and_then(Value::as_array) {
        for v in arr {
            if let Some(p) = v.as_str() {
                if !p.trim().is_empty() && seen.insert(p.to_owned()) {
                    out.push(p.to_owned());
                }
            }
        }
    }
    out
}

fn expand_user_path(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

pub(super) fn paper_root_dir(reference: &str) -> Result<PathBuf, PaperBuildErr> {
    if reference.starts_with("remote:") {
        return Err(PaperBuildErr::new(
            "desktop_unavailable",
            "Remote document discovery is unavailable; no host fallback",
        ));
    }
    let expanded = expand_user_path(reference);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    // Lexical normalization without resolving symlinks so ancestor symlink check works.
    let mut norm = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            other => norm.push(other.as_os_str()),
        }
    }
    let mut probe = norm.as_path();
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(probe) {
            if meta.file_type().is_symlink() {
                return Err(PaperBuildErr::new(
                    "source_path",
                    "Paper discovery requires a regular project root",
                ));
            }
        }
        match probe.parent() {
            Some(p) if p != probe => probe = p,
            _ => break,
        }
    }
    let resolved = std::fs::canonicalize(&norm).map_err(|_| {
        PaperBuildErr::new("project_root", "Paper project directory is unavailable")
    })?;
    if !resolved.is_dir() {
        return Err(PaperBuildErr::new(
            "project_root",
            "Paper project directory is unavailable",
        ));
    }
    Ok(resolved)
}

pub(super) fn paper_safe_path(root: &Path, raw: &str) -> Result<PathBuf, PaperBuildErr> {
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return Err(PaperBuildErr::new(
            "source_path",
            "Choose a relative path inside the owned root",
        ));
    }
    let mut candidate = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PaperBuildErr::new(
                    "source_path",
                    "Choose a relative path inside the owned root",
                ));
            }
            Component::CurDir => continue,
            Component::Normal(seg) => {
                candidate.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                    if meta.file_type().is_symlink() {
                        return Err(PaperBuildErr::new(
                            "source_path",
                            "Paper discovery does not follow symlinks",
                        ));
                    }
                }
            }
        }
    }
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|_| PaperBuildErr::new("source_path", "Paper source is unavailable"))?;
    if !resolved.starts_with(root) {
        return Err(PaperBuildErr::new(
            "source_path",
            "Paper source is outside the owned root",
        ));
    }
    Ok(candidate)
}

pub(super) fn path_to_posix_rel(root: &Path, target: &Path) -> Result<String, PaperBuildErr> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| PaperBuildErr::new("source_path", "Paper source is outside the owned root"))?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(s) = comp {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    Ok(if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    })
}

pub(super) fn read_paper_source_bytes(
    root: &Path,
    target: &Path,
    byte_limit: Option<usize>,
) -> Result<Vec<u8>, PaperBuildErr> {
    let canon_root = std::fs::canonicalize(root).map_err(|_| {
        PaperBuildErr::new("source_path", "Source must exist inside the project root")
    })?;
    let canon_target = std::fs::canonicalize(target).map_err(|_| {
        PaperBuildErr::new("source_path", "Source must exist inside the project root")
    })?;
    if !canon_target.starts_with(&canon_root) {
        return Err(PaperBuildErr::new(
            "source_path",
            "Source must exist inside the project root",
        ));
    }
    let rel = canon_target.strip_prefix(&canon_root).map_err(|_| {
        PaperBuildErr::new("source_path", "Source must exist inside the project root")
    })?;
    let mut cur = canon_root.clone();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
                PaperBuildErr::new("source_path", "Cannot read paper source safely")
            })?;
            if meta.file_type().is_symlink() {
                return Err(PaperBuildErr::new(
                    "source_path",
                    "Cannot read paper source safely",
                ));
            }
        }
    }
    let meta = std::fs::symlink_metadata(&canon_target)
        .map_err(|_| PaperBuildErr::new("source_path", "Cannot read paper source safely"))?;
    if !meta.file_type().is_file() {
        return Err(PaperBuildErr::new(
            "source_path",
            "Paper inputs must be regular files",
        ));
    }
    if let Some(lim) = byte_limit {
        if meta.len() > lim as u64 {
            return Err(PaperBuildErr::new(
                "source_limit",
                "Paper input exceeds the file byte limit",
            ));
        }
    }
    let data = std::fs::read(&canon_target)
        .map_err(|_| PaperBuildErr::new("source_path", "Cannot read paper source safely"))?;
    if let Some(lim) = byte_limit {
        if data.len() > lim {
            return Err(PaperBuildErr::new(
                "source_limit",
                "Paper input exceeds the file byte limit",
            ));
        }
    }
    Ok(data)
}

pub(super) fn tex_contains_documentclass(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let mut stripped = String::with_capacity(text.len());
    for line in text.lines() {
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = i;
                break;
            }
        }
        stripped.push_str(&line[..cut]);
        stripped.push('\n');
    }
    let bytes = stripped.as_bytes();
    let needle = b"\\documentclass";
    let mut pos = 0;
    while let Some(idx) = stripped[pos..].find("\\documentclass") {
        let mut cursor = pos + idx + needle.len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'[' {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor] != b']' {
                cursor += 1;
            }
            if cursor >= bytes.len() {
                break;
            }
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
        }
        if cursor < bytes.len() && bytes[cursor] == b'{' {
            return true;
        }
        pos = pos + idx + needle.len();
    }
    false
}

fn is_tex_file_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tex") || ext.eq_ignore_ascii_case("ltx"))
}

pub(super) fn scan_local_paper_documents(
    settings: &Map<String, Value>,
    requested_root: Option<&str>,
    requested_path: &str,
) -> Result<(Vec<Value>, Vec<Value>), PaperBuildErr> {
    let references = paper_references(settings);
    if let Some(req) = requested_root {
        if !references.iter().any(|r| r == req) {
            return Err(PaperBuildErr::new(
                "project_root",
                "Paper project is outside this conversation",
            ));
        }
    }
    let active_refs: Vec<String> = match requested_root {
        Some(req) => vec![req.to_owned()],
        None => references,
    };
    let mut documents = Vec::new();
    let mut diagnostics = Vec::new();

    for reference in &active_refs {
        let scan_res = (|| -> Result<(), PaperBuildErr> {
            let root = paper_root_dir(reference)?;
            let start = paper_safe_path(&root, requested_path)?;
            let mut pending = vec![start];
            while let Some(item) = pending.pop() {
                let rel_str = path_to_posix_rel(&root, &item)?;
                let current = paper_safe_path(&root, &rel_str)?;
                if current.is_dir() {
                    let entries = std::fs::read_dir(&current).map_err(|_| {
                        PaperBuildErr::new(
                            "discovery_scan",
                            "Paper source scan failed; results are incomplete",
                        )
                    })?;
                    for entry_res in entries {
                        let entry = entry_res.map_err(|_| {
                            PaperBuildErr::new(
                                "discovery_scan",
                                "Paper source scan failed; results are incomplete",
                            )
                        })?;
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with('.')
                            || PAPER_DISCOVERY_SKIP_DIRS.contains(&name.as_str())
                        {
                            continue;
                        }
                        let ft = entry.file_type().map_err(|_| {
                            PaperBuildErr::new(
                                "discovery_scan",
                                "Paper source scan failed; results are incomplete",
                            )
                        })?;
                        if ft.is_symlink() {
                            return Err(PaperBuildErr::new(
                                "source_path",
                                "Document scan encountered a symlink; scan is incomplete",
                            ));
                        }
                        let child_path = entry.path();
                        if ft.is_dir() {
                            pending.push(child_path);
                        } else if is_tex_file_path(&child_path) {
                            let bytes = read_paper_source_bytes(&root, &child_path, None)?;
                            if tex_contains_documentclass(&bytes) {
                                let rel = path_to_posix_rel(&root, &child_path)?;
                                documents.push(json!({
                                    "source": "local",
                                    "path": rel,
                                    "project_root": reference,
                                    "main_file": rel,
                                    "label": rel,
                                }));
                            }
                        }
                    }
                } else if is_tex_file_path(&current) {
                    let bytes = read_paper_source_bytes(&root, &current, None)?;
                    if tex_contains_documentclass(&bytes) {
                        let rel = path_to_posix_rel(&root, &current)?;
                        documents.push(json!({
                            "source": "local",
                            "path": rel,
                            "project_root": reference,
                            "main_file": rel,
                            "label": rel,
                        }));
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = scan_res {
            diagnostics.push(json!({
                "severity": "warning",
                "code": err.code,
                "message": err.message,
                "file": "",
                "line": Value::Null,
            }));
        }
    }
    if active_refs.is_empty() {
        diagnostics.push(json!({
            "severity": "warning",
            "code": "project_root",
            "message": "Choose a project directory for this conversation",
            "file": "",
            "line": Value::Null,
        }));
    }
    documents.sort_by(|a, b| {
        let ka = (
            a.get("project_root").and_then(Value::as_str).unwrap_or(""),
            a.get("path").and_then(Value::as_str).unwrap_or(""),
        );
        let kb = (
            b.get("project_root").and_then(Value::as_str).unwrap_or(""),
            b.get("path").and_then(Value::as_str).unwrap_or(""),
        );
        ka.cmp(&kb)
    });
    Ok((documents, diagnostics))
}

pub(super) fn validated_local_selection(
    settings: &Map<String, Value>,
    project_root: &str,
    rel_path: &str,
    main_file: Option<&str>,
) -> Result<Value, PaperBuildErr> {
    if !paper_references(settings).iter().any(|r| r == project_root) {
        return Err(PaperBuildErr::new(
            "project_root",
            "Paper project is outside this conversation",
        ));
    }
    let root = paper_root_dir(project_root)?;
    let mut target = paper_safe_path(&root, rel_path)?;
    if let Some(main) = main_file {
        let candidate = paper_safe_path(&root, main)?;
        if candidate != target && (!target.is_dir() || !candidate.starts_with(&target)) {
            return Err(PaperBuildErr::new(
                "main_file",
                "Main file must belong to the selected path",
            ));
        }
        target = candidate;
    }
    let rel = path_to_posix_rel(&root, &target)?;
    let (documents, diagnostics) = scan_local_paper_documents(settings, Some(project_root), &rel)?;
    if let Some(first_diag) = diagnostics.first() {
        let code_str = first_diag
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("source_path");
        let code: &'static str = match code_str {
            "desktop_unavailable" => "desktop_unavailable",
            "project_root" => "project_root",
            "discovery_scan" => "discovery_scan",
            "source_limit" => "source_limit",
            _ => "source_path",
        };
        let msg = first_diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Selected paper source is unavailable");
        return Err(PaperBuildErr::new(code, msg));
    }
    if documents.len() != 1 {
        let code = if documents.is_empty() {
            "main_file"
        } else {
            "main_ambiguous"
        };
        return Err(PaperBuildErr::new(
            code,
            "Choose one verified main document",
        ));
    }
    Ok(documents.into_iter().next().unwrap_or(Value::Null))
}

pub(super) fn validate_paper_document_v1(val: &Value) -> Result<(), PaperBuildErr> {
    let Some(obj) = val.as_object() else {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperDocumentV1",
        ));
    };
    match obj.get("source").and_then(Value::as_str) {
        Some("local") => {
            for k in obj.keys() {
                if !matches!(
                    k.as_str(),
                    "source" | "path" | "project_root" | "main_file" | "label" | "document_id"
                ) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: PaperLocalDocumentV1",
                    ));
                }
            }
            for (field, max_len) in [
                ("path", 1024usize),
                ("project_root", 4096),
                ("main_file", 1024),
                ("label", 1024),
            ] {
                let ok = obj
                    .get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty() && s.chars().count() <= max_len);
                if !ok {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        format!("Invalid paper build field: {field}"),
                    ));
                }
            }
            if let Some(doc_id) = obj.get("document_id") {
                if !doc_id.as_str().is_some_and(|s| is_lower_hex_len(s, 64)) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: document_id",
                    ));
                }
            }
            Ok(())
        }
        Some("overleaf") => {
            for k in obj.keys() {
                if !matches!(
                    k.as_str(),
                    "source" | "project_id" | "mcp_server" | "main_file" | "label" | "document_id"
                ) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: PaperOverleafDocumentV1",
                    ));
                }
            }
            if !obj
                .get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|s| is_lower_hex_len(s, 24))
            {
                return Err(PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: project_id",
                ));
            }
            if !obj
                .get("mcp_server")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 160)
            {
                return Err(PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: mcp_server",
                ));
            }
            match obj.get("main_file") {
                Some(Value::Null) => {}
                Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 512 => {}
                _ => {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: main_file",
                    ));
                }
            }
            if !obj
                .get("label")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 1024)
            {
                return Err(PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: label",
                ));
            }
            if let Some(doc_id) = obj.get("document_id") {
                if !doc_id.as_str().is_some_and(|s| is_lower_hex_len(s, 64)) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: document_id",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperDocumentV1",
        )),
    }
}

pub(super) fn paper_source_binding_key(source: &Value) -> Option<String> {
    let obj = source.as_object()?;
    let kind = obj.get("source")?.as_str()?;
    let mut binding = Map::new();
    match kind {
        "local" => {
            binding.insert("source".to_owned(), Value::String("local".to_owned()));
            binding.insert("project_root".to_owned(), obj.get("project_root")?.clone());
            binding.insert("main_file".to_owned(), obj.get("main_file")?.clone());
        }
        "overleaf" => {
            binding.insert("source".to_owned(), Value::String("overleaf".to_owned()));
            binding.insert("mcp_server".to_owned(), obj.get("mcp_server")?.clone());
            binding.insert("project_id".to_owned(), obj.get("project_id")?.clone());
            binding.insert("main_file".to_owned(), obj.get("main_file")?.clone());
        }
        "research" => {
            binding.insert("source".to_owned(), Value::String("research".to_owned()));
            binding.insert("paper_hash".to_owned(), obj.get("paper_hash")?.clone());
            binding.insert("lang".to_owned(), obj.get("lang")?.clone());
        }
        _ => return None,
    }
    let sorted = sort_json_value(&Value::Object(binding));
    let compact = serde_json::to_string(&sorted).ok()?;
    Some(sha256_hex(compact.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_overleaf_remove(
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
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "mcp_server", "project_id"]),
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
    let project_id = match parsed
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 24))
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: project_id"),
                path,
                request_id,
            ));
        }
    };
    let mcp_server = match parsed
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: mcp_server"),
                path,
                request_id,
            ));
        }
    };

    let res = cas_update_conv_settings(routes, &conv_id, owner_id, |current| {
        let existing = validate_overleaf_sources_list(current)?;
        let kept: Vec<Value> = existing
            .into_iter()
            .filter(|src| {
                let s_srv = src.get("mcp_server").and_then(Value::as_str).unwrap_or("");
                let s_pid = src.get("project_id").and_then(Value::as_str).unwrap_or("");
                !(s_srv == mcp_server && s_pid == project_id)
            })
            .collect();
        current.insert("paperOverleafSources".to_owned(), Value::Array(kept));
        let remove_selected = current
            .get("paperDocument")
            .and_then(Value::as_object)
            .is_some_and(|sel| {
                sel.get("source").and_then(Value::as_str) == Some("overleaf")
                    && sel.get("mcp_server").and_then(Value::as_str) == Some(mcp_server.as_str())
                    && sel.get("project_id").and_then(Value::as_str) == Some(project_id.as_str())
            });
        if remove_selected {
            current.remove("paperDocument");
        }
        Ok(())
    })
    .await;

    match res {
        Ok(Some(_)) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"removed": true}),
            request_id,
        )),
        Ok(None) => Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        )),
        Err(Ok(berr)) => Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => Some(storage_build_failure_response(
            method, &serr, path, request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_research_open(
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
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["direction", "document_id", "lang"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let direction = match parsed
        .get("direction")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 2000)
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: direction"),
                path,
                request_id,
            );
        }
    };
    let lang = match parsed
        .get("lang")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "en" | "zh"))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: lang"),
                path,
                request_id,
            );
        }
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

    let candidates = direction_read_candidates(&direction);
    for (paper_hash, _) in candidates {
        let cmd_id = format!(
            "paper.document.register:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert(
            "source".to_owned(),
            json!({
                "source": "research",
                "paper_hash": paper_hash,
                "lang": lang,
                "document_id": document_id,
            }),
        );
        match routes
            .command("paper.document.register", payload, Some(cmd_id))
            .await
        {
            Ok(Value::Object(record)) => {
                let doc = json!({
                    "document_id": record.get("document_id").cloned().unwrap_or(Value::Null),
                    "reading": record.get("reading").cloned().unwrap_or(Value::Null),
                    "reading_revision": record.get("reading_revision").cloned().unwrap_or(json!(0)),
                });
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"document": doc}),
                    request_id,
                );
            }
            Ok(_) => continue,
            Err(err) if err.code == "database_not_found" => continue,
            Err(err) => return storage_build_failure_response(method, &err, path, request_id),
        }
    }

    build_failure_response(
        method,
        &PaperBuildErr::new("document_not_found", "Research manuscript is unavailable"),
        path,
        request_id,
    )
}

fn validate_reading_state_v1(val: &Value) -> Result<(), PaperBuildErr> {
    let Some(obj) = val.as_object() else {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state",
        ));
    };
    if obj.len() != 7 {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state",
        ));
    }
    if !obj
        .get("build_id")
        .and_then(Value::as_str)
        .is_some_and(|s| is_lower_hex_len(s, 32))
    {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.build_id",
        ));
    }
    if !obj
        .get("page")
        .and_then(is_strict_int)
        .is_some_and(|p| (1..=1000).contains(&p))
    {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.page",
        ));
    }
    for (field, lo, hi) in [
        ("fraction", 0.0_f64, 1.0_f64),
        ("horizontal", 0.0_f64, 1.0_f64),
        ("scale", 0.25_f64, 4.0_f64),
    ] {
        let ok = obj
            .get(field)
            .and_then(|v| match v {
                Value::Number(n) => n.as_f64(),
                _ => None,
            })
            .is_some_and(|f| f.is_finite() && (lo..=hi).contains(&f));
        if !ok {
            return Err(PaperBuildErr::new(
                "build_contract",
                format!("Invalid paper build field: state.{field}"),
            ));
        }
    }
    if !matches!(obj.get("fit"), Some(Value::Bool(_))) {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.fit",
        ));
    }
    if !matches!(obj.get("reading_mode"), Some(Value::Bool(_))) {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.reading_mode",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_document_reading(
    routes: &NativeRoutes,
    document_id: &str,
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
    if !paper_document_tenant_matches(routes, principal) {
        return build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["expected_revision", "sequence", "state", "writer_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let expected_revision = match parsed
        .get("expected_revision")
        .and_then(is_strict_int)
        .filter(|v| (0..=MAX_SAFE_JS_INT).contains(v))
    {
        Some(v) => v,
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: expected_revision",
                ),
                path,
                request_id,
            );
        }
    };
    let sequence = match parsed
        .get("sequence")
        .and_then(is_strict_int)
        .filter(|v| (1..=MAX_SAFE_JS_INT).contains(v))
    {
        Some(v) => v,
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: sequence"),
                path,
                request_id,
            );
        }
    };
    let writer_id = match parsed
        .get("writer_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 32))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: writer_id"),
                path,
                request_id,
            );
        }
    };
    let state = match parsed.get("state") {
        Some(s) => {
            if let Err(err) = validate_reading_state_v1(s) {
                return build_failure_response(method, &err, path, request_id);
            }
            s.clone()
        }
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: state"),
                path,
                request_id,
            );
        }
    };

    let cmd_id = format!(
        "paper.document.reading:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(crate::routes::tenant_id_str(principal)),
    );
    payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    payload.insert("state".to_owned(), state);
    payload.insert(
        "expected_revision".to_owned(),
        Value::from(expected_revision),
    );
    payload.insert("writer_id".to_owned(), Value::String(writer_id));
    payload.insert("sequence".to_owned(), Value::from(sequence));

    match routes
        .command("paper.document.reading", payload, Some(cmd_id))
        .await
    {
        Ok(res) => v4_json_response(method, StatusCode::OK, &res, request_id),
        Err(err) => storage_build_failure_response(method, &err, path, request_id),
    }
}
