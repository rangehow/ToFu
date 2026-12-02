//! Interactive-element executed-document receipt validation (`lib/browser/element_receipt.py`).

use serde_json::{json, Value};

use crate::url_util::PyUrlSplit;

pub const UNKNOWN_DOCUMENT: &str =
    "Interactive elements document identity unknown; reload or upgrade the browser extension and retry.";
pub const DENIED_DOCUMENT: &str =
    "Interactive elements document was denied by browser read policy.";

fn integer_id(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => {
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse::<i64>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Validate the structural executed-document receipt. Returns `{"ok": true, "url": "..."}`
/// or `{"ok": false, "error": UNKNOWN_DOCUMENT}`.
pub fn validate_interactive_structure(
    result: &Value,
    tab_id: Option<&Value>,
    frame_id: Option<&Value>,
    expected_document_id: Option<&Value>,
) -> Value {
    let Some(expected_tab) = integer_id(tab_id) else {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    };
    if expected_tab <= 0 {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    }
    if let Some(fid) = frame_id {
        if !fid.is_null() && integer_id(Some(fid)) != Some(0) {
            return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
        }
    }
    if expected_document_id.is_some_and(|v| !v.is_null()) {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    }
    let Some(map) = result.as_object() else {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    };
    let Some(identity) = map.get("documentIdentity").and_then(Value::as_object) else {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    };
    let id_tab = identity.get("tabId").and_then(Value::as_i64);
    let id_frame = identity.get("frameId").and_then(Value::as_i64);
    let doc_id = identity.get("documentId").and_then(Value::as_str);
    let url = map.get("url").and_then(Value::as_str);
    let has_title = map.get("title").and_then(Value::as_str).is_some();
    let has_elements = map.get("elements").and_then(Value::as_array).is_some();

    if id_tab != Some(expected_tab)
        || id_frame != Some(0)
        || doc_id.is_none_or(|d| d.trim().is_empty())
        || url.is_none()
        || !has_title
        || !has_elements
    {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    }
    let url_str = url.unwrap();
    let Ok(parsed) = PyUrlSplit::parse(url_str) else {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    };
    if !matches!(parsed.scheme.as_str(), "http" | "https") || parsed.hostname().is_none() {
        return json!({"ok": false, "error": UNKNOWN_DOCUMENT});
    }
    json!({"ok": true, "url": url_str})
}
