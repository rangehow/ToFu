//! Pure-Rust workspace guards, policy checks, namespaced path parsing, and
//! command-identity log formatting (`abs_path_guard`, `workspace_policy`,
//! `path_resolution`, `command_log`).

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::error::{ProjectError, ProjectResult};

pub const COMMAND_DIGEST_HEX_DIGITS: usize = 16;

// ── abs_path_guard ──────────────────────────────────────────────────────

pub fn task_is_remote(task: &Value) -> bool {
    let Some(obj) = task.as_object() else {
        return false;
    };
    let truthy = |k: &str| match obj.get(k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Bool(true)) => true,
    };
    truthy("_via_agent_run")
        || truthy("_compat_openai")
        || truthy("_compat_anthropic")
        || truthy("_api_key_id")
}

pub fn within_registered_roots(real_target: &str, real_roots: &[String]) -> bool {
    for root in real_roots {
        let trimmed = root.trim_end_matches('/');
        if real_target == root
            || (!trimmed.is_empty() && real_target.starts_with(&format!("{trimmed}/")))
            || (trimmed.is_empty() && root == "/" && real_target.starts_with('/'))
        {
            return true;
        }
    }
    false
}

pub fn check_abs_access(
    kind: &str,
    raw_path: &str,
    real_target: &str,
    real_roots: &[String],
) -> ProjectResult<()> {
    if raw_path.contains('\0') {
        return Err(ProjectError::abs_path_denied(
            "Null byte in path is not allowed.",
        ));
    }
    if !within_registered_roots(real_target, real_roots) {
        let msg = if kind == "read" {
            format!(
                "Access denied: this API key may only read files inside a registered workspace/project root. Absolute paths outside the project sandbox ({raw_path:?}) are not permitted for headless API callers."
            )
        } else {
            format!(
                "Access denied: this API key may only write files inside a registered workspace/project root. Writing to absolute paths outside the project sandbox ({raw_path:?}) is not permitted for headless API callers."
            )
        };
        // Python uses single quotes for repr(str) when no single quote inside.
        let py_repr = py_single_repr(raw_path);
        let msg = msg.replace(&format!("{raw_path:?}"), &py_repr);
        return Err(ProjectError::abs_path_denied(msg));
    }
    Ok(())
}

fn py_single_repr(s: &str) -> String {
    if !s.contains('\'') {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("'{escaped}'")
    } else {
        format!("{s:?}")
    }
}

// ── workspace_policy ────────────────────────────────────────────────────

pub fn parse_workspace_mode(value: &str, source: &str) -> ProjectResult<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "direct" => Ok("direct"),
        "isolated" => Ok("isolated"),
        _ => Err(ProjectError::workspace_policy(format!(
            "Invalid {source}; expected direct or isolated"
        ))),
    }
}

pub fn parse_git_workspace_mode(
    returncode: i64,
    stdout: &str,
    stderr: &str,
) -> ProjectResult<&'static str> {
    if returncode == 1 && stdout.is_empty() && stderr.is_empty() {
        return Ok("direct");
    }
    if returncode != 0 || !stderr.trim().is_empty() {
        return Err(ProjectError::workspace_policy(
            "Workspace policy read failed",
        ));
    }
    let values: Vec<&str> = stdout.lines().collect();
    if values.len() != 1 {
        return Err(ProjectError::workspace_policy(
            "Ambiguous tofu.workspaceMode; set exactly one value",
        ));
    }
    parse_workspace_mode(values[0], "tofu.workspaceMode")
}

// ── path_resolution ─────────────────────────────────────────────────────

pub fn looks_like_namespaced_root(rel_path: &str) -> Option<(String, String)> {
    if rel_path.is_empty() || Path::new(rel_path).is_absolute() {
        return None;
    }
    let colon_idx = rel_path.find(':')?;
    let prefix = &rel_path[..colon_idx];
    let char_len = prefix.chars().count();
    if char_len == 0 || char_len >= 40 {
        return None;
    }
    if prefix.chars().any(|c| "[]{}\"' \t\n".contains(c)) {
        return None;
    }
    Some((prefix.to_owned(), rel_path[colon_idx + 1..].to_owned()))
}

pub fn format_unknown_root_error(
    name: &str,
    rel_path: &str,
    detail: &str,
    base_path: &str,
) -> String {
    let base_repr = py_single_repr(base_path);
    format!(
        "Unknown workspace root \"{name}\" in path \"{rel_path}\". Registry detail: {detail}. Relative paths resolve under the primary root {base_repr}; use a registered rootname:path to select another root. For read_files, an absolute path can read the intended local file without registering a new root. Writes outside registered roots still require the normal write authorization."
    )
}

// ── command_log ─────────────────────────────────────────────────────────

pub fn command_identity(command: &str) -> (usize, String) {
    let data = command.as_bytes();
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest: String = hex::encode(hasher.finalize())
        .chars()
        .take(COMMAND_DIGEST_HEX_DIGITS)
        .collect();
    (data.len(), digest)
}

pub fn deepest_root_name(abs_cwd: &str, roots: &[(String, String)]) -> String {
    if abs_cwd.is_empty() {
        return String::new();
    }
    let mut best_name = String::new();
    let mut best_depth: isize = -1;
    for (root_name, root_abs) in roots {
        if root_abs == "/" || root_abs.is_empty() {
            continue;
        }
        let trimmed = root_abs.trim_end_matches('/');
        if (abs_cwd == trimmed || abs_cwd.starts_with(&format!("{trimmed}/")))
            && (trimmed.len() as isize) > best_depth
        {
            best_name = root_name.clone();
            best_depth = trimmed.len() as isize;
        }
    }
    best_name
}

pub fn format_command_log_fields(
    command: Option<&str>,
    root: &str,
    conv: &str,
    turn: &str,
    call_id: &str,
) -> String {
    let mut fields = Vec::new();
    if let Some(cmd) = command {
        let (size, digest) = command_identity(cmd);
        fields.push(format!("cmd_bytes={size}"));
        fields.push(format!("cmd_sha256={digest}"));
    }
    for (k, v) in [
        ("root", root),
        ("conv", conv),
        ("turn", turn),
        ("call", call_id),
    ] {
        if !v.is_empty() {
            fields.push(format!("{k}={v}"));
        }
    }
    fields.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_and_log_fields() {
        assert_eq!(
            parse_workspace_mode(" ISOLATED ", "env").unwrap(),
            "isolated"
        );
        let mode_err = parse_workspace_mode("bogus", "env")
            .expect_err("unknown workspace mode must be rejected");
        assert_eq!(
            mode_err,
            ProjectError::WorkspacePolicy("Invalid env; expected direct or isolated".into())
        );
        assert_eq!(
            looks_like_namespaced_root("backend:src/a.py"),
            Some(("backend".into(), "src/a.py".into()))
        );
        assert_eq!(looks_like_namespaced_root("[{\"path\": \"a\"}]"), None);
        let fields = format_command_log_fields(Some("echo hi"), "main", "c1", "t1", "call1");
        assert!(fields.starts_with("cmd_bytes=7 cmd_sha256="));
        assert!(fields.contains("root=main conv=c1 turn=t1 call=call1"));
    }
}
