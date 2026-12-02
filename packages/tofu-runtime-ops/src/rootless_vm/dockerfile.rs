//! Single-literal Dockerfile base image parser (`rootless_vm/dockerfile.py`).

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::req_str;

fn from_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^FROM(?:\s+--platform=\S+)?\s+(\S+)(?:\s+AS\s+\S+)?$").unwrap()
    })
}

pub fn dockerfile_base_image_inner(environment_dir: &Path) -> OpsResult<String> {
    let dockerfile = environment_dir.join("Dockerfile");
    let meta = fs::symlink_metadata(&dockerfile).map_err(|_| {
        OpsError::value_error("rootless-qemu requires docker_image or environment/Dockerfile")
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(OpsError::value_error(
            "rootless-qemu requires docker_image or environment/Dockerfile",
        ));
    }
    let content = fs::read_to_string(&dockerfile).map_err(|e| {
        OpsError::os_error(format!(
            "failed to read Dockerfile {}: {e}",
            dockerfile.display()
        ))
    })?;
    let mut logical: Vec<String> = Vec::new();
    let mut pending = String::new();
    for raw in content.lines() {
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        pending.push_str(stripped);
        if pending.ends_with('\\') {
            pending.pop();
            let trimmed = pending.trim_end().to_string();
            pending = trimmed;
            pending.push(' ');
            continue;
        }
        logical.push(std::mem::take(&mut pending));
    }
    if !pending.is_empty() {
        logical.push(pending);
    }
    let re = from_re();
    let mut bases: Vec<String> = Vec::new();
    for line in &logical {
        if let Some(caps) = re.captures(line) {
            bases.push(caps[1].to_string());
        }
    }
    if bases.len() != 1 || bases[0].contains('$') {
        return Err(OpsError::value_error(
            "rootless-qemu supports exactly one literal Dockerfile FROM image",
        ));
    }
    Ok(bases.remove(0))
}

pub fn op_dockerfile_base_image(payload: &Value) -> OpsResult<Value> {
    let env_dir = req_str(payload, "environment_dir")?;
    let base = dockerfile_base_image_inner(Path::new(env_dir))?;
    Ok(json!({ "base_image": base }))
}
