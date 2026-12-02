//! Registry precedence/shadowing, library card projection, containment guards,
//! and surgical `SKILL.md` frontmatter `enabled:` toggling.

use crate::error::{StudioError, StudioResult};
use crate::skills::paths::PROJECT_SKILLS_SUBDIR;
use crate::skills::py_repr_str;
use crate::util::{opt_str, realpath_lenient, sha256_hex};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

const MAX_SKILL_MD_BYTES: u64 = 2 * 1024 * 1024;

fn splitlines_keepends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                lines.push(&text[start..i + 2]);
                i += 2;
                start = i;
            } else {
                lines.push(&text[start..i + 1]);
                i += 1;
                start = i;
            }
        } else if bytes[i] == b'\n' {
            lines.push(&text[start..i + 1]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

pub fn op_project_library(payload: &Value) -> StudioResult<Value> {
    let mut rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let project_path = opt_str(payload, "project_path").filter(|s| !s.is_empty());
    let global_dir = opt_str(payload, "global_dir").unwrap_or("");

    for row in &mut rows {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let pkg_dir = obj
            .shift_remove("package_dir")
            .unwrap_or_else(|| Value::String(String::new()));
        obj.insert("source_path".into(), pkg_dir);
        obj.shift_remove("filepath");
        obj.shift_remove("body");
        let is_project = obj.get("scope").and_then(Value::as_str) == Some("project");
        obj.insert(
            "project_path".into(),
            if is_project {
                project_path
                    .map(|p| Value::String(p.to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            },
        );
    }

    let project_dest = project_path
        .map(|p| {
            Value::String(
                Path::new(p)
                    .join(PROJECT_SKILLS_SUBDIR)
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .unwrap_or(Value::Null);

    Ok(json!({
        "skills": rows,
        "destinations": {
            "global": global_dir,
            "project": project_dest,
        },
    }))
}

pub fn op_dedup_annotate(payload: &Value) -> StudioResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let include_shadowed = payload
        .get("include_shadowed")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut skills: Vec<Value> = Vec::with_capacity(rows.len());
    let mut seen_ids: HashMap<String, usize> = HashMap::new();

    for mut mem in rows {
        let Some(obj) = mem.as_object_mut() else {
            continue;
        };
        let pkg_dir = obj.get("package_dir").and_then(Value::as_str).unwrap_or("");
        let real_pkg = realpath_lenient(Path::new(pkg_dir));
        let skill_ref = sha256_hex(real_pkg.to_string_lossy().as_bytes());
        obj.insert("skill_ref".into(), Value::String(skill_ref));

        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(&winner_idx) = seen_ids.get(&id) {
            let winner_ref = if let Some(w_obj) = skills[winner_idx].as_object_mut() {
                let prev = w_obj.get("shadowed").and_then(Value::as_i64).unwrap_or(0);
                w_obj.insert("shadowed".into(), Value::from(prev + 1));
                w_obj
                    .get("skill_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            };
            if !include_shadowed {
                continue;
            }
            obj.insert("shadowed_by".into(), Value::String(winner_ref));
        } else {
            seen_ids.insert(id, skills.len());
        }
        skills.push(mem);
    }

    Ok(Value::Array(skills))
}

pub fn op_check_uninstall(payload: &Value) -> StudioResult<Value> {
    let pkg = opt_str(payload, "package_dir").unwrap_or("");
    if pkg.is_empty() || !Path::new(pkg).is_dir() {
        return Ok(json!({"ok": false, "reason": "missing"}));
    }
    let pkg_real = realpath_lenient(Path::new(pkg));
    let allowed = payload
        .get("allowed_dirs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let contained = allowed.iter().filter_map(Value::as_str).any(|dir| {
        let a_real = realpath_lenient(Path::new(dir));
        pkg_real == a_real || pkg_real.starts_with(&a_real)
    });
    if !contained {
        return Ok(json!({"ok": false, "reason": "outside"}));
    }
    Ok(json!({"ok": true}))
}

pub fn op_check_scope_move(payload: &Value) -> StudioResult<Value> {
    let scope = opt_str(payload, "scope").unwrap_or("");
    if scope != "project" && scope != "global" {
        return Err(StudioError::bad_request(
            format!("Invalid scope: {}", py_repr_str(scope)),
            "scope",
        ));
    }
    let skill_id = opt_str(payload, "skill_id").unwrap_or("");
    let src = opt_str(payload, "src").unwrap_or("");
    if src.is_empty() || !Path::new(src).is_dir() {
        return Err(StudioError::value_error(format!(
            "package dir missing for {skill_id}"
        )));
    }
    let dst_root = opt_str(payload, "dst_root").unwrap_or("");
    if scope == "project" {
        let proj = opt_str(payload, "target_project_path").unwrap_or("");
        let proj_real = realpath_lenient(Path::new(proj));
        let dst_real = realpath_lenient(Path::new(dst_root));
        if dst_real != proj_real && !dst_real.starts_with(&proj_real) {
            return Err(StudioError::bad_request(
                "Skill destination escapes the selected project",
                "target_project_path",
            ));
        }
    }
    let dst = Path::new(dst_root).join(skill_id);
    let same_path = realpath_lenient(Path::new(src)) == realpath_lenient(&dst);
    Ok(json!({
        "same_path": same_path,
        "dst": dst.to_string_lossy().into_owned(),
    }))
}

pub fn patch_enabled_text(text: &str, skill_id: &str, next_enabled: bool) -> StudioResult<String> {
    let mut lines: Vec<String> = splitlines_keepends(text)
        .into_iter()
        .map(String::from)
        .collect();
    if lines.is_empty() || lines[0].trim() != "---" {
        return Err(StudioError::value_error(format!(
            "SKILL.md for {skill_id} has no frontmatter"
        )));
    }
    let closing = lines[1..]
        .iter()
        .enumerate()
        .find_map(|(offset, line)| {
            if line.trim() == "---" && !line.starts_with(' ') && !line.starts_with('\t') {
                Some(offset + 1)
            } else {
                None
            }
        })
        .ok_or_else(|| {
            StudioError::value_error(format!("SKILL.md for {skill_id} has invalid frontmatter"))
        })?;

    let enabled_lines: Vec<usize> = lines[1..closing]
        .iter()
        .enumerate()
        .filter_map(|(offset, line)| {
            if !line.starts_with(' ')
                && !line.starts_with('\t')
                && line.split(':').next().unwrap_or("").trim() == "enabled"
            {
                Some(offset + 1)
            } else {
                None
            }
        })
        .collect();
    if enabled_lines.len() > 1 {
        return Err(StudioError::value_error(format!(
            "SKILL.md for {skill_id} has duplicate enabled fields"
        )));
    }
    let newline = if lines[0].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let rendered = format!(
        "enabled: {}{newline}",
        if next_enabled { "true" } else { "false" }
    );
    if let Some(&idx) = enabled_lines.first() {
        lines[idx] = rendered;
    } else {
        lines.insert(closing, rendered);
    }
    Ok(lines.concat())
}

pub fn op_patch_enabled(payload: &Value) -> StudioResult<Value> {
    let filepath = opt_str(payload, "filepath").unwrap_or("");
    let skill_id = opt_str(payload, "skill_id").unwrap_or("");
    let next_enabled = payload
        .get("next_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let meta = fs::metadata(filepath)
        .map_err(|_| StudioError::value_error(format!("cannot read SKILL.md for {skill_id}")))?;
    if meta.len() > MAX_SKILL_MD_BYTES {
        return Err(StudioError::value_error(
            "SKILL.md exceeds the 2 MiB instruction limit",
        ));
    }
    let raw = fs::read(filepath)
        .map_err(|_| StudioError::value_error(format!("cannot read SKILL.md for {skill_id}")))?;
    let text = String::from_utf8(raw)
        .map_err(|_| StudioError::value_error(format!("cannot read SKILL.md for {skill_id}")))?;
    let patched = patch_enabled_text(&text, skill_id, next_enabled)?;
    Ok(Value::String(patched))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_patch_enabled_preserves_yaml_and_crlf() {
        let orig = "---\r\nname: demo\r\nmetadata:\r\n  openclaw:\r\n    enabled: true\r\n---\r\n\r\nbody\r\n";
        let out = patch_enabled_text(orig, "demo", false).unwrap();
        assert_eq!(
            out,
            "---\r\nname: demo\r\nmetadata:\r\n  openclaw:\r\n    enabled: true\r\nenabled: false\r\n---\r\n\r\nbody\r\n"
        );
        let toggled = patch_enabled_text(&out, "demo", true).unwrap();
        assert_eq!(
            toggled,
            "---\r\nname: demo\r\nmetadata:\r\n  openclaw:\r\n    enabled: true\r\nenabled: true\r\n---\r\n\r\nbody\r\n"
        );
    }
}
