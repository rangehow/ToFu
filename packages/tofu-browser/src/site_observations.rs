//! Owner-scoped, non-executable site observations: identity, path templating, distillation,
//! rendering, and adapter promotion eligibility (`lib/browser/site_observations.py`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

use crate::error::BrowserError;
use crate::url_util::{char_len, char_slice, unquote_lossy, val_to_str, PyUrlSplit};

pub const SITE_OBSERVATION_SCHEMA_VERSION: i64 = 1;
pub const SITE_OBSERVATION_OPERATION: &str = "research";
pub const SITE_OBSERVATION_MAX_BYTES: usize = 4_096;
pub const SITE_OBSERVATION_MAX_HINTS: usize = 5;
pub const SITE_OBSERVATION_MAX_SHAPE_ENTRIES: usize = 12;

const STRATEGIES: &[&str] = &[
    "captured_api",
    "hydrated_state",
    "rendered_dom",
    "token_gated_api",
];
const SAFE_METHODS: &[&str] = &["DELETE", "GET", "HEAD", "PATCH", "POST", "PUT"];
const IDENTIFIER_PARENT_SEGMENTS: &[&str] = &[
    "account",
    "accounts",
    "document",
    "documents",
    "employee",
    "employees",
    "item",
    "items",
    "member",
    "members",
    "order",
    "orders",
    "org",
    "organization",
    "organizations",
    "orgs",
    "people",
    "person",
    "profile",
    "profiles",
    "project",
    "projects",
    "team",
    "teams",
    "user",
    "users",
];

static DYNAMIC_SEGMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\d|@|^[0-9a-f]{8}(?:-[0-9a-f-]{8,})?$|^[A-Za-z0-9_-]{33,}$)")
        .expect("dynamic seg regex")
});
static STATIC_SEGMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z_-]{0,39}$").expect("static seg regex"));
static SENSITIVE_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:token|secret|password|passwd|authorization|cookie|credential|session|ticket|sso|api[_-]?key)")
        .expect("sensitive field regex")
});
static OPERATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]*$").expect("op regex"));

pub fn owner_id_int(val: &Value) -> Result<i64, BrowserError> {
    if val.is_boolean() {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    let s = val_to_str(Some(val));
    let n = s
        .trim()
        .parse::<i64>()
        .map_err(|_| BrowserError::value_error("owner_user_id must be a positive integer"))?;
    if n < 1 {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    Ok(n)
}

pub fn origin_of_url(url: &str) -> Result<String, BrowserError> {
    let parts = PyUrlSplit::parse(url)
        .map_err(|_| BrowserError::value_error("site observation URL must be HTTP(S)"))?;
    if !matches!(parts.scheme.as_str(), "http" | "https") {
        return Err(BrowserError::value_error(
            "site observation URL must be HTTP(S)",
        ));
    }
    let Some(raw_host) = parts.hostname() else {
        return Err(BrowserError::value_error(
            "site observation URL must be HTTP(S)",
        ));
    };
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    let port = parts
        .port()
        .map_err(|_| BrowserError::value_error("site observation URL has an invalid port"))?;
    let default_port = if parts.scheme == "https" { 443 } else { 80 };
    let rendered_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let authority = match port {
        None => rendered_host,
        Some(p) if p == default_port => rendered_host,
        Some(p) => format!("{rendered_host}:{p}"),
    };
    Ok(format!("{}://{authority}", parts.scheme))
}

pub fn template_path(url: &str) -> String {
    let path = PyUrlSplit::parse(url).map(|p| p.path).unwrap_or_default();
    let mut segments: Vec<String> = Vec::new();
    let mut hide_next_segment = false;
    let mut prior_static_segment = String::new();
    for raw_seg in path.split('/') {
        if raw_seg.is_empty() {
            continue;
        }
        let unquoted = unquote_lossy(raw_seg);
        let seg = char_slice(&unquoted, 160);
        let sensitive = SENSITIVE_FIELD_RE.is_match(seg);
        let prior_is_parent = IDENTIFIER_PARENT_SEGMENTS
            .binary_search(&prior_static_segment.as_str())
            .is_ok();
        let current_static = if hide_next_segment
            || prior_is_parent
            || sensitive
            || DYNAMIC_SEGMENT_RE.is_match(seg)
            || !STATIC_SEGMENT_RE.is_match(seg)
        {
            segments.push("{segment}".to_owned());
            String::new()
        } else {
            let lower = seg.to_ascii_lowercase();
            segments.push(lower.clone());
            lower
        };
        hide_next_segment = sensitive;
        prior_static_segment = current_static;
        if segments.len() >= 24 {
            segments.push("{truncated}".to_owned());
            break;
        }
    }
    let route = format!("/{}", segments.join("/"));
    let sliced = char_slice(&route, 512);
    if sliced.is_empty() {
        "/".to_owned()
    } else {
        sliced.to_owned()
    }
}

pub fn site_observation_identity(url: &str, operation: &str) -> Result<Value, BrowserError> {
    let op = operation.trim().to_ascii_lowercase();
    if op.is_empty() || char_len(&op) > 64 || !OPERATION_RE.is_match(&op) {
        return Err(BrowserError::value_error(
            "invalid site observation operation",
        ));
    }
    Ok(json!({
        "origin": origin_of_url(url)?,
        "route_family": template_path(url),
        "operation": op,
    }))
}

fn safe_shape(shape: Option<&Value>) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(map) = shape.and_then(Value::as_object) else {
        return result;
    };
    for (raw_path, raw_desc) in map {
        if result.len() >= SITE_OBSERVATION_MAX_SHAPE_ENTRIES {
            break;
        }
        let mut path = char_slice(raw_path, 240).to_owned();
        let desc_raw = val_to_str(Some(raw_desc));
        let desc = char_slice(&desc_raw, 80).to_owned();
        if path.is_empty() || desc.is_empty() {
            continue;
        }
        if SENSITIVE_FIELD_RE.is_match(&path) {
            path = "$.[sensitive]".to_owned();
        }
        result.insert(path, Value::String(desc));
    }
    result
}

fn distill_hints(analysis: &Value) -> Vec<Value> {
    let candidates = analysis
        .as_object()
        .and_then(|m| m.get("network"))
        .and_then(Value::as_object)
        .and_then(|n| n.get("candidates"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut hints = Vec::new();
    for cand in candidates {
        let Some(cm) = cand.as_object() else { continue };
        let verdict = cm.get("verdict").and_then(Value::as_str).unwrap_or("");
        if !matches!(verdict, "likely_data" | "maybe_data") {
            continue;
        }
        let method_raw = val_to_str(cm.get("method"));
        let method = if method_raw.is_empty() {
            "GET".to_owned()
        } else {
            method_raw.to_ascii_uppercase()
        };
        if SAFE_METHODS.binary_search(&method.as_str()).is_err() {
            continue;
        }
        let url = val_to_str(cm.get("url"));
        let Ok(ep_origin) = origin_of_url(&url) else {
            continue;
        };
        let path_tmpl = template_path(&url);
        let score = cm
            .get("real_data_score")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        hints.push(json!({
            "method": method,
            "origin": ep_origin,
            "path_template": path_tmpl,
            "shape_summary": Value::Object(safe_shape(cm.get("shape"))),
            "score": score,
            "passive_only": true,
        }));
        if hints.len() >= SITE_OBSERVATION_MAX_HINTS {
            break;
        }
    }
    hints
}

pub fn distill_site_observation(analysis: &Value, elapsed_ms: i64) -> Result<Value, BrowserError> {
    let strategy = analysis
        .as_object()
        .and_then(|m| m.get("strategy"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if STRATEGIES.binary_search(&strategy).is_err() {
        return Err(BrowserError::value_error(
            "invalid site observation strategy",
        ));
    }
    let anti_bot = analysis
        .as_object()
        .and_then(|m| m.get("anti_bot"))
        .and_then(Value::as_object);
    let capture = analysis
        .as_object()
        .and_then(|m| m.get("network"))
        .and_then(Value::as_object)
        .and_then(|n| n.get("capture"))
        .and_then(Value::as_object);
    let vendor = if anti_bot
        .and_then(|a| a.get("detected"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        char_slice(&val_to_str(anti_bot.and_then(|a| a.get("vendor"))), 64).to_owned()
    } else {
        String::new()
    };
    let mut observation = json!({
        "schema_version": SITE_OBSERVATION_SCHEMA_VERSION,
        "strategy": strategy,
        "api_hints": distill_hints(analysis),
        "anti_bot_vendor": vendor,
        "auth_signal": if strategy == "token_gated_api" { "challenge" } else { "none" },
        "elapsed_ms": elapsed_ms.clamp(0, 120_000),
        "capture_hint_used": capture.and_then(|c| c.get("priority_hint_count")).and_then(Value::as_i64).unwrap_or(0) > 0,
        "capture_hint_matched": capture.and_then(|c| c.get("priority_body_matches")).and_then(Value::as_i64).unwrap_or(0) > 0,
    });
    loop {
        let encoded = serde_json::to_string(&observation).unwrap_or_default();
        if encoded.len() <= SITE_OBSERVATION_MAX_BYTES {
            break;
        }
        let arr = observation["api_hints"].as_array_mut().unwrap();
        if arr.pop().is_none() {
            return Err(BrowserError::value_error(
                "site observation exceeds its byte budget",
            ));
        }
    }
    Ok(observation)
}

pub fn render_site_observation(observation: Option<&Value>) -> String {
    let Some(obs) = observation.and_then(Value::as_object) else {
        return String::new();
    };
    let strategy = obs
        .get("strategy")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let conf = obs
        .get("confidence_milli")
        .and_then(Value::as_i64)
        .unwrap_or(0) as f64
        / 1000.0;
    let status = obs
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let mut lines = vec![
        "Prior site observation (advisory; current access and evidence must be revalidated):"
            .to_owned(),
        format!("- strategy={strategy} confidence={conf:.2} status={status}"),
    ];
    let vendor = val_to_str(obs.get("anti_bot_vendor"));
    if !vendor.is_empty() {
        lines.push(format!(
            "- previously observed anti-bot vendor={vendor}; do not skip live detection"
        ));
    }
    if let Some(hints) = obs.get("api_hints").and_then(Value::as_array) {
        if !hints.is_empty() {
            lines.push("- passive capture hints (never replay automatically):".to_owned());
            for hint in hints.iter().take(SITE_OBSERVATION_MAX_HINTS) {
                let Some(hm) = hint.as_object() else { continue };
                let method = hm
                    .get("method")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("GET");
                let origin = val_to_str(hm.get("origin"));
                let tmpl = hm
                    .get("path_template")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/");
                let score = hm.get("score").and_then(Value::as_f64).unwrap_or(0.0);
                lines.push(format!("  - {method} {origin}{tmpl} score={score:.2}"));
            }
        }
    }
    char_slice(&lines.join("\n"), 1_600).to_owned()
}

pub fn render_adapter_promotion(observation: Option<&Value>) -> String {
    let Some(obs) = observation.and_then(Value::as_object) else {
        return String::new();
    };
    if obs.get("status").and_then(Value::as_str) != Some("active") {
        return String::new();
    }
    let visits = obs.get("visit_count").and_then(Value::as_i64).unwrap_or(0);
    let successes = obs
        .get("successful_visits")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let hinted = obs
        .get("hinted_visits")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let matched = obs
        .get("hint_match_visits")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let conf = obs
        .get("confidence_milli")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if visits < 5
        || (successes as f64) / (visits.max(1) as f64) < 0.8
        || conf < 900
        || hinted < 2
        || (matched as f64) / (hinted as f64) < 0.8
    {
        return String::new();
    }
    "Adapter promotion candidate: this route has stable, repeatedly verified passive data evidence. Generate only a non-executable adapter skeleton; a human must review and test any handler before registration.".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_template_path_strips_ids_and_secrets() {
        assert_eq!(
            template_path("https://a.test/users/alice/projects/12345/items/foo"),
            "/users/{segment}/projects/{segment}/items/{segment}"
        );
        assert_eq!(
            template_path("https://a.test/api/token/abcde/feed"),
            "/api/{segment}/{segment}/feed"
        );
    }
}
