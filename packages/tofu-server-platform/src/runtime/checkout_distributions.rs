#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/checkout_distributions.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{abspath_lexical, map_io_error, opt_str, req_str, req_str_vec};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

fn canonical_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_sep = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_sep {
                out.push('-');
                prev_sep = true;
            }
        } else {
            out.extend(ch.to_lowercase());
            prev_sep = false;
        }
    }
    out
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.checkout_distributions.canonical_name" => {
            let name = req_str(payload, "name")?;
            Ok(Value::String(canonical_name(name)))
        }
        "runtime.checkout_distributions.plan_member_candidates" => plan_member_candidates(payload),
        "runtime.checkout_distributions.build_metadata_files" => build_metadata_files(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.checkout_distributions op: {op}"
        ))),
    }
}

fn plan_member_candidates(payload: &Value) -> RpcResult<Value> {
    let project = req_str(payload, "project")?;
    let cwd = opt_str(payload, "cwd");
    let dist_map = payload
        .get("distributions")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing or invalid 'distributions' map"))?;
    let sys_path = req_str_vec(payload, "sys_path")?;

    let project_abs = abspath_lexical(project, cwd);
    let mut candidates: Vec<[String; 2]> = Vec::new();
    let mut members: HashSet<String> = HashSet::new();

    for (name, rel_val) in dist_map {
        let Some(relative) = rel_val.as_str() else {
            return Err(RpcError::value_error(format!(
                "distribution path for '{name}' must be a string"
            )));
        };
        let root_path = Path::new(&project_abs).join(relative);
        if root_path.join("pyproject.toml").is_file() {
            let root_str = root_path.to_string_lossy().into_owned();
            members.insert(root_str.clone());
            candidates.push([name.clone(), root_str]);
        }
    }

    let elsewhere: Vec<String> = sys_path
        .into_iter()
        .filter(|entry| {
            let probe = if entry.is_empty() {
                "."
            } else {
                entry.as_str()
            };
            !members.contains(&abspath_lexical(probe, cwd))
        })
        .collect();

    Ok(json!({
        "candidates": candidates,
        "elsewhere": elsewhere,
    }))
}

fn toml_scalar_to_string(val: &toml::Value) -> String {
    match val {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn build_metadata_files(payload: &Value) -> RpcResult<Value> {
    let root = req_str(payload, "root")?;
    let declared = req_str(payload, "declared")?;
    let path = Path::new(root).join("pyproject.toml");
    let path_str = path.to_string_lossy().into_owned();

    let raw =
        fs::read_to_string(&path).map_err(|e| map_io_error(&e, &format!("read {path_str}")))?;
    let doc: toml::Value = toml::from_str(&raw)
        .map_err(|e| RpcError::value_error(format!("invalid TOML in {path_str}: {e}")))?;

    let project = doc.get("project").and_then(toml::Value::as_table);

    let name_str = project
        .and_then(|p| p.get("name"))
        .map(toml_scalar_to_string)
        .unwrap_or_default();
    let version_val = project.and_then(|p| p.get("version"));

    if canonical_name(&name_str) != canonical_name(declared) || version_val.is_none() {
        return Err(RpcError::value_error(format!(
            "{path_str} must declare [project] name '{declared}' and a static version"
        )));
    }
    let version_str = toml_scalar_to_string(version_val.unwrap());

    let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut set_group = |group_name: String, table: &toml::map::Map<String, toml::Value>| {
        let entries: Vec<(String, String)> = table
            .iter()
            .map(|(k, v)| (k.clone(), toml_scalar_to_string(v)))
            .collect();
        if let Some((_, existing)) = groups.iter_mut().find(|(g, _)| g == &group_name) {
            *existing = entries;
        } else {
            groups.push((group_name, entries));
        }
    };

    if let Some(proj) = project {
        if let Some(ep_table) = proj.get("entry-points").and_then(toml::Value::as_table) {
            for (group, val) in ep_table {
                if let Some(tbl) = val.as_table() {
                    set_group(group.clone(), tbl);
                }
            }
        }
        for (table_key, group_name) in [
            ("scripts", "console_scripts"),
            ("gui-scripts", "gui_scripts"),
        ] {
            if let Some(tbl) = proj.get(table_key).and_then(toml::Value::as_table) {
                if !tbl.is_empty() {
                    set_group(group_name.to_string(), tbl);
                }
            }
        }
    }

    let metadata = format!("Metadata-Version: 2.1\nName: {name_str}\nVersion: {version_str}\n");
    let mut entry_points = String::new();
    for (group, entries) in &groups {
        entry_points.push('[');
        entry_points.push_str(group);
        entry_points.push_str("]\n");
        for (key, value) in entries {
            entry_points.push_str(key);
            entry_points.push_str(" = ");
            entry_points.push_str(value);
            entry_points.push('\n');
        }
        entry_points.push('\n');
    }

    Ok(json!({
        "canonical_name": canonical_name(&name_str),
        "files": {
            "METADATA": metadata,
            "entry_points.txt": entry_points,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::util::random_hex;

    #[test]
    fn canonical_and_metadata_files_match_python() {
        assert_eq!(canonical_name("ToFu_Env..Provider"), "tofu-env-provider");

        let dir = std::env::temp_dir().join(format!("tofu-dist-test-{}", random_hex(6).unwrap()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("pyproject.toml"),
            r#"
[project]
name = "tofu-fixture-provider"
version = "0.2.0"

[project.entry-points."tofu.fixture_providers"]
current = "tofu_fixture_provider:factory"

[project.scripts]
tofu-cli = "tofu_fixture_provider:main"
"#,
        )
        .unwrap();

        let res = build_metadata_files(&json!({
            "root": dir.to_string_lossy(),
            "declared": "tofu_fixture_provider",
        }))
        .unwrap();
        assert_eq!(res["canonical_name"], "tofu-fixture-provider");
        assert_eq!(
            res["files"]["METADATA"],
            "Metadata-Version: 2.1\nName: tofu-fixture-provider\nVersion: 0.2.0\n"
        );
        let ep = res["files"]["entry_points.txt"].as_str().unwrap();
        assert!(ep.contains("[tofu.fixture_providers]\ncurrent = tofu_fixture_provider:factory\n"));
        assert!(ep.contains("[console_scripts]\ntofu-cli = tofu_fixture_provider:main\n"));

        let _ = fs::remove_dir_all(&dir);
    }
}
