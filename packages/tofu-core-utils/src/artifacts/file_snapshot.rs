//! Descriptor-pinned snapshot path validation, longest-root matching, and
//! before/after stat + path-edge freshness verification.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

fn has_parent_traversal(path: &str) -> bool {
    path.split('/').any(|seg| seg == "..")
}

/// Normalize an absolute POSIX path with no `..` components, matching Python's
/// `os.path.abspath` (including the POSIX `//` two-leading-slash rule).
fn norm_abs_posix(path: &str) -> String {
    let double_slash = path.starts_with("//") && !path.starts_with("///");
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    let prefix = if double_slash { "//" } else { "/" };
    if parts.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}{}", parts.join("/"))
    }
}

fn posix_parts_after_root(norm_abs: &str) -> Vec<String> {
    let stripped = norm_abs.trim_start_matches('/');
    if stripped.is_empty() {
        Vec::new()
    } else {
        stripped.split('/').map(ToOwned::to_owned).collect()
    }
}

fn is_strict_descendant(candidate: &str, root: &str) -> bool {
    if candidate == root {
        return false;
    }
    if root == "/" {
        return candidate.starts_with('/') && !candidate.starts_with("//");
    }
    if root == "//" {
        return candidate.starts_with("//") && candidate.len() > 2;
    }
    candidate.starts_with(root) && candidate.as_bytes().get(root.len()) == Some(&b'/')
}

pub fn op_resolve_snapshot_path(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(path) = payload.get("path").and_then(Value::as_str) else {
        return Err(CoreUtilsError::value_error("Invalid project path"));
    };
    if path.is_empty() || path.contains('\0') || has_parent_traversal(path) {
        return Err(CoreUtilsError::value_error("Invalid project path"));
    }

    let roots = payload
        .get("roots")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::permission_error("Verified absolute roots required"))?;
    if roots.is_empty() {
        return Err(CoreUtilsError::permission_error(
            "Verified absolute roots required",
        ));
    }

    let mut norm_roots: Vec<String> = Vec::with_capacity(roots.len());
    for item in roots {
        let Some(root) = item.as_str() else {
            return Err(CoreUtilsError::permission_error(
                "Verified absolute roots required",
            ));
        };
        if !root.starts_with('/') || root.contains('\0') || has_parent_traversal(root) {
            return Err(CoreUtilsError::permission_error(
                "Verified absolute roots required",
            ));
        }
        norm_roots.push(norm_abs_posix(root));
    }

    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", norm_roots[0])
    };
    let candidate = norm_abs_posix(&joined);

    let best_root = norm_roots
        .iter()
        .filter(|r| is_strict_descendant(&candidate, r))
        .max_by_key(|r| r.len());
    let Some(root) = best_root else {
        return Err(CoreUtilsError::permission_error(
            "File outside verified project roots",
        ));
    };

    let relative_path = if root == "/" {
        &candidate[1..]
    } else if root == "//" {
        &candidate[2..]
    } else {
        &candidate[root.len() + 1..]
    };
    let parts = posix_parts_after_root(&candidate);
    let root_parts_len = 1 + posix_parts_after_root(root).len();

    Ok(json!({
        "root": root,
        "candidate": candidate,
        "relative_path": relative_path,
        "parts": parts,
        "root_parts_len": root_parts_len,
    }))
}

#[cfg(test)]
pub fn op_verify_snapshot_stats(payload: &Value) -> CoreUtilsResult<Value> {
    let size = payload.get("size").and_then(Value::as_i64).unwrap_or(-1);
    let before = payload
        .get("before")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("File changed while publishing"))?;
    let after = payload
        .get("after")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("File changed while publishing"))?;
    let before_size = before.get(3).and_then(Value::as_i64).unwrap_or(-2);
    if size != before_size || before != after {
        return Err(CoreUtilsError::value_error("File changed while publishing"));
    }
    if let Some(edges) = payload.get("edges").and_then(Value::as_array) {
        for edge in edges {
            let Some(pair) = edge.as_array() else {
                return Err(CoreUtilsError::value_error(
                    "File path changed while publishing",
                ));
            };
            if pair.len() != 2 || pair[0] != pair[1] {
                return Err(CoreUtilsError::value_error(
                    "File path changed while publishing",
                ));
            }
        }
    }
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_longest_root_and_blocks_prefix_or_traversal() {
        let res = op_resolve_snapshot_path(&json!({
            "path": "sub/file.txt",
            "roots": ["/tmp/work", "/tmp/work/sub"]
        }))
        .unwrap();
        assert_eq!(res["root"], "/tmp/work/sub");
        assert_eq!(res["candidate"], "/tmp/work/sub/file.txt");
        assert_eq!(res["relative_path"], "file.txt");
        assert_eq!(res["root_parts_len"], 4);

        assert_eq!(
            op_resolve_snapshot_path(&json!({
                "path": "/tmp/worker/file.txt",
                "roots": ["/tmp/work"]
            }))
            .unwrap_err()
            .error_type,
            "PermissionError"
        );
        assert_eq!(
            op_resolve_snapshot_path(&json!({
                "path": "../work/file.txt",
                "roots": ["/tmp/work"]
            }))
            .unwrap_err()
            .error_type,
            "ValueError"
        );
        assert_eq!(
            op_resolve_snapshot_path(&json!({
                "path": "/tmp/work/file.txt",
                "roots": ["."]
            }))
            .unwrap_err()
            .error_type,
            "PermissionError"
        );
    }

    #[test]
    fn verifies_stat_stability_and_edges() {
        let s = json!([1, 2, 33188, 10, 100, 100]);
        assert_eq!(
            op_verify_snapshot_stats(&json!({
                "size": 10,
                "before": s,
                "after": s,
                "edges": [[[1, 2, 33188], [1, 2, 33188]]]
            }))
            .unwrap(),
            Value::Bool(true)
        );
        let size_err = op_verify_snapshot_stats(&json!({
            "size": 11,
            "before": s,
            "after": s,
            "edges": []
        }))
        .unwrap_err();
        assert_eq!(size_err.error_type, "ValueError");
        assert_eq!(size_err.message, "File changed while publishing");

        let edge_err = op_verify_snapshot_stats(&json!({
            "size": 10,
            "before": s,
            "after": s,
            "edges": [[[1, 2, 33188], [1, 3, 33188]]]
        }))
        .unwrap_err();
        assert_eq!(edge_err.error_type, "ValueError");
        assert_eq!(edge_err.message, "File path changed while publishing");
    }
}
