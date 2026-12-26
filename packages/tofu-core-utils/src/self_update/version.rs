//! Semver parsing, failure backoff, proxy refusal classification, and release/upstream version selection.

#[cfg(test)]
use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
#[cfg(test)]
use serde_json::{json, Value};

#[cfg(test)]
use crate::error::CoreUtilsResult;
#[cfg(test)]
use crate::self_update::{opt_bool, opt_i64, opt_str, opt_str_vec, py_repr_str, truncate_chars};

fn semver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^v?([0-9]+)\.([0-9]+)\.([0-9]+)").expect("valid semver regex"))
}

/// SemVer 2.0.0 pre-release identifier with strict precedence:
/// numeric identifiers sort numerically before alphanumeric identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreReleaseId {
    Numeric(u64),
    AlphaNum(String),
}

impl Ord for PreReleaseId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => std::cmp::Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => std::cmp::Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Full SemVer 2.0.0 version implementing exact pre-release precedence
/// (e.g. `0.20.0-alpha.1 < 0.20.0-rc1 < 0.20.0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre_release: Vec<PreReleaseId>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.pre_release.is_empty(), other.pre_release.is_empty()) {
                    (true, true) => std::cmp::Ordering::Equal,
                    // A release version has HIGHER precedence than a pre-release of the same tuple.
                    (true, false) => std::cmp::Ordering::Greater,
                    (false, true) => std::cmp::Ordering::Less,
                    (false, false) => self.pre_release.cmp(&other.pre_release),
                },
            )
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parse a full SemVer 2.0.0 version string (preserving pre-release precedence
/// and ignoring `+build` metadata per SemVer 2.0.0 §10-11).
pub fn parse_semver_full(tag: &str) -> Option<SemVer> {
    let trimmed = tag.trim();
    let rest = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let (without_build, build_part) = match rest.split_once('+') {
        Some((before, build)) => (before, Some(build)),
        None => (rest, None),
    };
    if let Some(build) = build_part {
        if build.is_empty()
            || !build.split('.').all(|seg| {
                !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
    }
    let (core, pre_part) = match without_build.split_once('-') {
        Some((before, pre)) => (before, Some(pre)),
        None => (without_build, None),
    };
    let mut nums = core.split('.');
    let major_s = nums.next()?;
    let minor_s = nums.next()?;
    let patch_s = nums.next()?;
    if nums.next().is_some()
        || [major_s, minor_s, patch_s]
            .iter()
            .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let major = major_s.parse::<u64>().ok()?;
    let minor = minor_s.parse::<u64>().ok()?;
    let patch = patch_s.parse::<u64>().ok()?;
    let mut pre_release = Vec::new();
    if let Some(pre) = pre_part {
        if pre.is_empty() {
            return None;
        }
        for part in pre.split('.') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return None;
            }
            if part.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = part.parse::<u64>() {
                    pre_release.push(PreReleaseId::Numeric(n));
                } else {
                    pre_release.push(PreReleaseId::AlphaNum(part.to_owned()));
                }
            } else {
                pre_release.push(PreReleaseId::AlphaNum(part.to_owned()));
            }
        }
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre_release,
    })
}

/// Read the numeric release version from a version string or Git tag.
pub fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let caps = semver_re().captures(tag.trim())?;
    let major = caps.get(1)?.as_str().parse::<u64>().ok()?;
    let minor = caps.get(2)?.as_str().parse::<u64>().ok()?;
    let patch = caps.get(3)?.as_str().parse::<u64>().ok()?;
    Some((major, minor, patch))
}

#[cfg(test)]
pub(crate) fn format_semver(v: (u64, u64, u64)) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

#[cfg(test)]
pub fn op_eval_failure_backoff(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = opt_str(payload, "raw_interval").unwrap_or("60");
    let (backoff, invalid_interval) = match raw.trim().parse::<f64>() {
        Ok(v) if v.is_nan() => (0.0, false),
        Ok(v) => (v.max(0.0), false),
        Err(_) => (60.0, true),
    };

    let has_error = payload.get("error").is_some_and(|v| !v.is_null());
    if !has_error {
        return Ok(json!({
            "cached": false,
            "age": 0.0,
            "backoff": backoff,
            "invalid_interval": invalid_interval,
        }));
    }

    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let ts = payload.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
    let age = now - ts;
    let cached = age < backoff;
    Ok(json!({
        "cached": cached,
        "age": if cached { age } else { 0.0 },
        "backoff": backoff,
        "invalid_interval": invalid_interval,
    }))
}

#[cfg(test)]
pub fn op_classify_network_error(payload: &Value) -> CoreUtilsResult<Value> {
    let is_proxy_error = opt_bool(payload, "is_proxy_error").unwrap_or(false);
    let text = opt_str(payload, "text").unwrap_or("");
    let lower = text.to_lowercase();
    let is_refusal =
        is_proxy_error || (lower.contains("tunnel connection failed") && lower.contains("403"));
    Ok(json!({
        "is_proxy_tunnel_refusal": is_refusal,
        "error": {
            "kind": "network",
            "detail": truncate_chars(text, 300),
        },
        "short_detail": truncate_chars(text, 200),
        "brief_detail": truncate_chars(text, 160),
    }))
}

#[cfg(test)]
pub fn op_plan_proxy_failover(payload: &Value) -> CoreUtilsResult<Value> {
    let raw_urls = opt_str_vec(payload, "urls");
    let first_exc_text = opt_str(payload, "first_exc_text").unwrap_or("");
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for url in raw_urls {
        if !url.is_empty() && seen.insert(url.clone()) {
            urls.push(url);
        }
    }
    let try_direct = urls.is_empty();
    Ok(json!({
        "urls": urls,
        "try_direct": try_direct,
        "exhausted_error": {
            "kind": "network",
            "detail": truncate_chars(first_exc_text, 300),
        },
        "brief_exc": truncate_chars(first_exc_text, 160),
        "direct_exc": truncate_chars(first_exc_text, 200),
    }))
}

#[cfg(test)]
pub fn op_select_latest_release_tag(payload: &Value) -> CoreUtilsResult<Value> {
    let status_code = opt_i64(payload, "status_code").unwrap_or(200);
    let tags_url = opt_str(payload, "tags_url").unwrap_or("");
    let update_repo = opt_str(payload, "update_repo").unwrap_or("");

    if status_code != 200 {
        let kind = if status_code == 403 || status_code == 429 {
            "rate_limited"
        } else {
            "http"
        };
        return Ok(json!({
            "payload": Value::Null,
            "error": {
                "kind": kind,
                "status": status_code,
                "detail": format!("HTTP {status_code} from {tags_url}"),
            },
            "log_kind": "http_status",
        }));
    }

    let mut best_tag: Option<String> = None;
    let mut best_ver: Option<SemVer> = None;
    if let Some(entries) = payload.get("tags").and_then(Value::as_array) {
        for entry in entries {
            let Some(name) = entry
                .as_object()
                .and_then(|m| m.get("name"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(parsed) = parse_semver_full(name) else {
                continue;
            };
            if best_ver.as_ref().is_none_or(|cur| &parsed > cur) {
                best_ver = Some(parsed);
                best_tag = Some(name.to_owned());
            }
        }
    }

    match (best_tag, best_ver) {
        (Some(tag), Some(ver)) => Ok(json!({
            "payload": {
                "tag": tag,
                "version": format_semver((ver.major, ver.minor, ver.patch)),
            },
            "error": Value::Null,
            "log_kind": Value::Null,
        })),
        _ => Ok(json!({
            "payload": Value::Null,
            "error": {
                "kind": "no_tags",
                "detail": update_repo,
            },
            "log_kind": "no_tags",
        })),
    }
}

#[cfg(test)]
pub fn op_eval_upstream_version(payload: &Value) -> CoreUtilsResult<Value> {
    let remote = opt_str(payload, "remote").unwrap_or("");
    let branch = opt_str(payload, "branch").unwrap_or("");
    let stage = opt_str(payload, "stage").unwrap_or("");
    let source = format!("{remote} {branch}");

    let failed = |kind: &str, detail: &str| -> CoreUtilsResult<Value> {
        Ok(json!({
            "ok": false,
            "payload": Value::Null,
            "error": {
                "kind": kind,
                "detail": truncate_chars(detail.trim(), 300),
            },
        }))
    };

    match stage {
        "exception" => {
            let detail = opt_str(payload, "exc_detail").unwrap_or("");
            failed("network", detail)
        }
        "fetch" => {
            let rc = opt_i64(payload, "returncode").unwrap_or(1);
            if rc != 0 {
                let stderr = opt_str(payload, "stderr").unwrap_or("");
                let stdout = opt_str(payload, "stdout").unwrap_or("");
                let detail = if !stderr.is_empty() {
                    stderr.to_owned()
                } else if !stdout.is_empty() {
                    stdout.to_owned()
                } else {
                    format!("git fetch exited {rc}")
                };
                return failed("network", &detail);
            }
            Ok(json!({"ok": true, "payload": Value::Null, "error": Value::Null}))
        }
        "rev_parse" => {
            let rc = opt_i64(payload, "returncode").unwrap_or(1);
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            let commit = stdout.trim();
            if rc != 0 || commit.is_empty() {
                let stderr = opt_str(payload, "stderr").unwrap_or("");
                let detail = if !stderr.is_empty() {
                    stderr
                } else {
                    "FETCH_HEAD is unreadable"
                };
                return failed("network", detail);
            }
            Ok(json!({
                "ok": true,
                "commit": commit,
                "payload": Value::Null,
                "error": Value::Null,
            }))
        }
        "cat_file" => {
            let rc = opt_i64(payload, "returncode").unwrap_or(1);
            let commit = opt_str(payload, "commit").unwrap_or("");
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            if rc != 0 {
                return failed(
                    "no_tags",
                    &format!("{source}: commit {commit} has no VERSION file"),
                );
            }
            let Some(parsed) = parse_semver(stdout) else {
                let sample = truncate_chars(stdout.trim(), 40);
                return failed(
                    "parse",
                    &format!("{source}: VERSION {} is not semver", py_repr_str(&sample)),
                );
            };
            Ok(json!({
                "ok": true,
                "payload": {
                    "tag": commit,
                    "version": format_semver(parsed),
                },
                "error": Value::Null,
            }))
        }
        _ => failed("network", &format!("unknown upstream stage: {stage}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_handles_prefix_whitespace_and_suffix() {
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("  0.16.4\n"), Some((0, 16, 4)));
        assert_eq!(parse_semver("v2.10.0-rc1"), Some((2, 10, 0)));
        assert_eq!(parse_semver("V1.2.3"), None);
        assert_eq!(parse_semver("not-semver"), None);
    }

    #[test]
    fn failure_backoff_respects_window_and_invalid_env() {
        let warm = op_eval_failure_backoff(&json!({
            "raw_interval": "60",
            "now": 110.0,
            "ts": 100.0,
            "error": {"kind": "network", "detail": "down"},
        }))
        .unwrap();
        assert_eq!(warm["cached"], true);
        assert_eq!(warm["age"], 10.0);

        let expired = op_eval_failure_backoff(&json!({
            "raw_interval": "bad",
            "now": 200.0,
            "ts": 100.0,
            "error": {"kind": "network", "detail": "down"},
        }))
        .unwrap();
        assert_eq!(expired["cached"], false);
        assert_eq!(expired["invalid_interval"], true);
        assert_eq!(expired["backoff"], 60.0);
    }

    #[test]
    fn proxy_refusal_and_failover_planning() {
        let cls = op_classify_network_error(&json!({
            "is_proxy_error": false,
            "text": "Tunnel connection failed: 403 Forbidden",
        }))
        .unwrap();
        assert_eq!(cls["is_proxy_tunnel_refusal"], true);

        let plan = op_plan_proxy_failover(&json!({
            "urls": ["http://gw1:8080", "http://gw1:8080", "http://gw2:8080"],
            "first_exc_text": "ProxyError 403",
        }))
        .unwrap();
        assert_eq!(plan["urls"], json!(["http://gw1:8080", "http://gw2:8080"]));
        assert_eq!(plan["try_direct"], false);

        let empty = op_plan_proxy_failover(&json!({
            "urls": [],
            "first_exc_text": "ProxyError 403",
        }))
        .unwrap();
        assert_eq!(empty["try_direct"], true);
    }

    #[test]
    fn select_latest_release_picks_highest_semver_and_classifies_http() {
        let ok = op_select_latest_release_tag(&json!({
            "status_code": 200,
            "tags": [
                {"name": "nightly"},
                {"name": "v0.9.9"},
                {"name": "v0.10.1"},
                {"name": "v0.10.0"},
            ],
            "tags_url": "https://api.github.com/repos/rangehow/ToFu/tags",
            "update_repo": "rangehow/ToFu",
        }))
        .unwrap();
        assert_eq!(
            ok["payload"],
            json!({"tag": "v0.10.1", "version": "0.10.1"})
        );
        assert!(ok["error"].is_null());

        let limited = op_select_latest_release_tag(&json!({
            "status_code": 403,
            "tags": Value::Null,
            "tags_url": "https://api.github.com/repos/rangehow/ToFu/tags",
            "update_repo": "rangehow/ToFu",
        }))
        .unwrap();
        assert_eq!(limited["error"]["kind"], "rate_limited");
        assert_eq!(limited["error"]["status"], 403);
    }

    #[test]
    fn eval_upstream_version_handles_all_stages() {
        let rev = op_eval_upstream_version(&json!({
            "remote": "origin",
            "branch": "master",
            "stage": "rev_parse",
            "returncode": 0,
            "stdout": "deadbeef\n",
            "stderr": "",
        }))
        .unwrap();
        assert_eq!(rev["ok"], true);
        assert_eq!(rev["commit"], "deadbeef");

        let ok = op_eval_upstream_version(&json!({
            "remote": "origin",
            "branch": "master",
            "stage": "cat_file",
            "returncode": 0,
            "commit": "deadbeef",
            "stdout": "0.2.0\n",
        }))
        .unwrap();
        assert_eq!(
            ok["payload"],
            json!({"tag": "deadbeef", "version": "0.2.0"})
        );

        let bad = op_eval_upstream_version(&json!({
            "remote": "origin",
            "branch": "master",
            "stage": "cat_file",
            "returncode": 0,
            "commit": "deadbeef",
            "stdout": "oops\n",
        }))
        .unwrap();
        assert_eq!(bad["error"]["kind"], "parse");
        assert!(bad["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("'oops' is not semver"));
    }

    #[test]
    fn parse_semver_full_orders_prereleases_below_final_release() {
        let alpha1 = parse_semver_full("v0.20.0-alpha.1").unwrap();
        let alpha2 = parse_semver_full("0.20.0-alpha.2").unwrap();
        let alpha10 = parse_semver_full("0.20.0-alpha.10").unwrap();
        let rc1 = parse_semver_full("0.20.0-rc1+build.9").unwrap();
        let final_rel = parse_semver_full("v0.20.0").unwrap();
        assert!(alpha1 < alpha2);
        assert!(alpha2 < alpha10);
        assert!(alpha10 < rc1);
        assert!(rc1 < final_rel);
        assert_eq!(
            parse_semver_full("0.20.0+abc"),
            parse_semver_full("0.20.0+xyz")
        );
        assert!(parse_semver_full("0.20.0-").is_none());
        assert!(parse_semver_full("0.20.0+").is_none());

        let selected = op_select_latest_release_tag(&json!({
            "status_code": 200,
            "tags": [
                {"name": "v0.20.0-rc1"},
                {"name": "v0.20.0"},
                {"name": "v0.20.0-alpha.9"},
            ],
            "tags_url": "https://api.github.com/repos/rangehow/ToFu/tags",
            "update_repo": "rangehow/ToFu",
        }))
        .unwrap();
        assert_eq!(selected["payload"]["tag"], "v0.20.0");
    }
}
