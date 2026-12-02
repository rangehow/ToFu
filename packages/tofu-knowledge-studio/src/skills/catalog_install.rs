//! Curated catalog install request, URL allowlist, and header validators.

use crate::error::{StudioError, StudioResult};
use crate::skills::{json_truthy, py_repr_str, py_val_to_str_or_empty};
use crate::util::opt_str;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;
use url::Url;

const DOWNLOAD_MAX_BYTES: u64 = 50 * 1024 * 1024;
const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &["codeload.github.com"];

static HEX_40_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{40}\z").expect("valid HEX_40_RE"));
static HEX_64_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid HEX_64_RE"));

pub fn approved_https_url(url: &str, allowed_hosts: &[&str]) -> bool {
    if url.is_empty() || url.contains('\r') || url.contains('\n') || url.contains('\t') {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !allowed_hosts.contains(&host) {
        return false;
    }
    if parsed.authority().contains('@') {
        return false;
    }
    matches!(parsed.port(), None | Some(443))
}

pub fn op_approved_url(payload: &Value) -> StudioResult<Value> {
    let url = payload
        .get("url")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    Ok(Value::Bool(approved_https_url(
        &url,
        ALLOWED_DOWNLOAD_HOSTS,
    )))
}

pub fn op_validate_scope(payload: &Value) -> StudioResult<Value> {
    let scope = opt_str(payload, "scope").unwrap_or("");
    let project_path = opt_str(payload, "project_path").filter(|s| !s.is_empty());
    if scope != "project" && scope != "global" {
        return Err(StudioError::catalog_install_error(
            format!("Invalid skill scope: {}", py_repr_str(scope)),
            "invalid_scope",
            Some(400),
        ));
    }
    if scope == "project" && project_path.is_none() {
        return Err(StudioError::catalog_install_error(
            "Project scope requires an attached project",
            "project_required",
            Some(400),
        ));
    }
    Ok(Value::Bool(true))
}

pub fn op_validate_sealed_entry(payload: &Value) -> StudioResult<Value> {
    let exact_id = payload
        .get("catalog_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .trim()
        .to_string();
    let Some(entry) = payload.get("entry").filter(|v| v.is_object()) else {
        return Err(StudioError::catalog_install_error(
            format!("Unknown skill catalog id: {}", py_repr_str(&exact_id)),
            "unknown_catalog_id",
            Some(404),
        ));
    };
    if !entry.get("installable").map(json_truthy).unwrap_or(true) {
        let reason = entry
            .get("unavailable_reason")
            .filter(|v| json_truthy(v))
            .map(py_val_to_str_or_empty)
            .unwrap_or_else(|| "not installable".into());
        return Err(StudioError::catalog_install_error(
            format!("Skill {} is unavailable: {reason}", py_repr_str(&exact_id)),
            "catalog_entry_unavailable",
            Some(409),
        ));
    }
    let revision = entry
        .get("source_revision")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let digest = entry
        .get("content_sha256")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let url = entry
        .get("download_url")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    if !HEX_40_RE.is_match(&revision)
        || !HEX_64_RE.is_match(&digest)
        || !approved_https_url(&url, ALLOWED_DOWNLOAD_HOSTS)
        || !url.contains(&revision)
    {
        return Err(StudioError::catalog_install_error(
            format!(
                "Skill {} has an invalid immutable catalog seal",
                py_repr_str(&exact_id)
            ),
            "invalid_catalog_seal",
            Some(409),
        ));
    }

    let requested_revision = payload
        .get("source_revision")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !requested_revision.is_empty() && requested_revision != revision {
        return Err(StudioError::catalog_install_error(
            "The catalog entry changed after discovery; search again before installing it.",
            "catalog_revision_changed",
            Some(409),
        ));
    }

    let entry_id = entry
        .get("id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let subdir = entry
        .get("subdir")
        .map(py_val_to_str_or_empty)
        .filter(|s| !s.is_empty());
    let homepage = entry
        .get("homepage")
        .map(py_val_to_str_or_empty)
        .filter(|s| !s.is_empty());
    Ok(json!({
        "entry": entry,
        "install_kwargs": {
            "original_filename": format!("{entry_id}.zip"),
            "catalog_id": entry_id,
            "subdir": subdir,
            "expected_content_sha256": digest,
            "source_revision": revision,
            "source_registry": "curated",
            "source_url": homepage,
        },
    }))
}

pub fn op_validate_download_headers(payload: &Value) -> StudioResult<Value> {
    let final_url = payload
        .get("final_url")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DOWNLOAD_MAX_BYTES);
    if !approved_https_url(&final_url, ALLOWED_DOWNLOAD_HOSTS) {
        return Err(StudioError::catalog_install_error(
            "Catalog download redirected outside the approved host set",
            "download_redirect_rejected",
            Some(502),
        ));
    }
    let mut invalid_content_length = false;
    if let Some(declared) = payload
        .get("content_length")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        match declared.trim().parse::<i64>() {
            Ok(n) if n > (max_bytes as i64) => {
                return Err(StudioError::catalog_install_error(
                    format!("Catalog archive exceeds {} MiB", max_bytes / (1024 * 1024)),
                    "archive_too_large",
                    Some(413),
                ));
            }
            Ok(_) => {}
            Err(_) => {
                invalid_content_length = true;
            }
        }
    }
    Ok(json!({
        "ok": true,
        "invalid_content_length": invalid_content_length,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_approved_url_allowlist() {
        assert!(approved_https_url(
            "https://codeload.github.com/a/b/zip/123",
            ALLOWED_DOWNLOAD_HOSTS
        ));
        assert!(!approved_https_url(
            "http://codeload.github.com/a/b/zip/123",
            ALLOWED_DOWNLOAD_HOSTS
        ));
        assert!(!approved_https_url(
            "https://user@codeload.github.com/a/b/zip/123",
            ALLOWED_DOWNLOAD_HOSTS
        ));
        assert!(!approved_https_url(
            "https://evil.example/a/b/zip/123",
            ALLOWED_DOWNLOAD_HOSTS
        ));
    }
}
