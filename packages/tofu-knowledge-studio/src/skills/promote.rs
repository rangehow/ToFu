//! Promote project skill packages into the owner-global store (pure-Rust FS inspection).

use crate::error::StudioResult;
use crate::skills::installer::{canonical_skill_content_sha256, max_bytes_from, validate_skill_md};
use crate::skills::paths::PROJECT_SKILL_ROOTS;
use crate::skills::{json_truthy, make_memory_id, py_val_to_str_or_empty};
use crate::util::{char_prefix, opt_str};
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

const PROVENANCE_FIELDS: &[&str] = &[
    "catalog_id",
    "source_revision",
    "source_registry",
    "source_url",
];

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let f = File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

pub fn recorded_origin(package_dir: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    for &field in PROVENANCE_FIELDS {
        out.insert(field.into(), Value::String(String::new()));
    }
    out.insert("content_sha256".into(), Value::String(String::new()));

    // Match `_memory_from_file(SKILL.md, include_body=False)`: if SKILL.md
    // is unreadable or invalid UTF-8, return empty origin fields.
    let skill_md = package_dir.join("SKILL.md");
    if !skill_md.is_file() {
        return out;
    }
    if read_bounded_utf8(&skill_md, 2 * 1024 * 1024).is_none() {
        return out;
    }

    let marker = package_dir.join(".catalog_id");
    if marker.is_file() {
        if let Some(raw) = read_bounded_utf8(&marker, 129) {
            let trimmed = raw.trim();
            if trimmed.chars().count() <= 128 {
                out.insert("catalog_id".into(), Value::String(trimmed.to_string()));
            }
        }
    }

    let origin_path = package_dir.join(".skill-origin.json");
    let origin_ok = fs::symlink_metadata(&origin_path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false);
    if origin_ok {
        if let Some(raw) = read_bounded_utf8(&origin_path, 4_097) {
            if raw.chars().count() <= 4_096 {
                if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&raw) {
                    let extract = |key: &str, limit: usize| -> String {
                        parsed
                            .get(key)
                            .filter(|v| !v.is_null() && json_truthy(v))
                            .map(py_val_to_str_or_empty)
                            .map(|s| char_prefix(&s, limit).to_string())
                            .unwrap_or_default()
                    };
                    out.insert(
                        "source_revision".into(),
                        Value::String(extract("source_revision", 128)),
                    );
                    out.insert(
                        "source_registry".into(),
                        Value::String(extract("source_registry", 64)),
                    );
                    out.insert(
                        "source_url".into(),
                        Value::String(extract("source_url", 2_048)),
                    );
                    out.insert(
                        "content_sha256".into(),
                        Value::String(extract("content_sha256", 64)),
                    );
                }
            }
        }
    }

    out
}

pub fn op_recorded_origin(payload: &Value) -> StudioResult<Value> {
    let dir = opt_str(payload, "package_dir").unwrap_or("");
    Ok(Value::Object(recorded_origin(Path::new(dir))))
}

pub fn op_project_packages(payload: &Value) -> StudioResult<Value> {
    let project_path = opt_str(payload, "project_path").unwrap_or("");
    let project = Path::new(project_path);
    let mut packages: Vec<Value> = Vec::new();
    for (subdir, _vis, _modes) in PROJECT_SKILL_ROOTS {
        let root = project.join(subdir);
        let Ok(root_meta) = fs::symlink_metadata(&root) else {
            continue;
        };
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&root) else {
            continue;
        };
        let mut names: Vec<String> = read_dir
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for entry in names {
            if entry.starts_with('.') {
                continue;
            }
            let package = root.join(&entry);
            let Ok(pkg_meta) = fs::symlink_metadata(&package) else {
                continue;
            };
            if pkg_meta.file_type().is_symlink() || !pkg_meta.is_dir() {
                continue;
            }
            if package.join("SKILL.md").is_file() {
                packages.push(Value::String(package.to_string_lossy().into_owned()));
            }
        }
    }
    Ok(Value::Array(packages))
}

pub fn op_inspect_package(payload: &Value) -> StudioResult<Value> {
    let source_str = opt_str(payload, "source").unwrap_or("");
    let global_dir_str = opt_str(payload, "global_skills_dir").unwrap_or("");
    let max_bytes = max_bytes_from(payload);
    let source = Path::new(source_str);

    let mut row = Map::new();
    row.insert("source".into(), Value::String(source_str.to_string()));

    let is_symlink = fs::symlink_metadata(source)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if is_symlink || !source.join("SKILL.md").is_file() {
        row.insert("status".into(), Value::String("invalid".into()));
        row.insert(
            "error".into(),
            Value::String(
                "not a skill package directory (SKILL.md missing or symlinked root)".into(),
            ),
        );
        return Ok(Value::Object(row));
    }

    let metadata = match validate_skill_md(&source.join("SKILL.md")) {
        Ok(m) => m,
        Err(e) => {
            row.insert("status".into(), Value::String("invalid".into()));
            row.insert("error".into(), Value::String(e.message));
            return Ok(Value::Object(row));
        }
    };
    let name_str = metadata
        .get("name")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let skill_id = make_memory_id(name_str.trim());
    if skill_id.is_empty() {
        row.insert("status".into(), Value::String("invalid".into()));
        row.insert(
            "error".into(),
            Value::String("SKILL.md name does not produce a valid id".into()),
        );
        return Ok(Value::Object(row));
    }
    let digest = match canonical_skill_content_sha256(source, max_bytes) {
        Ok(d) => d,
        Err(e) => {
            row.insert("status".into(), Value::String("invalid".into()));
            row.insert("error".into(), Value::String(e.message));
            return Ok(Value::Object(row));
        }
    };
    row.insert("id".into(), Value::String(skill_id.clone()));
    row.insert("digest".into(), Value::String(digest.clone()));

    let origin = recorded_origin(source);
    let origin_sha = origin
        .get("content_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !origin_sha.is_empty() {
        let sealed = origin_sha == digest;
        row.insert(
            "source_origin".into(),
            Value::String(if sealed { "sealed" } else { "edited" }.into()),
        );
        let mut provenance = Map::new();
        for &field in PROVENANCE_FIELDS {
            if let Some(val) = origin.get(field).and_then(Value::as_str) {
                if !val.is_empty() {
                    provenance.insert(field.into(), Value::String(val.to_string()));
                }
            }
        }
        if sealed && !provenance.is_empty() {
            row.insert("provenance".into(), Value::Object(provenance));
        }
    }

    let target = Path::new(global_dir_str).join(&skill_id);
    row.insert(
        "global_path".into(),
        Value::String(target.to_string_lossy().into_owned()),
    );

    let status = if !target.join("SKILL.md").is_file() {
        "missing"
    } else if canonical_skill_content_sha256(&target, max_bytes)? == digest {
        "identical"
    } else {
        let target_origin = recorded_origin(&target);
        let target_sha = target_origin
            .get("content_sha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        if target_sha == digest {
            "global-edited"
        } else {
            "differs"
        }
    };
    row.insert("status".into(), Value::String(status.into()));

    Ok(Value::Object(row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn test_inspect_package_statuses() {
        let base =
            std::env::temp_dir().join(format!("tofu-ks-promote-{}", Uuid::new_v4().simple()));
        let src = base.join("proj/.agents/skills/demo");
        let global = base.join("global");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::write(
            src.join("SKILL.md"),
            "---\nname: demo\ndescription: demo guide\n---\n\nbody v1\n",
        )
        .unwrap();

        let r1 = op_inspect_package(&json!({
            "source": src.to_string_lossy(),
            "global_skills_dir": global.to_string_lossy(),
        }))
        .unwrap();
        assert_eq!(r1["status"], "missing");
        assert_eq!(r1["id"], "demo");

        let dst = global.join("demo");
        fs::create_dir_all(&dst).unwrap();
        fs::copy(src.join("SKILL.md"), dst.join("SKILL.md")).unwrap();
        let r2 = op_inspect_package(&json!({
            "source": src.to_string_lossy(),
            "global_skills_dir": global.to_string_lossy(),
        }))
        .unwrap();
        assert_eq!(r2["status"], "identical");

        let _ = fs::remove_dir_all(&base);
    }
}
