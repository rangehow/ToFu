//! Text-to-video clip config parsing, bounded JSON task extraction, and
//! download metadata validation.

use serde_json::{json, Map, Value};

const T2V_MAX_CLIP_BYTES: i64 = 48 * 1024 * 1024;
const MAX_TASK_RESPONSE_BYTES: i64 = 2 * 1024 * 1024;
const TERMINAL_FAILURES: &[&str] = &["failed", "fail", "error", "cancelled", "canceled"];
const TERMINAL_SUCCESS: &[&str] = &["success", "succeeded", "completed", "done", "finished"];

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
    }
}

fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(val) => py_str(val),
        _ => String::new(),
    }
}

fn py_int(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(default)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    default
                }
            } else {
                default
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn slice_chars(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

fn payload_obj(payload: &Value) -> Result<&Map<String, Value>, String> {
    payload
        .as_object()
        .ok_or_else(|| "payload must be a JSON object".to_owned())
}

fn py_single_quote_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

pub(super) fn dispatch(op: &str, payload: &Value) -> Result<Value, String> {
    match op {
        "production.t2v_media.prepare_request" => op_prepare_request(payload),
        "production.t2v_media.parse_submit" => op_parse_submit(payload),
        "production.t2v_media.parse_poll" => op_parse_poll(payload),
        "production.t2v_media.validate_download" => op_validate_download(payload),
        _ => Err(format!("unknown production op: {op}")),
    }
}

fn clamp_env_float(env: &Map<String, Value>, name: &str, default: f64, lo: f64, hi: f64) -> f64 {
    let raw = match env.get(name) {
        Some(v) if py_truthy(v) => py_str_or_empty(Some(v)),
        _ => return default,
    };
    match raw.trim().parse::<f64>() {
        Ok(val) if val.is_finite() => val.clamp(lo, hi),
        _ => default,
    }
}

fn op_prepare_request(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let query = py_str_or_empty(obj.get("query")).trim().to_string();
    if query.is_empty() {
        return Ok(json!({"ok": false, "reason": "text-to-video query is empty"}));
    }
    if query.chars().count() > 1200 {
        return Ok(json!({"ok": false, "reason": "text-to-video query exceeds 1200 chars"}));
    }
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("video");
    if kind != "video" {
        return Ok(json!({
            "ok": false,
            "reason": "only kind='video' is supported (image generation already exists)",
        }));
    }
    let empty_map = Map::new();
    let env = obj
        .get("env")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let mut missing: Vec<&str> = Vec::new();
    for key in ["TOFU_T2V_BASE_URL", "TOFU_T2V_API_KEY", "TOFU_T2V_MODEL"] {
        if !env.get(key).is_some_and(py_truthy) {
            missing.push(key);
        }
    }
    if !missing.is_empty() {
        return Ok(json!({
            "ok": false,
            "reason": format!("text-to-video is not configured: set {}", missing.join(", ")),
        }));
    }
    let base = py_str_or_empty(env.get("TOFU_T2V_BASE_URL"))
        .trim_end_matches('/')
        .to_string();
    let model = py_str_or_empty(env.get("TOFU_T2V_MODEL"));
    let duration_s = clamp_env_float(env, "TOFU_T2V_DURATION_S", 5.0, 2.0, 12.0) as i64;
    let timeout_s = clamp_env_float(env, "TOFU_T2V_TIMEOUT_S", 300.0, 60.0, 900.0);
    let poll_s = clamp_env_float(env, "TOFU_T2V_POLL_S", 2.0, 0.5, 10.0);

    Ok(json!({
        "ok": true,
        "base": base,
        "submit_url": format!("{base}/videos/generations"),
        "model": model,
        "query": query,
        "duration_s": duration_s,
        "timeout_s": timeout_s,
        "poll_s": poll_s,
        "submit_body": {
            "model": model,
            "prompt": query,
            "duration": duration_s,
        },
    }))
}

fn parse_bounded_object(
    raw_len: i64,
    raw_text: &str,
    what: &str,
) -> Result<Map<String, Value>, String> {
    if raw_len > MAX_TASK_RESPONSE_BYTES {
        return Err(format!("{what} response exceeds 2 MiB"));
    }
    let val: Value =
        serde_json::from_str(raw_text).map_err(|e| format!("{what} returned non-JSON: {e}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{what} returned a non-object payload"))
}

fn extract_task_id(map: &Map<String, Value>) -> String {
    for key in ["id", "task_id", "taskId", "generation_id"] {
        if let Some(s) = map.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return slice_chars(trimmed, 120);
            }
        }
    }
    if let Some(data) = map.get("data").and_then(Value::as_object) {
        return extract_task_id(data);
    }
    String::new()
}

fn op_parse_submit(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let raw_len = py_int(obj.get("raw_len"), 0);
    let raw_text = obj
        .get("raw_text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let parsed = parse_bounded_object(raw_len, raw_text, "t2v submit")?;
    let task_id = extract_task_id(&parsed);
    if task_id.is_empty() {
        return Err("t2v submit returned no task id".to_owned());
    }
    let base = obj.get("base").and_then(Value::as_str).unwrap_or_default();
    Ok(json!({
        "task_id": task_id,
        "poll_url": format!("{base}/videos/generations/{task_id}"),
    }))
}

fn extract_status(map: &Map<String, Value>) -> (String, String, String) {
    let body = map.get("data").and_then(Value::as_object).unwrap_or(map);
    let status_src = match body.get("status") {
        Some(v) if py_truthy(v) => Some(v),
        _ => body.get("state"),
    };
    let status = py_str_or_empty(status_src).to_lowercase();
    let mut url = String::new();
    for key in ["video_url", "videoUrl", "url", "download_url", "file_url"] {
        if let Some(s) = body.get(key).and_then(Value::as_str) {
            if s.starts_with("http") {
                url = s.to_string();
                break;
            }
        }
    }
    if url.is_empty() {
        if let Some(first) = body
            .get("videos")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_object)
        {
            let u_src = match first.get("video_url") {
                Some(v) if py_truthy(v) => Some(v),
                _ => first.get("url"),
            };
            url = py_str_or_empty(u_src);
        }
    }
    let err_src = match body.get("error") {
        Some(v) if py_truthy(v) => Some(v),
        _ => body.get("message"),
    };
    let error = slice_chars(&py_str_or_empty(err_src), 300);
    (status, url, error)
}

fn op_parse_poll(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let raw_len = py_int(obj.get("raw_len"), 0);
    let raw_text = obj
        .get("raw_text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let parsed = parse_bounded_object(raw_len, raw_text, "t2v poll")?;
    let (status, video_url, error) = extract_status(&parsed);
    if TERMINAL_FAILURES.contains(&status.as_str()) {
        let detail = if error.is_empty() { &status } else { &error };
        return Err(format!("t2v task failed: {detail}"));
    }
    let done =
        !video_url.is_empty() && (TERMINAL_SUCCESS.contains(&status.as_str()) || status.is_empty());
    Ok(json!({
        "done": done,
        "status": status,
        "video_url": video_url,
        "error": error,
    }))
}

fn op_validate_download(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let raw_ct = py_str_or_empty(obj.get("content_type"));
    let content_type = raw_ct.split(';').next().unwrap_or_default().trim();
    if !content_type.is_empty() && !content_type.starts_with("video/") {
        return Err(format!(
            "t2v clip is {}, not video/*",
            py_single_quote_repr(content_type)
        ));
    }
    let byte_len = py_int(obj.get("byte_len"), 0);
    if byte_len <= 0 || byte_len > T2V_MAX_CLIP_BYTES {
        return Err(format!(
            "t2v clip is {byte_len} bytes; limit is {T2V_MAX_CLIP_BYTES}"
        ));
    }
    let model = obj.get("model").and_then(Value::as_str).unwrap_or_default();
    let query = obj.get("query").and_then(Value::as_str).unwrap_or_default();
    let duration_s = py_int(obj.get("duration_s"), 5);
    Ok(json!({
        "ok": true,
        "suffix": ".mp4",
        "provider": format!("t2v:{model}"),
        "query": query,
        "duration_s": duration_s,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_clamps_and_reports_missing() {
        let missing = dispatch(
            "production.t2v_media.prepare_request",
            &json!({"query": "sunset", "kind": "video", "env": {}}),
        )
        .unwrap();
        assert_eq!(missing["ok"], false);
        assert!(missing["reason"]
            .as_str()
            .unwrap()
            .contains("TOFU_T2V_BASE_URL"));

        let ok = dispatch(
            "production.t2v_media.prepare_request",
            &json!({
                "query": "sunset",
                "kind": "video",
                "env": {
                    "TOFU_T2V_BASE_URL": "https://t2v.test/",
                    "TOFU_T2V_API_KEY": true,
                    "TOFU_T2V_MODEL": "Test-H3",
                    "TOFU_T2V_POLL_S": "0.01",
                    "TOFU_T2V_DURATION_S": "99"
                }
            }),
        )
        .unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["poll_s"], 0.5);
        assert_eq!(ok["duration_s"], 12);
        assert_eq!(ok["submit_url"], "https://t2v.test/videos/generations");
    }
}
