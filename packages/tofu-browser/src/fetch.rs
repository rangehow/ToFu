//! Browser extension fetch document HTTP receipt validation, fallback tracker, and outcome helpers
//! (`lib/browser/fetch.py`).

use chrono::DateTime;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::log_safety::text_for_log;
use crate::url_util::PyUrlSplit;

static ASCII_DIGITS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+$").expect("ascii digits regex"));
static IMF_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), [0-9]{2} (?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) [0-9]{4} [0-9]{2}:[0-9]{2}:[0-9]{2} GMT$",
    )
    .expect("imf date regex")
});

const JS_MAX_SAFE_INT_STR: &str = "9007199254740991";

/// Validate wire HTTP status and Retry-After header from a `fetch_url` result.
pub fn browser_fetch_document_http(result: &Value) -> (Option<i64>, Option<String>) {
    let Some(obj) = result.as_object() else {
        return (None, None);
    };
    let Some(url) = obj.get("url").and_then(Value::as_str) else {
        return (None, None);
    };
    let Ok(final_url) = PyUrlSplit::parse(url) else {
        return (None, None);
    };
    if !matches!(final_url.scheme.as_str(), "http" | "https") || final_url.hostname().is_none() {
        return (None, None);
    }
    let Some(receipt) = obj.get("mainDocument").and_then(Value::as_object) else {
        return (None, None);
    };
    let status = match receipt.get("status") {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) if (200..=599).contains(&i) => i,
            _ => return (None, None),
        },
        _ => return (None, None),
    };
    if let Some(Value::String(val)) = receipt.get("retryAfter") {
        if ASCII_DIGITS_RE.is_match(val) {
            let trimmed = val.trim_start_matches('0');
            let digits = if trimmed.is_empty() { "0" } else { trimmed };
            if digits.len() < JS_MAX_SAFE_INT_STR.len()
                || (digits.len() == JS_MAX_SAFE_INT_STR.len() && digits <= JS_MAX_SAFE_INT_STR)
            {
                return (Some(status), Some(digits.to_owned()));
            }
        }
        if IMF_DATE_RE.is_match(val) && DateTime::parse_from_rfc2822(val).is_ok() {
            return (Some(status), Some(val.clone()));
        }
    }
    (Some(status), None)
}

pub fn browser_command_failure_reason(error: Option<&str>) -> &'static str {
    if error
        .unwrap_or("")
        .starts_with("browser_policy_unenforceable:")
    {
        "browser_policy_unenforceable"
    } else {
        "command_failed"
    }
}

pub struct FallbackTracker {
    entries: HashMap<String, Value>,
}

impl Default for FallbackTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FallbackTracker {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    pub fn record(
        &mut self,
        url: &str,
        ok: bool,
        client_id: &str,
        owner_user_id: &str,
        detail: &str,
        now: f64,
    ) {
        let host = PyUrlSplit::parse(url)
            .ok()
            .and_then(|p| p.hostname())
            .map(|h| h.to_ascii_lowercase())
            .unwrap_or_default();
        self.entries.insert(
            owner_user_id.to_owned(),
            json!({
                "at": now,
                "host": host,
                "ok": ok,
                "client_id": client_id,
                "detail": text_for_log(detail, 160),
            }),
        );
        if self.entries.len() > 64 {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by(|a, b| {
                    let ta = a.1.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                    let tb = b.1.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                    ta.total_cmp(&tb)
                })
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
    }

    pub fn last(&self, user_id: Option<&str>) -> Option<Value> {
        match user_id {
            Some(uid) => self.entries.get(uid).cloned(),
            None => self
                .entries
                .values()
                .max_by(|a, b| {
                    let ta = a.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                    let tb = b.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                    ta.total_cmp(&tb)
                })
                .cloned(),
        }
    }
}

pub fn build_fetch_command_params(
    url: &str,
    max_chars: i64,
    timeout: i64,
    navigation_timeout_ms: i64,
    transfer: Option<&Value>,
) -> Value {
    let mut params = json!({
        "url": url,
        "maxChars": max_chars,
        "timeoutMs": navigation_timeout_ms,
    });
    if let Some(tr) = transfer.and_then(Value::as_object) {
        let stream_timeout = ((timeout.max(1) - 5) * 1000).clamp(10_000, 30_000);
        params["fileTransfer"] = json!({
            "transferId": tr.get("transferId").cloned().unwrap_or(Value::Null),
            "transferToken": tr.get("transferToken").cloned().unwrap_or(Value::Null),
            "maxBytes": tr.get("maxBytes").cloned().unwrap_or(Value::Null),
            "chunkBytes": tr.get("chunkBytes").cloned().unwrap_or(Value::Null),
            "timeoutMs": stream_timeout,
        });
    }
    params
}

pub fn is_completed_transfer(transfer: Option<&Value>, result: &Value) -> bool {
    let Some(tid) = transfer
        .and_then(Value::as_object)
        .and_then(|t| t.get("transferId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let Some(res) = result.as_object() else {
        return false;
    };
    res.get("location").and_then(Value::as_str) == Some("server_staging")
        && res.get("transferId").and_then(Value::as_str) == Some(tid)
}

pub fn classify_content_outcome(result: &Value, content: &Value) -> Value {
    let (status, retry_after) = browser_fetch_document_http(result);
    let mut kind = match status {
        None => "unknown",
        Some(s) if (200..300).contains(&s) => "ok",
        Some(_) => "http_error",
    };
    let cstatus = content.get("status").and_then(Value::as_str).unwrap_or("");
    let has_text = content
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_records = content
        .get("records")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let render_body = matches!(cstatus, "ok" | "partial") && (has_text || has_records);
    if !render_body && kind == "ok" {
        kind = "empty";
    }
    json!({
        "kind": kind,
        "status": status,
        "retry_after": retry_after,
        "render_body": render_body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_content_and_completed_transfer() {
        assert!(is_completed_transfer(
            Some(&json!({"transferId": "t1"})),
            &json!({"location": "server_staging", "transferId": "t1"})
        ));
        assert!(!is_completed_transfer(
            Some(&json!({"transferId": "t1"})),
            &json!({"location": "server_staging", "transferId": "t2"})
        ));
        let out = classify_content_outcome(
            &json!({"url": "https://a.test/x", "mainDocument": {"status": 200}}),
            &json!({"status": "ok", "content": "", "records": []}),
        );
        assert_eq!(out["kind"], "empty");
        assert_eq!(out["render_body"], false);
    }

    #[test]
    fn test_document_http_receipt() {
        let r = json!({
            "url": "https://a.test/page",
            "mainDocument": {"status": 429, "retryAfter": "00120"}
        });
        assert_eq!(
            browser_fetch_document_http(&r),
            (Some(429), Some("120".to_owned()))
        );
        let r_date = json!({
            "url": "https://a.test/page",
            "mainDocument": {"status": 503, "retryAfter": "Wed, 21 Oct 2015 07:28:00 GMT"}
        });
        assert_eq!(
            browser_fetch_document_http(&r_date),
            (Some(503), Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned()))
        );
        let r_bad = json!({
            "url": "https://a.test/page",
            "mainDocument": {"status": 200, "retryAfter": "9007199254740992"}
        });
        assert_eq!(browser_fetch_document_http(&r_bad), (Some(200), None));
    }
}
