//! Owner-scoped paper submission ledger (`paper.submission_ledger.v1`).
//!
//! - `POST` `/api/v4/projects/{project_id}/paper-submission-ledger`
//! - `GET` `/api/v4/projects/{project_id}/paper-submission-ledger`
//!
//! Facts are stored per `(tenant, owner_user_id, project_id)` under the host
//! config directory — never in one shared global file — so owner A can never
//! read or mutate owner B's submission history. Venue policy rules remain
//! owned by `tofu_research::research::submission_policy`; this ledger only
//! records submission facts. Missing or unrecognized fields are stored and
//! projected as `null`, never fabricated or defaulted.

use super::*;
use crate::routes::tenant_id_str;
use tofu_research::research::submission_policy::{AuthorRole, SubmissionState};

pub(super) const SUBMISSION_LEDGER_SCHEMA: &str = "paper.submission_ledger.v1";
// Retention bound on the stored ledger document (evict-only, never admission).
const MAX_LEDGER_FILE_BYTES: usize = 1024 * 1024;
const MAX_VENUE_CHARS: usize = 256;
const MAX_CYCLE_CHARS: usize = 64;
const MAX_AUTHOR_REF_CHARS: usize = 256;
const MAX_SOURCE_CHARS: usize = 512;

fn ledger_project_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then(|| trimmed.to_owned())
}

fn ledger_tenant_segment(tenant: &str) -> String {
    let trimmed = tenant.trim();
    if trimmed.is_empty() {
        return "default".to_owned();
    }
    if trimmed.len() <= 64
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return trimmed.to_owned();
    }
    sha256_hex(trimmed.as_bytes())
}

fn ledger_path(routes: &NativeRoutes, owner_id: i64, tenant: &str, project_id: &str) -> PathBuf {
    routes
        .config_dir()
        .join("paper-submission-ledger")
        .join(ledger_tenant_segment(tenant))
        .join(owner_id.to_string())
        .join(format!("{project_id}.json"))
}

fn opt_text(value: Option<&Value>, max_chars: usize) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.chars().count() <= max_chars)
        .map(str::to_owned)
}

fn opt_bool(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_bool)
        .map(Value::Bool)
        .unwrap_or(Value::Null)
}

fn parse_role(value: Option<&Value>) -> Option<AuthorRole> {
    let raw = value?.as_str()?.trim();
    serde_json::from_value::<AuthorRole>(Value::String(raw.to_owned())).ok()
}

fn parse_state(value: Option<&Value>) -> Option<SubmissionState> {
    let raw = value?.as_str()?.trim();
    serde_json::from_value::<SubmissionState>(Value::String(raw.to_owned())).ok()
}

fn normalize_authors(value: Option<&Value>) -> Value {
    let Some(items) = value.and_then(Value::as_array) else {
        return Value::Null;
    };
    Value::Array(
        items
            .iter()
            .map(|item| {
                let object = item.as_object();
                let author_ref = opt_text(
                    object.and_then(|o| o.get("author_ref")),
                    MAX_AUTHOR_REF_CHARS,
                )
                .map(Value::String)
                .unwrap_or(Value::Null);
                let role = parse_role(object.and_then(|o| o.get("role")))
                    .and_then(|role| serde_json::to_value(role).ok())
                    .unwrap_or(Value::Null);
                json!({"author_ref": author_ref, "role": role})
            })
            .collect(),
    )
}

/// Project one stored row with honest `null` for missing/tampered fields.
fn normalize_entry_row(row: &Value) -> Value {
    let object = row.as_object();
    let entry_id = opt_text(object.and_then(|o| o.get("entry_id")), 128)
        .filter(|id| {
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        .map(Value::String)
        .unwrap_or(Value::Null);
    json!({
        "entry_id": entry_id,
        "venue": opt_text(object.and_then(|o| o.get("venue")), MAX_VENUE_CHARS)
            .map(Value::String).unwrap_or(Value::Null),
        "cycle": opt_text(object.and_then(|o| o.get("cycle")), MAX_CYCLE_CHARS)
            .map(Value::String).unwrap_or(Value::Null),
        "authors": normalize_authors(object.and_then(|o| o.get("authors"))),
        "state": parse_state(object.and_then(|o| o.get("state")))
            .and_then(|state| serde_json::to_value(state).ok())
            .unwrap_or(Value::Null),
        "prior_submission": opt_bool(object.and_then(|o| o.get("prior_submission"))),
        "concurrent_submission": opt_bool(object.and_then(|o| o.get("concurrent_submission"))),
        "source": opt_text(object.and_then(|o| o.get("source")), MAX_SOURCE_CHARS)
            .map(Value::String).unwrap_or(Value::Null),
        "recorded_at_ms": object.and_then(|o| o.get("recorded_at_ms"))
            .and_then(Value::as_i64).map(Value::from).unwrap_or(Value::Null),
    })
}

fn read_ledger(path: &Path) -> Result<(Vec<Value>, Option<i64>), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err("ledger path is not a regular file".to_owned());
        }
        Ok(meta) if meta.len() > MAX_LEDGER_FILE_BYTES as u64 => {
            return Err("ledger file exceeds the retained byte bound".to_owned());
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), None));
        }
        Err(err) => return Err(err.to_string()),
    }
    let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
    if bytes.len() > MAX_LEDGER_FILE_BYTES {
        return Err("ledger file exceeds the retained byte bound".to_owned());
    }
    let doc: Value =
        serde_json::from_slice(&bytes).map_err(|_| "ledger file is not valid JSON".to_owned())?;
    let entries = doc
        .get("entries")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().map(normalize_entry_row).collect())
        .unwrap_or_default();
    let updated_at_ms = doc.get("updated_at_ms").and_then(Value::as_i64);
    Ok((entries, updated_at_ms))
}

fn write_ledger(dir: &Path, path: &Path, doc: &Value) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err("ledger directory is not a directory".to_owned());
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        }
        Err(err) => return Err(err.to_string()),
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_file() {
            return Err("ledger path is not a regular file".to_owned());
        }
    }
    let rendered = serde_json::to_string_pretty(doc).map_err(|err| err.to_string())?;
    let suffix = random_hex(8).unwrap_or_else(|_| format!("{}", std::process::id()));
    let tmp = dir.join(format!(".submission_ledger.{suffix}.tmp"));
    std::fs::write(&tmp, rendered.as_bytes()).map_err(|err| err.to_string())?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

/// `POST` / `GET` `/api/v4/projects/{project_id}/paper-submission-ledger`
pub(super) async fn handle_paper_submission_ledger(
    routes: &NativeRoutes,
    project_id_param: &str,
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
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Project not found", path, request_id);
    }
    let Some(project_id) = ledger_project_id(project_id_param) else {
        return v4_bad_request(method, "project_id is required", path, request_id);
    };
    let tenant = tenant_id_str(principal);
    let ledger_file = ledger_path(routes, owner_id, &tenant, &project_id);

    if matches!(method, &Method::GET | &Method::HEAD) {
        let target = ledger_file.clone();
        let read = crate::spawn_blocking(move || read_ledger(&target)).await;
        return match read {
            Ok(Ok((entries, updated_at_ms))) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "schema": SUBMISSION_LEDGER_SCHEMA,
                    "owner_user_id": owner_id,
                    "project_id": project_id,
                    "updated_at_ms": updated_at_ms,
                    "entries": entries,
                }),
                request_id,
            ),
            Ok(Err(detail)) => v4_internal_error(method, &detail, path, request_id),
            Err(_) => {
                v4_internal_error(method, "Failed to read submission ledger", path, request_id)
            }
        };
    }

    if *method != Method::POST {
        return v4_bad_request(method, "method not allowed", path, request_id);
    }
    let data = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(venue) = opt_text(data.get("venue"), MAX_VENUE_CHARS) else {
        return v4_bad_request(method, "venue is required", path, request_id);
    };
    let entry_id = opt_text(data.get("entry_id"), 128)
        .filter(|id| {
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        .unwrap_or_else(|| {
            format!(
                "sub-{}",
                random_hex(8).unwrap_or_else(|_| format!("{}", std::process::id()))
            )
        });
    let now_ms = now_millis();
    let entry = json!({
        "entry_id": entry_id,
        "venue": venue,
        "cycle": opt_text(data.get("cycle"), MAX_CYCLE_CHARS)
            .map(Value::String).unwrap_or(Value::Null),
        "authors": normalize_authors(data.get("authors")),
        "state": parse_state(data.get("state"))
            .and_then(|state| serde_json::to_value(state).ok())
            .unwrap_or(Value::Null),
        "prior_submission": opt_bool(data.get("prior_submission")),
        "concurrent_submission": opt_bool(data.get("concurrent_submission")),
        "source": opt_text(data.get("source"), MAX_SOURCE_CHARS)
            .map(Value::String).unwrap_or(Value::Null),
        "recorded_at_ms": now_ms,
    });
    let dir = ledger_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| routes.config_dir());
    let target = ledger_file.clone();
    let doc_meta = json!({
        "schema": SUBMISSION_LEDGER_SCHEMA,
        "owner_user_id": owner_id,
        "tenant_id": tenant,
        "project_id": project_id,
        "updated_at_ms": now_ms,
    });
    let entry_for_write = entry.clone();
    let written = crate::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let (mut entries, _) = read_ledger(&target)?;
        entries.push(normalize_entry_row(&entry_for_write));
        let mut doc = doc_meta;
        doc["entries"] = Value::Array(entries.clone());
        write_ledger(&dir, &target, &doc)?;
        Ok(entries)
    })
    .await;
    match written {
        Ok(Ok(entries)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "schema": SUBMISSION_LEDGER_SCHEMA,
                "owner_user_id": owner_id,
                "project_id": project_id,
                "updated_at_ms": now_ms,
                "entry": entry,
                "entries": entries,
            }),
            request_id,
        ),
        Ok(Err(detail)) => v4_internal_error(method, &detail, path, request_id),
        Err(_) => v4_internal_error(
            method,
            "Failed to record submission ledger entry",
            path,
            request_id,
        ),
    }
}
