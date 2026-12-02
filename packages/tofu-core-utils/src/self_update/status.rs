//! Runtime-state classification, working-tree porcelain parsing, and check payload assembly.

use serde_json::{json, Value};

use crate::error::CoreUtilsResult;
use crate::self_update::version::parse_semver;
use crate::self_update::{opt_bool, opt_str, opt_str_vec, py_splitlines};

pub(crate) fn normalize_rel(rel: &str) -> String {
    let replaced = rel.replace('\\', "/");
    replaced.strip_prefix("./").unwrap_or(&replaced).to_owned()
}

pub(crate) fn is_agent_artifact_segment(seg: &str) -> bool {
    !seg.is_empty() && seg.starts_with(".tofu")
}

pub(crate) fn matches_prefixes(rel: &str, prefixes: &[String]) -> bool {
    for p in prefixes {
        if let Some(dir) = p.strip_suffix('/') {
            if rel == dir || rel.starts_with(p.as_str()) {
                return true;
            }
        } else if rel.starts_with(p.as_str()) {
            return true;
        }
    }
    false
}

pub(crate) fn is_skipped_path(rel: &str, prefixes: &[String]) -> bool {
    let norm = normalize_rel(rel);
    if norm.is_empty() {
        return false;
    }
    if norm
        .split('/')
        .filter(|s| !s.is_empty())
        .any(is_agent_artifact_segment)
    {
        return true;
    }
    matches_prefixes(&norm, prefixes)
}

pub fn op_parse_working_tree_status(payload: &Value) -> CoreUtilsResult<Value> {
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let runtime_prefixes = opt_str_vec(payload, "runtime_prefixes");
    let mut blocking: Vec<String> = Vec::new();
    let mut runtime: i64 = 0;

    for line in py_splitlines(stdout) {
        if line.trim().is_empty() {
            continue;
        }
        let rest: String = line.chars().skip(3).collect();
        let mut path = rest.trim();
        if let Some((_, dest)) = path.split_once(" -> ") {
            path = dest.trim();
        }
        let path = path.trim_matches('"');
        if is_skipped_path(path, &runtime_prefixes) {
            runtime += 1;
        } else {
            blocking.push(path.to_owned());
        }
    }

    Ok(json!({
        "clean": blocking.is_empty(),
        "blocking": blocking,
        "runtime": runtime,
    }))
}

fn error_fallback_message(kind: &str) -> &'static str {
    match kind {
        "network" => "Could not reach GitHub to check for updates (network/connection error).",
        "rate_limited" => "GitHub rate-limited the update check. Try again in a few minutes.",
        "http" => "GitHub returned an unexpected response to the update check.",
        "parse" => "GitHub returned an unreadable response to the update check.",
        "no_tags" => "The update repository has no released versions yet.",
        _ => "Could not determine the latest release.",
    }
}

pub fn op_build_check_payload(payload: &Value) -> CoreUtilsResult<Value> {
    let current = opt_str(payload, "current").unwrap_or("0.0.0");
    let is_git = opt_bool(payload, "git_available").unwrap_or(false);
    let repo = opt_str(payload, "repo").unwrap_or("");
    let method = if is_git { "git" } else { "tarball" };

    let latest_obj = payload.get("latest").and_then(Value::as_object);
    let Some(latest_map) = latest_obj else {
        let err_map = payload.get("error").and_then(Value::as_object);
        let kind = err_map
            .and_then(|m| m.get("kind"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("network");
        let detail = err_map
            .and_then(|m| m.get("detail"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(json!({
            "current": current,
            "latest": Value::Null,
            "tag": Value::Null,
            "update_available": false,
            "git_available": is_git,
            "update_method": method,
            "dirty": false,
            "blocking": [],
            "runtime_changes": 0,
            "repo": repo,
            "error": error_fallback_message(kind),
            "error_kind": kind,
            "error_detail": detail,
        }));
    };

    let latest_ver = latest_map
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tag = latest_map.get("tag").cloned().unwrap_or(Value::Null);
    let update_available = match (parse_semver(current), parse_semver(latest_ver)) {
        (Some(cur_v), Some(lat_v)) => lat_v > cur_v,
        _ => false,
    };

    let mut dirty = false;
    let mut blocking: Vec<Value> = Vec::new();
    let mut runtime_changes: i64 = 0;
    if let Some(status) = payload
        .get("tree_status")
        .and_then(Value::as_object)
        .filter(|_| is_git)
    {
        let clean = status
            .get("clean")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        dirty = !clean;
        if let Some(items) = status.get("blocking").and_then(Value::as_array) {
            blocking = items.iter().take(20).cloned().collect();
        }
        runtime_changes = status.get("runtime").and_then(Value::as_i64).unwrap_or(0);
    }

    Ok(json!({
        "current": current,
        "latest": latest_ver,
        "tag": tag,
        "update_available": update_available,
        "git_available": is_git,
        "update_method": method,
        "dirty": dirty,
        "blocking": blocking,
        "runtime_changes": runtime_changes,
        "repo": repo,
        "error": Value::Null,
        "error_kind": Value::Null,
        "error_detail": Value::Null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_status_classifies_blocking_renames_and_runtime_churn() {
        let prefixes = vec![
            ".tofu/".to_owned(),
            "data/".to_owned(),
            "logs/".to_owned(),
            "lib/.project_sessions/".to_owned(),
        ];
        let res = op_parse_working_tree_status(&json!({
            "stdout": " M .tofu/skills/mine.md\n M data/app.db\nR  old.py -> \"lib/new.py\"\n?? lib/.project_sessions/s1/mod.json\n M server.py\n",
            "runtime_prefixes": prefixes,
        }))
        .unwrap();
        assert_eq!(res["clean"], false);
        assert_eq!(res["runtime"], 3);
        assert_eq!(res["blocking"], json!(["lib/new.py", "server.py"]));
    }

    #[test]
    fn check_payload_handles_success_and_error_envelopes() {
        let ok = op_build_check_payload(&json!({
            "current": "0.16.0",
            "git_available": true,
            "repo": "rangehow/ToFu",
            "latest": {"tag": "v0.17.0", "version": "0.17.0"},
            "error": Value::Null,
            "tree_status": {"clean": false, "blocking": ["server.py"], "runtime": 2},
        }))
        .unwrap();
        assert_eq!(ok["update_available"], true);
        assert_eq!(ok["update_method"], "git");
        assert_eq!(ok["dirty"], true);
        assert_eq!(ok["blocking"], json!(["server.py"]));
        assert_eq!(ok["runtime_changes"], 2);
        assert!(ok["error"].is_null());

        let err = op_build_check_payload(&json!({
            "current": "0.16.0",
            "git_available": false,
            "repo": "rangehow/ToFu",
            "latest": Value::Null,
            "error": {"kind": "rate_limited", "detail": "HTTP 403"},
            "tree_status": Value::Null,
        }))
        .unwrap();
        assert_eq!(err["update_method"], "tarball");
        assert_eq!(err["error_kind"], "rate_limited");
        assert!(err["error"].as_str().unwrap().contains("rate-limited"));
    }
}
