//! Paper folders CRUD/reorder and paper library CRUD/prune handlers.

use super::*;
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_to_string_bounded, BoundedReadError,
};

// ── Paper Folders (JSON file in <config_dir>/paper_folders.json) ──────

fn paper_folders_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join("paper_folders.json")
}

fn read_paper_folders(routes: &NativeRoutes) -> Vec<Value> {
    let path = paper_folders_path(routes);
    match read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    }
}

pub(super) fn handle_list_paper_folders(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let items = read_paper_folders(routes);
    v4_conditional_read_response(method, headers, &json!({"items": items}), request_id)
}

pub(super) fn handle_create_paper_folder(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["color", "name"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let name = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(s) => s.trim().to_owned(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    if name.is_empty() {
        return v4_bad_request(method, "Folder name is required", path, request_id);
    }
    let color = match optional_str(&parsed, "color", "", Some(32)) {
        Ok(s) => s,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let now = now_millis();
    let suffix = random_hex(2).unwrap_or_else(|_| "0000".to_owned());
    let new_id = format!("pf_{now:x}{suffix}");
    let store_path = paper_folders_path(routes);

    let outcome = update_json_file_atomic::<_, Value, ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let mut folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let created = json!({
                "id": new_id,
                "name": name,
                "color": color,
                "collapsed": false,
                "order": folders.len(),
                "createdAt": now,
            });
            folders.push(created.clone());
            Ok((Some(Value::Array(folders)), created))
        },
    );
    match outcome {
        Ok(created) => v4_json_response(method, StatusCode::CREATED, &created, request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder create failed", path, request_id)
        }
    }
}

pub(super) fn handle_update_paper_folder(
    routes: &NativeRoutes,
    folder_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["collapsed", "color", "name", "order"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let name_opt = if parsed.contains_key("name") {
        match optional_str(&parsed, "name", "", Some(80)) {
            Ok(s) => Some(s.trim().to_owned()),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    } else {
        None
    };
    let color_opt = if parsed.contains_key("color") {
        match optional_str(&parsed, "color", "", Some(32)) {
            Ok(s) => Some(s),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    } else {
        None
    };
    let collapsed_opt = parsed.get("collapsed").map(|v| match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    });
    let order_opt = parsed.get("order").and_then(|v| match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    });

    let store_path = paper_folders_path(routes);
    let outcome = update_json_file_atomic::<_, Option<Value>, ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let mut folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let mut found = None;
            for item in &mut folders {
                let Some(obj) = item.as_object_mut() else {
                    continue;
                };
                if obj.get("id").and_then(Value::as_str) != Some(folder_id) {
                    continue;
                }
                if let Some(ref new_name) = name_opt {
                    if !new_name.is_empty() {
                        obj.insert("name".to_owned(), Value::String(new_name.clone()));
                    }
                }
                if let Some(ref color) = color_opt {
                    obj.insert("color".to_owned(), Value::String(color.clone()));
                }
                if let Some(collapsed) = collapsed_opt {
                    obj.insert("collapsed".to_owned(), Value::Bool(collapsed));
                }
                if let Some(order) = order_opt {
                    obj.insert("order".to_owned(), Value::from(order));
                }
                found = Some(Value::Object(obj.clone()));
                break;
            }
            Ok((Some(Value::Array(folders)), found))
        },
    );
    match outcome {
        Ok(Some(updated)) => v4_json_response(method, StatusCode::OK, &updated, request_id),
        Ok(None) => v4_not_found(method, "Folder not found", path, request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder update failed", path, request_id)
        }
    }
}

pub(super) fn handle_delete_paper_folder(
    routes: &NativeRoutes,
    folder_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let store_path = paper_folders_path(routes);
    let outcome = update_json_file_atomic::<_, bool, ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let orig_len = folders.len();
            let kept: Vec<Value> = folders
                .into_iter()
                .filter(|f| f.get("id").and_then(Value::as_str) != Some(folder_id))
                .collect();
            let deleted = kept.len() != orig_len;
            Ok((Some(Value::Array(kept)), deleted))
        },
    );
    match outcome {
        Ok(true) => v4_json_response(method, StatusCode::OK, &json!({}), request_id),
        Ok(false) => v4_not_found(method, "Folder not found", path, request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder delete failed", path, request_id)
        }
    }
}

pub(super) fn handle_reorder_paper_folders(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["order"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let order = match optional_list_str(&parsed, "order") {
        Ok(list) => list,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let idx_map: HashMap<String, usize> = order
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i))
        .collect();
    let store_path = paper_folders_path(routes);
    let outcome = update_json_file_atomic::<_, (), ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let mut folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            for item in &mut folders {
                if let Some(obj) = item.as_object_mut() {
                    if let Some(fid) = obj.get("id").and_then(Value::as_str) {
                        if let Some(&pos) = idx_map.get(fid) {
                            obj.insert("order".to_owned(), Value::from(pos));
                        }
                    }
                }
            }
            Ok((Some(Value::Array(folders)), ()))
        },
    );
    match outcome {
        Ok(()) => v4_json_response(method, StatusCode::OK, &json!({}), request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder reorder failed", path, request_id)
        }
    }
}

// ── Paper Library (storage-backed over paper.library.*) ───────────────

fn paper_dir(routes: &NativeRoutes) -> PathBuf {
    let data = routes.data_dir();
    data.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("uploads")
        .join("papers")
}

pub(in crate::routes) fn is_valid_paper_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= 128
        && id
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn basename_str(raw: &str) -> String {
    Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned()
}

#[derive(Debug, PartialEq, Eq)]
enum PaperFileState {
    Present,
    Missing,
    InvalidStub,
    Unavailable,
}

fn paper_file_state(path: &Path) -> PaperFileState {
    let on_io_error = |err: std::io::Error| {
        if err.kind() == std::io::ErrorKind::NotFound {
            PaperFileState::Missing
        } else {
            PaperFileState::Unavailable
        }
    };
    let file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(
            BoundedReadError::NotFound
            | BoundedReadError::Symlink
            | BoundedReadError::NotRegularFile,
        ) => return PaperFileState::Missing,
        Err(BoundedReadError::Io(err)) => return on_io_error(err),
        Err(BoundedReadError::TooLarge { .. }) => return PaperFileState::Unavailable,
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return on_io_error(err),
    };
    if !meta.is_file() {
        return PaperFileState::Missing;
    }
    if meta.len() >= GHOST_PDF_MAX_STUB_BYTES {
        return PaperFileState::Present;
    }
    let mut bytes = Vec::new();
    match file.take(GHOST_PDF_MAX_STUB_BYTES).read_to_end(&mut bytes) {
        Ok(_)
            if bytes.len() == GHOST_PDF_MAX_STUB_BYTES as usize
                || tofu_paper::tex_diagnostics::has_pdf_cross_reference(&bytes) =>
        {
            PaperFileState::Present
        }
        Ok(_) => PaperFileState::InvalidStub,
        Err(err) => on_io_error(err),
    }
}

/// Classify one shelf row while keeping short valid PDFs visible.
fn check_ghost_row(paper_root: &Path, paper: &Map<String, Value>) -> bool {
    let fn_raw = paper
        .get("pdfFilename")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if fn_raw.is_empty() {
        let arxiv = paper
            .get("arxivId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        return arxiv.is_empty();
    }
    let filename = basename_str(fn_raw);
    if filename.is_empty() {
        return true;
    }
    matches!(
        paper_file_state(&paper_root.join(filename)),
        PaperFileState::Missing | PaperFileState::InvalidStub
    )
}

fn project_library_row(row: &Map<String, Value>, summary: bool) -> Map<String, Value> {
    let str_or_empty = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let int_or_zero = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0);
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(str_or_empty("id")));
    out.insert("title".to_owned(), Value::String(str_or_empty("title")));
    out.insert("pdfUrl".to_owned(), Value::String(str_or_empty("pdfUrl")));
    out.insert(
        "pdfFilename".to_owned(),
        Value::String(str_or_empty("pdfFilename")),
    );
    out.insert("arxivId".to_owned(), Value::String(str_or_empty("arxivId")));
    out.insert(
        "paperHash".to_owned(),
        Value::String(str_or_empty("paperHash")),
    );
    if !summary {
        out.insert(
            "parsedText".to_owned(),
            Value::String(str_or_empty("parsedText")),
        );
        out.insert(
            "parserVersion".to_owned(),
            Value::String(str_or_empty("parserVersion")),
        );
        out.insert(
            "qaHistory".to_owned(),
            Value::Array(
                row.get("qaHistory")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        out.insert(
            "images".to_owned(),
            Value::Array(
                row.get("images")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        out.insert(
            "babelCache".to_owned(),
            Value::Object(
                row.get("babelCache")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
    }
    out.insert(
        "pageCount".to_owned(),
        Value::from(int_or_zero("pageCount")),
    );
    out.insert(
        "folderId".to_owned(),
        Value::String(str_or_empty("folderId")),
    );
    out.insert(
        "createdAt".to_owned(),
        Value::from(int_or_zero("createdAt")),
    );
    out.insert(
        "updatedAt".to_owned(),
        Value::from(int_or_zero("updatedAt")),
    );
    out.insert(
        "hasReport".to_owned(),
        Value::Bool(
            row.get("hasReport")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    );
    out
}

pub(super) async fn handle_library_list(
    routes: &NativeRoutes,
    summaries: bool,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let op = if summaries {
        "paper.library.summaries"
    } else {
        "paper.library.list"
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let rows = match routes.query(op, payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let root = paper_dir(routes);
    let mut papers = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let projected = project_library_row(obj, summaries);
        let is_ghost = check_ghost_row(&root, &projected);
        if !is_ghost {
            papers.push(Value::Object(projected));
        }
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"papers": papers}),
        request_id,
    ))
}

pub(super) async fn handle_library_get(
    routes: &NativeRoutes,
    raw_paper_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let paper_id = raw_paper_id.trim();
    if !is_valid_paper_id(paper_id) {
        return Some(v4_bad_request(method, "invalid id", path, request_id));
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    let row = match routes.query("paper.library.reader", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut projected = project_library_row(&row, false);
    projected.remove("babelCache");
    let root = paper_dir(routes);
    if check_ghost_row(&root, &projected) {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"paper": Value::Object(projected)}),
        request_id,
    ))
}

pub(super) use tofu_bytes_util::truncate_chars;

pub(super) fn value_as_py_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn paper_library_receipt(action: &str, owner_id: i64) -> Result<String, String> {
    let suffix = random_hex(16)?;
    Ok(format!("paper-library-{action}:{owner_id}:{suffix}"))
}

pub(super) async fn handle_library_put(
    routes: &NativeRoutes,
    raw_paper_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let paper_id = raw_paper_id.trim();
    if !is_valid_paper_id(paper_id) {
        return v4_bad_request(method, "invalid id", path, request_id);
    }
    let data = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let now = now_millis();

    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    get_payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    let existing = match routes.query("paper.library.get", get_payload).await {
        Ok(Value::Object(obj)) => project_library_row(&obj, false),
        Ok(_) => Map::new(),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let merge_text = |req_key: &str, max: usize, as_basename: bool| -> String {
        let existing_val = existing.get(req_key).and_then(Value::as_str).unwrap_or("");
        let chosen = match data.get(req_key) {
            None | Some(Value::Null) => existing_val.to_owned(),
            Some(Value::String(s)) if s.is_empty() => existing_val.to_owned(),
            Some(v) => value_as_py_text(Some(v)),
        };
        let s = if as_basename {
            basename_str(&chosen)
        } else {
            chosen
        };
        truncate_chars(&s, max)
    };

    let qa_history: Vec<Value> = if data.contains_key("qaHistory") {
        let mut items = data
            .get("qaHistory")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if items.len() > LIB_QA_HISTORY_CAP {
            items = items.split_off(items.len() - LIB_QA_HISTORY_CAP);
        }
        items
    } else {
        existing
            .get("qaHistory")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let images: Vec<Value> = if data.contains_key("images") {
        data.get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(LIB_IMAGES_CAP)
            .collect()
    } else {
        existing
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let babel_cache: Map<String, Value> = if data.contains_key("babelCache") {
        data.get("babelCache")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        existing
            .get("babelCache")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };

    let parse_nonneg_int = |val: Option<&Value>, fallback: i64| -> Result<i64, ()> {
        match val {
            None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(fallback),
            Some(Value::Bool(true)) => Ok(1),
            Some(Value::Number(n)) => {
                let v = n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .ok_or(())?;
                Ok(if v == 0 { fallback } else { v }.max(0))
            }
            Some(Value::String(s)) => {
                if s.is_empty() {
                    return Ok(fallback);
                }
                let v = s.trim().parse::<i64>().map_err(|_| ())?;
                Ok(if v == 0 { fallback } else { v }.max(0))
            }
            _ => Err(()),
        }
    };

    let page_count = if data.contains_key("pageCount") {
        match parse_nonneg_int(data.get("pageCount"), 0) {
            Ok(v) => v,
            Err(()) => {
                return v4_bad_request(method, "pageCount must be an integer", path, request_id)
            }
        }
    } else {
        existing
            .get("pageCount")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };

    let existing_created = existing
        .get("createdAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let created_at = if data.contains_key("createdAt") && existing_created == 0 {
        match parse_nonneg_int(data.get("createdAt"), now) {
            Ok(v) => v,
            Err(()) => {
                return v4_bad_request(method, "createdAt must be an integer", path, request_id)
            }
        }
    } else if existing_created > 0 {
        existing_created
    } else {
        now
    };

    let folder_id = if data.contains_key("folderId") {
        truncate_chars(&value_as_py_text(data.get("folderId")), 64)
    } else {
        existing
            .get("folderId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let parser_version = if data.contains_key("parserVersion") {
        truncate_chars(&value_as_py_text(data.get("parserVersion")), 128)
    } else {
        existing
            .get("parserVersion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };

    let mut put_payload = Map::new();
    put_payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    put_payload.insert("user_id".to_owned(), Value::from(owner_id));
    put_payload.insert(
        "title".to_owned(),
        Value::String(merge_text("title", LIB_TITLE_CAP, false)),
    );
    put_payload.insert(
        "pdf_url".to_owned(),
        Value::String(merge_text("pdfUrl", 2000, false)),
    );
    put_payload.insert(
        "pdf_filename".to_owned(),
        Value::String(merge_text("pdfFilename", 500, true)),
    );
    put_payload.insert(
        "arxiv_id".to_owned(),
        Value::String(merge_text("arxivId", 64, false)),
    );
    put_payload.insert(
        "paper_hash".to_owned(),
        Value::String(merge_text("paperHash", 64, false)),
    );
    put_payload.insert(
        "parsed_text".to_owned(),
        Value::String(merge_text("parsedText", LIB_PARSED_TEXT_CAP, false)),
    );
    put_payload.insert("parser_version".to_owned(), Value::String(parser_version));
    put_payload.insert(
        "qa_history".to_owned(),
        Value::String(serde_json::to_string(&qa_history).unwrap_or_else(|_| "[]".to_owned())),
    );
    put_payload.insert(
        "images".to_owned(),
        Value::String(serde_json::to_string(&images).unwrap_or_else(|_| "[]".to_owned())),
    );
    put_payload.insert(
        "babel_cache".to_owned(),
        Value::String(serde_json::to_string(&babel_cache).unwrap_or_else(|_| "{}".to_owned())),
    );
    put_payload.insert("page_count".to_owned(), Value::from(page_count));
    put_payload.insert("folder_id".to_owned(), Value::String(folder_id));
    put_payload.insert("created_at".to_owned(), Value::from(created_at));
    put_payload.insert("updated_at".to_owned(), Value::from(now));

    let Ok(receipt) = paper_library_receipt("put", owner_id) else {
        return v4_internal_error(
            method,
            "Paper library receipt unavailable",
            path,
            request_id,
        );
    };
    let saved = match routes
        .command("paper.library.put", put_payload, Some(receipt))
        .await
    {
        Ok(Value::Object(obj)) => obj.get("saved").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if !saved {
        return v4_internal_error(
            method,
            "Paper library write was not acknowledged",
            path,
            request_id,
        );
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"id": paper_id, "updatedAt": now}),
        request_id,
    )
}

pub(super) async fn handle_library_delete(
    routes: &NativeRoutes,
    raw_paper_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let paper_id = raw_paper_id.trim();
    if paper_id.is_empty() {
        return v4_bad_request(method, "invalid id", path, request_id);
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    let Ok(receipt) = paper_library_receipt("delete", owner_id) else {
        return v4_internal_error(
            method,
            "Paper library receipt unavailable",
            path,
            request_id,
        );
    };
    let deleted = match routes
        .command("paper.library.delete", payload, Some(receipt))
        .await
    {
        Ok(Value::Object(obj)) => obj.get("deleted").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if !deleted {
        return v4_not_found(method, "not_found", path, request_id);
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

pub(super) async fn handle_library_prune_broken(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let rows = match routes.query("paper.library.summaries", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let root = paper_dir(routes);
    let observed = crate::spawn_blocking(move || {
        rows.into_iter()
            .filter_map(|row| {
                let id = row["id"].as_str()?.to_owned();
                let pdf_filename = row["pdfFilename"].as_str()?;
                let basename = Path::new(pdf_filename.trim()).file_name()?;
                if paper_file_state(&root.join(basename)) != PaperFileState::InvalidStub {
                    return None;
                }
                let expected = tofu_contracts::paper_library::PaperReference {
                    pdf_filename: pdf_filename.to_owned(),
                    paper_hash: row["paperHash"].as_str()?.to_owned(),
                    updated_at: row["updatedAt"].as_u64()?,
                };
                Some((id, expected))
            })
            .collect::<Vec<_>>()
    })
    .await;
    let Ok(observed) = observed else {
        return Some(v4_internal_error(
            method,
            "Paper library check failed",
            path,
            request_id,
        ));
    };
    let mut ids = Vec::new();
    for (id, expected) in observed {
        let payload = Map::from_iter([
            ("user_id".to_owned(), Value::from(owner_id)),
            ("id".to_owned(), Value::String(id.clone())),
            ("expected_reference".to_owned(), json!(expected)),
        ]);
        let Ok(receipt) = paper_library_receipt("prune", owner_id) else {
            return Some(v4_internal_error(
                method,
                "Paper cleanup receipt unavailable",
                path,
                request_id,
            ));
        };
        match routes
            .command("paper.library.delete", payload, Some(receipt))
            .await
        {
            Ok(result) if result["deleted"] == true => ids.push(id),
            Ok(result) if result["deleted"] == false => {}
            Ok(_) => {
                return Some(v4_internal_error(
                    method,
                    "Invalid paper cleanup result",
                    path,
                    request_id,
                ))
            }
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"pruned": ids.len(), "ids": ids}),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::sync::Arc;

    struct NoopStore;
    impl ApiStoragePort for NoopStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[test]
    fn paper_folders_and_file_state_reject_symlink_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let cfg_dir = data_dir.join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(NoopStore)).with_data_dir(&data_dir);

        // Missing returns empty.
        assert!(read_paper_folders(&routes).is_empty());

        // Valid regular file.
        let folders_path = cfg_dir.join("paper_folders.json");
        std::fs::write(&folders_path, r#"[{"id":"f1","name":"ML"}]"#).unwrap();
        assert_eq!(read_paper_folders(&routes).len(), 1);

        // Oversized file (> MAX_NATIVE_JSON_BODY_BYTES) returns empty.
        let prefix = r#"[{"id":"f1","pad":""#;
        let suffix = r#""}]"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&folders_path, format!("{prefix}{pad}{suffix}")).unwrap();
        assert!(read_paper_folders(&routes).is_empty());

        // paper_file_state: missing, invalid stub, large regular file.
        let pdf_dir = tmp.path().join("pdfs");
        std::fs::create_dir_all(&pdf_dir).unwrap();
        assert_eq!(
            paper_file_state(&pdf_dir.join("absent.pdf")),
            PaperFileState::Missing
        );
        let stub = pdf_dir.join("stub.pdf");
        std::fs::write(&stub, b"<html>error</html>").unwrap();
        assert_eq!(paper_file_state(&stub), PaperFileState::InvalidStub);
        let big = pdf_dir.join("big.pdf");
        std::fs::write(&big, vec![b'x'; GHOST_PDF_MAX_STUB_BYTES as usize]).unwrap();
        assert_eq!(paper_file_state(&big), PaperFileState::Present);

        #[cfg(unix)]
        {
            let outside_folders = tmp.path().join("outside_folders.json");
            std::fs::write(&outside_folders, r#"[{"id":"f2"}]"#).unwrap();
            std::fs::remove_file(&folders_path).unwrap();
            std::os::unix::fs::symlink(&outside_folders, &folders_path).unwrap();
            assert!(read_paper_folders(&routes).is_empty());

            std::fs::remove_file(&folders_path).unwrap();
            crate::test_fs_helpers::make_fifo(&folders_path);
            let routes_clone = Arc::clone(&routes);
            let items = crate::test_fs_helpers::run_sync_no_fifo_block(
                &folders_path,
                false,
                "read_paper_folders FIFO",
                move || read_paper_folders(&routes_clone),
            );
            assert!(items.is_empty());

            let link_pdf = pdf_dir.join("link.pdf");
            std::os::unix::fs::symlink(&big, &link_pdf).unwrap();
            assert_eq!(paper_file_state(&link_pdf), PaperFileState::Missing);

            let fifo_pdf = pdf_dir.join("pipe.pdf");
            crate::test_fs_helpers::make_fifo(&fifo_pdf);
            let fp = fifo_pdf.clone();
            let state = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_pdf,
                false,
                "paper_file_state FIFO",
                move || paper_file_state(&fp),
            );
            assert_eq!(state, PaperFileState::Missing);
        }
    }
}
