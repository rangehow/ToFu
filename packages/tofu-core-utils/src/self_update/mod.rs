//! Pure-Rust `self_update` domain module (`su_*` RPC operations).

mod apply;
mod git;
mod requirements;
mod status;
mod version;

pub use version::parse_semver;

use std::fmt::Write as _;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "su_parse_semver",
    "su_eval_failure_backoff",
    "su_classify_network_error",
    "su_plan_proxy_failover",
    "su_select_latest_release_tag",
    "su_eval_upstream_version",
    "su_git_candidate_paths",
    "su_git_validate_version",
    "su_git_streaming_argv",
    "su_parse_git_progress",
    "su_parse_repo_observation",
    "su_parse_symbolic_ref",
    "su_parse_branch_upstream",
    "su_resolve_update_upstream",
    "su_is_official_github_url",
    "su_parse_working_tree_status",
    "su_build_check_payload",
    "su_requirements_plan_check",
    "su_requirements_eval_diff",
    "su_requirements_eval_install",
    "su_validate_tar_members",
    "su_tarball_init",
    "su_tarball_check_response",
    "su_tarball_format_progress",
    "su_tarball_eval_download",
    "su_prepare_tarball_overlay",
    "su_verify_landed_py_integrity",
    "su_tarball_overlay_error",
    "su_tarball_finalize_overlay",
    "su_git_apply_init",
    "su_git_progress_step",
    "su_git_eval_pull",
    "su_git_eval_post_pull",
    "su_eval_deps_result",
    "su_eval_engine_prep",
    "su_apply_no_release_result",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "su_parse_semver" => version::op_parse_semver(payload),
        "su_eval_failure_backoff" => version::op_eval_failure_backoff(payload),
        "su_classify_network_error" => version::op_classify_network_error(payload),
        "su_plan_proxy_failover" => version::op_plan_proxy_failover(payload),
        "su_select_latest_release_tag" => version::op_select_latest_release_tag(payload),
        "su_eval_upstream_version" => version::op_eval_upstream_version(payload),
        "su_git_candidate_paths" => git::op_git_candidate_paths(payload),
        "su_git_validate_version" => git::op_git_validate_version(payload),
        "su_git_streaming_argv" => git::op_git_streaming_argv(payload),
        "su_parse_git_progress" => git::op_parse_git_progress(payload),
        "su_parse_repo_observation" => git::op_parse_repo_observation(payload),
        "su_parse_symbolic_ref" => git::op_parse_symbolic_ref(payload),
        "su_parse_branch_upstream" => git::op_parse_branch_upstream(payload),
        "su_resolve_update_upstream" => git::op_resolve_update_upstream(payload),
        "su_is_official_github_url" => git::op_is_official_github_url(payload),
        "su_parse_working_tree_status" => status::op_parse_working_tree_status(payload),
        "su_build_check_payload" => status::op_build_check_payload(payload),
        "su_requirements_plan_check" => requirements::op_requirements_plan_check(payload),
        "su_requirements_eval_diff" => requirements::op_requirements_eval_diff(payload),
        "su_requirements_eval_install" => requirements::op_requirements_eval_install(payload),
        "su_validate_tar_members" => apply::op_validate_tar_members(payload),
        "su_tarball_init" => apply::op_tarball_init(payload),
        "su_tarball_check_response" => apply::op_tarball_check_response(payload),
        "su_tarball_format_progress" => apply::op_tarball_format_progress(payload),
        "su_tarball_eval_download" => apply::op_tarball_eval_download(payload),
        "su_prepare_tarball_overlay" => apply::op_prepare_tarball_overlay(payload),
        "su_verify_landed_py_integrity" => apply::op_verify_landed_py_integrity(payload),
        "su_tarball_overlay_error" => apply::op_tarball_overlay_error(payload),
        "su_tarball_finalize_overlay" => apply::op_tarball_finalize_overlay(payload),
        "su_git_apply_init" => apply::op_git_apply_init(payload),
        "su_git_progress_step" => apply::op_git_progress_step(payload),
        "su_git_eval_pull" => apply::op_git_eval_pull(payload),
        "su_git_eval_post_pull" => apply::op_git_eval_post_pull(payload),
        "su_eval_deps_result" => apply::op_eval_deps_result(payload),
        "su_eval_engine_prep" => apply::op_eval_engine_prep(payload),
        "su_apply_no_release_result" => apply::op_apply_no_release_result(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown self_update op: {op}"
        ))),
    }
}

pub(crate) fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub(crate) fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

pub(crate) fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

pub(crate) fn opt_str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub(crate) fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        s.chars().skip(count - max_chars).collect()
    }
}

pub(crate) fn py_splitlines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            out.push(&s[start..i]);
            i += 1;
            start = i;
        } else if bytes[i] == b'\r' {
            out.push(&s[start..i]);
            i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                2
            } else {
                1
            };
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

pub(crate) fn py_repr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else {
                    let _ = write!(out, "\\u{code:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;

    #[test]
    fn op_names_are_unique_prefixed_and_dispatched() {
        let mut seen = HashSet::new();
        let mut state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("su_"), "op missing su_ prefix: {op}");
            assert!(seen.insert(op), "duplicate op: {op}");
            let res = dispatch(&mut state, op, &json!({}));
            if let Err(err) = res {
                assert!(
                    !err.message.contains("unknown self_update op"),
                    "op not wired in dispatch: {op}"
                );
            }
        }
        let err = dispatch(&mut state, "su_does_not_exist", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn py_splitlines_matches_python_semantics() {
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(py_splitlines("a\r\nb\rc"), vec!["a", "b", "c"]);
    }
}
