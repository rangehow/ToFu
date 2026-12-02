//! Git executable candidate planning, progress parsing, repo observation, upstream & GitHub URL matching.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::CoreUtilsResult;
use crate::self_update::{opt_bool, opt_i64, opt_str, opt_str_vec, py_splitlines};

fn git_progress_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<phase>[A-Za-z][A-Za-z ]+?):\s+(?P<pct>[0-9]+)%")
            .expect("valid git progress regex")
    })
}

fn github_repo_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:(?:https?|git|ssh|git\+ssh|ssh\+git)://(?:[^@/]+@)?github\.com(?::\d+)?/|(?:[^@/:]+@)?github\.com:/?)(?P<repo>[^/:]+/[^/]+?)(?:\.git)?/?$",
        )
        .expect("valid github repo url regex")
    })
}

fn join_windows(base: &str, suffix: &str) -> String {
    let trimmed = base.trim_end_matches(['\\', '/']);
    format!("{trimmed}\\{suffix}")
}

pub fn op_git_candidate_paths(payload: &Value) -> CoreUtilsResult<Value> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    let mut push = |item: String| {
        if !item.is_empty() && seen.insert(item.clone()) {
            candidates.push(item);
        }
    };

    if let Some(initial) = opt_str(payload, "initial") {
        push(initial.to_owned());
    }
    for entry in opt_str_vec(payload, "path_matches") {
        push(entry);
    }
    if opt_bool(payload, "is_windows").unwrap_or(false) {
        for base in opt_str_vec(payload, "windows_bases") {
            if !base.is_empty() {
                push(join_windows(&base, "Git\\cmd\\git.exe"));
                push(join_windows(&base, "Git\\bin\\git.exe"));
            }
        }
    }

    Ok(json!({"candidates": candidates}))
}

pub fn op_git_validate_version(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = opt_i64(payload, "returncode").unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    Ok(json!({"valid": rc == 0 && stdout.starts_with("git version ")}))
}

pub fn op_git_streaming_argv(payload: &Value) -> CoreUtilsResult<Value> {
    let exe = opt_str(payload, "exe").unwrap_or("git");
    let args = opt_str_vec(payload, "args");
    let mut argv = Vec::with_capacity(args.len() + 2);
    argv.push(exe.to_owned());
    let has_progress = args.iter().any(|a| a == "--progress");
    argv.extend(args);
    if !has_progress {
        argv.push("--progress".to_owned());
    }
    Ok(json!({"argv": argv}))
}

pub fn op_parse_git_progress(payload: &Value) -> CoreUtilsResult<Value> {
    let line = opt_str(payload, "line").unwrap_or("").trim();
    let Some(caps) = git_progress_re().captures(line) else {
        return Ok(Value::Null);
    };
    let phase = caps.name("phase").map_or("", |m| m.as_str()).trim();
    let pct = caps
        .name("pct")
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .unwrap_or(0);
    Ok(json!({"phase": phase, "pct": pct}))
}

pub fn op_parse_repo_observation(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = opt_i64(payload, "returncode").unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let lines = py_splitlines(stdout);
    let discovered = !lines.is_empty();
    let head = if rc == 0 && lines.len() > 1 {
        let trimmed = lines[1].trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    } else {
        None
    };
    Ok(json!({"discovered": discovered, "head": head}))
}

pub fn op_parse_symbolic_ref(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = opt_i64(payload, "returncode").unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let reference = stdout.trim();
    if rc != 0 {
        return Ok(json!({"branch": Value::Null}));
    }
    let branch = reference.strip_prefix("refs/heads/");
    Ok(json!({"branch": branch}))
}

pub fn op_parse_branch_upstream(payload: &Value) -> CoreUtilsResult<Value> {
    let remote_rc = opt_i64(payload, "remote_rc").unwrap_or(1);
    let remote_stdout = opt_str(payload, "remote_stdout").unwrap_or("");
    let merge_rc = opt_i64(payload, "merge_rc").unwrap_or(1);
    let merge_stdout = opt_str(payload, "merge_stdout").unwrap_or("");

    let remote_name = if remote_rc == 0 {
        remote_stdout.trim()
    } else {
        ""
    };
    let merge_ref = if merge_rc == 0 {
        merge_stdout.trim()
    } else {
        ""
    };
    if remote_name.is_empty() || merge_ref.is_empty() {
        return Ok(Value::Null);
    }
    let branch = merge_ref.strip_prefix("refs/heads/").unwrap_or(merge_ref);
    Ok(json!({"remote": remote_name, "branch": branch}))
}

pub fn op_resolve_update_upstream(payload: &Value) -> CoreUtilsResult<Value> {
    let non_empty = |key: &str| opt_str(payload, key).filter(|s| !s.is_empty());
    let fallback_remote = opt_str(payload, "fallback_remote").unwrap_or("origin");
    let fallback_branch = opt_str(payload, "fallback_branch").unwrap_or("main");
    let remote = non_empty("override_remote")
        .or_else(|| non_empty("tracked_remote"))
        .unwrap_or(fallback_remote);
    let branch = non_empty("override_branch")
        .or_else(|| non_empty("tracked_branch"))
        .unwrap_or(fallback_branch);
    Ok(json!({"remote": remote, "branch": branch}))
}

pub fn op_is_official_github_url(payload: &Value) -> CoreUtilsResult<Value> {
    let url = opt_str(payload, "url").unwrap_or("").trim();
    let update_repo = opt_str(payload, "update_repo").unwrap_or("");
    let matched = github_repo_url_re()
        .captures(url)
        .and_then(|caps| caps.name("repo"))
        .is_some_and(|m| m.as_str().to_lowercase() == update_repo.to_lowercase());
    Ok(Value::Bool(matched))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_paths_dedupes_and_adds_windows_defaults() {
        let res = op_git_candidate_paths(&json!({
            "initial": "/broken/git",
            "path_matches": ["/broken/git", "/working/git"],
            "is_windows": true,
            "windows_bases": ["C:\\Program Files", ""],
        }))
        .unwrap();
        assert_eq!(
            res["candidates"],
            json!([
                "/broken/git",
                "/working/git",
                "C:\\Program Files\\Git\\cmd\\git.exe",
                "C:\\Program Files\\Git\\bin\\git.exe",
            ])
        );
    }

    #[test]
    fn git_progress_parses_phase_and_percent() {
        let p = op_parse_git_progress(&json!({
            "line": "Receiving objects:  73% (1234/1690), 5.23 MiB | 1.20 MiB/s"
        }))
        .unwrap();
        assert_eq!(p, json!({"phase": "Receiving objects", "pct": 73}));

        let none = op_parse_git_progress(&json!({"line": "Already up to date."})).unwrap();
        assert!(none.is_null());
    }

    #[test]
    fn repo_observation_matches_committed_unborn_and_missing() {
        let committed = op_parse_repo_observation(&json!({
            "returncode": 0,
            "stdout": ".git\nabcdef0123456789\n",
        }))
        .unwrap();
        assert_eq!(
            committed,
            json!({"discovered": true, "head": "abcdef0123456789"})
        );

        let unborn = op_parse_repo_observation(&json!({
            "returncode": 128,
            "stdout": ".git\n",
        }))
        .unwrap();
        assert_eq!(unborn, json!({"discovered": true, "head": Value::Null}));

        let missing = op_parse_repo_observation(&json!({
            "returncode": 128,
            "stdout": "",
        }))
        .unwrap();
        assert_eq!(missing, json!({"discovered": false, "head": Value::Null}));
    }

    #[test]
    fn official_github_url_matches_all_canonical_forms() {
        let repo = "rangehow/ToFu";
        for (url, expected) in [
            ("https://github.com/rangehow/ToFu.git", true),
            ("http://github.com/rangehow/ToFu/", true),
            ("https://user:token@github.com/rangehow/ToFu.git", true),
            ("ssh://git@github.com:22/rangehow/ToFu.git", true),
            ("git@github.com:rangehow/ToFu.git", true),
            ("https://github.com/RANGEHOW/TOFU.git", true),
            ("ssh://git@git.example.test/~team/tofu.git", false),
            ("https://github.com/rangehow/ToFu-fork.git", false),
            ("https://github.com/rangehow/ToFu/extra.git", false),
            ("https://github.com.example.test/rangehow/ToFu.git", false),
            ("git@notgithub.com:rangehow/ToFu.git", false),
            ("/srv/mirrors/github.com/rangehow/ToFu.git", false),
        ] {
            let res = op_is_official_github_url(&json!({
                "url": url,
                "update_repo": repo,
            }))
            .unwrap();
            assert_eq!(res, Value::Bool(expected), "failed for {url}");
        }
    }
}
