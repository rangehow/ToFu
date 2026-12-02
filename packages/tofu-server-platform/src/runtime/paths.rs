#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/runtime_paths.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{abspath_lexical, req_str};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.paths.ensure_root" => ensure_root(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.paths op: {op}"
        ))),
    }
}

fn ensure_root(payload: &Value) -> RpcResult<Value> {
    let base = req_str(payload, "base")?;
    let repo_root = req_str(payload, "repo_root")?;
    let kind = req_str(payload, "kind")?;

    let (path, label) = match kind {
        "data" => (Path::new(base).join("data"), "data root"),
        "logs" => (Path::new(base).join("logs"), "logs root"),
        "uploads" => (Path::new(base).join("uploads"), "uploads root"),
        "project_sessions" => {
            let p = if abspath_lexical(base, None) == abspath_lexical(repo_root, None) {
                Path::new(repo_root).join("lib").join(".project_sessions")
            } else {
                Path::new(base).join("data").join("project_sessions")
            };
            (p, "project-sessions root")
        }
        other => {
            return Err(RpcError::value_error(format!(
                "unknown runtime_paths kind: {other}"
            )))
        }
    };

    let path_str = path.to_string_lossy().into_owned();
    let warning = match fs::create_dir_all(&path) {
        Ok(()) => Value::Null,
        Err(e) => Value::String(format!("Could not create {label} {path_str}: {e}")),
    };

    Ok(json!({
        "path": path_str,
        "warning": warning,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::util::random_hex;

    #[test]
    fn ensure_root_computes_intree_vs_relocated_project_sessions() {
        let root = std::env::temp_dir().join(format!("tofu-paths-test-{}", random_hex(6).unwrap()));
        let reloc =
            std::env::temp_dir().join(format!("tofu-paths-reloc-{}", random_hex(6).unwrap()));
        let root_s = root.to_string_lossy().into_owned();
        let reloc_s = reloc.to_string_lossy().into_owned();

        let intree = ensure_root(&json!({
            "base": root_s,
            "repo_root": root_s,
            "kind": "project_sessions"
        }))
        .unwrap();
        assert_eq!(
            intree["path"].as_str().unwrap(),
            root.join("lib/.project_sessions").to_string_lossy()
        );
        assert!(intree["warning"].is_null());

        let moved = ensure_root(&json!({
            "base": reloc_s,
            "repo_root": root_s,
            "kind": "project_sessions"
        }))
        .unwrap();
        assert_eq!(
            moved["path"].as_str().unwrap(),
            reloc.join("data/project_sessions").to_string_lossy()
        );
        assert!(moved["warning"].is_null());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&reloc);
    }
}
