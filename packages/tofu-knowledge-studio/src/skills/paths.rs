//! Owner-aware filesystem path table and scan-root resolution for skills.

use crate::error::{StudioError, StudioResult};
use crate::skills::py_repr_str;
use crate::util::{opt_str, realpath_lenient};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

pub const PROJECT_SKILLS_SUBDIR: &str = ".tofu/skills";
pub const OWNER_GLOBAL_SKILLS_SUBPATH: &str = "skills/users";

pub const PROJECT_SKILL_ROOTS: &[(&str, &str, &[&str])] = &[
    (PROJECT_SKILLS_SUBDIR, "project-runtime", &[]),
    (
        ".agents/skills",
        "project-public-dev",
        &["personal", "internal", "opensource"],
    ),
    (".codex/skills", "project-codex-dev", &["personal"]),
    (
        "bundles/meituan/skills",
        "project-internal-dev",
        &["personal", "internal"],
    ),
];

pub fn op_project_roots(_payload: &Value) -> StudioResult<Value> {
    let rows: Vec<Value> = PROJECT_SKILL_ROOTS
        .iter()
        .map(|(subdir, vis, modes)| json!([subdir, vis, modes]))
        .collect();
    Ok(Value::Array(rows))
}

pub fn op_extra_project_paths(payload: &Value) -> StudioResult<Value> {
    let Some(items) = payload.get("project_paths").and_then(Value::as_array) else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(primary) = opt_str(payload, "primary") {
        seen.insert(primary.to_string());
    }
    let mut roots: Vec<Value> = Vec::new();
    for entry in items {
        let candidate = if let Some(obj) = entry.as_object() {
            obj.get("path").and_then(Value::as_str)
        } else {
            entry.as_str()
        };
        if let Some(path) = candidate {
            if !path.trim().is_empty() && seen.insert(path.to_string()) {
                roots.push(Value::String(path.to_string()));
            }
        }
    }
    Ok(Value::Array(roots))
}

pub fn op_resolve_install_dir(payload: &Value) -> StudioResult<Value> {
    let scope = opt_str(payload, "scope").unwrap_or("");
    if scope == "global" {
        let target = if let Some(owner) = payload.get("owner_user_id").and_then(Value::as_i64) {
            let data_dir = opt_str(payload, "server_data_dir").unwrap_or("");
            Path::new(data_dir)
                .join(OWNER_GLOBAL_SKILLS_SUBPATH)
                .join(owner.to_string())
        } else {
            let legacy = opt_str(payload, "server_global_skills_dir").unwrap_or("");
            Path::new(legacy).to_path_buf()
        };
        fs::create_dir_all(&target).map_err(|e| {
            StudioError::os_error(format!(
                "failed to create global skills dir {}: {e}",
                target.display()
            ))
        })?;
        return Ok(Value::String(target.to_string_lossy().into_owned()));
    }
    if scope != "project" {
        return Err(StudioError::value_error(format!(
            "Invalid skill scope: {}",
            py_repr_str(scope)
        )));
    }
    let project_path = opt_str(payload, "project_path").unwrap_or("");
    if project_path.is_empty() {
        return Err(StudioError::value_error(
            "project_path required for project-scoped skill storage",
        ));
    }
    let target = Path::new(project_path).join(PROJECT_SKILLS_SUBDIR);
    Ok(Value::String(target.to_string_lossy().into_owned()))
}

pub fn op_scan_dirs(payload: &Value) -> StudioResult<Value> {
    let mut out: Vec<Value> = Vec::new();
    let legacy_dir = opt_str(payload, "server_global_skills_dir").unwrap_or("");
    let data_dir = opt_str(payload, "server_data_dir").unwrap_or("");
    let is_personal = payload
        .get("is_personal")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(owner) = payload.get("owner_user_id").and_then(Value::as_i64) {
        let owner_dir = Path::new(data_dir)
            .join(OWNER_GLOBAL_SKILLS_SUBPATH)
            .join(owner.to_string())
            .to_string_lossy()
            .into_owned();
        out.push(json!([owner_dir, "global"]));
        if is_personal && legacy_dir != owner_dir {
            out.push(json!([legacy_dir, "global"]));
        }
    } else {
        out.push(json!([legacy_dir, "global"]));
    }

    let mut roots: Vec<String> = Vec::new();
    if let Some(primary) = opt_str(payload, "project_path") {
        if !primary.is_empty() && !roots.iter().any(|r| r == primary) {
            roots.push(primary.to_string());
        }
    }
    if let Some(extras) = payload.get("extra_paths").and_then(Value::as_array) {
        for item in extras {
            if let Some(p) = item.as_str() {
                if !p.is_empty() && !roots.iter().any(|r| r == p) {
                    roots.push(p.to_string());
                }
            }
        }
    }

    for root in &roots {
        let root_path = Path::new(root);
        let root_real = realpath_lenient(root_path);
        for (subdir, _vis, _modes) in PROJECT_SKILL_ROOTS {
            let directory = root_path.join(subdir);
            let dir_real = realpath_lenient(&directory);
            if dir_real == root_real || dir_real.starts_with(&root_real) {
                out.push(json!([directory.to_string_lossy().into_owned(), "project"]));
            }
        }
    }

    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_dirs_nonexistent_project() {
        let res = op_scan_dirs(&json!({
            "project_path": "/proj_nonexistent_xyz",
            "extra_paths": [],
            "owner_user_id": 1,
            "is_personal": true,
            "server_data_dir": "/data_nonexistent_xyz",
            "server_global_skills_dir": "/data_nonexistent_xyz/skills/global",
        }))
        .unwrap();
        let arr = res.as_array().unwrap();
        assert_eq!(
            arr[0],
            json!(["/data_nonexistent_xyz/skills/users/1", "global"])
        );
        assert_eq!(
            arr[1],
            json!(["/data_nonexistent_xyz/skills/global", "global"])
        );
        assert_eq!(
            arr[2],
            json!(["/proj_nonexistent_xyz/.tofu/skills", "project"])
        );
        assert_eq!(
            arr[3],
            json!(["/proj_nonexistent_xyz/.agents/skills", "project"])
        );
        assert_eq!(
            arr[4],
            json!(["/proj_nonexistent_xyz/.codex/skills", "project"])
        );
        assert_eq!(
            arr[5],
            json!(["/proj_nonexistent_xyz/bundles/meituan/skills", "project"])
        );
    }

    #[test]
    fn test_extra_project_paths_filters_malformed() {
        let res = op_extra_project_paths(&json!({
            "primary": "/p1",
            "project_paths": [null, {}, {"path": {}}, {"path": false}, 42, "", "   ", {"path": "/p2", "access": "ro"}, "/p2", "/p1"]
        }))
        .unwrap();
        assert_eq!(res, json!(["/p2"]));
    }
}
