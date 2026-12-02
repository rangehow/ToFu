#![forbid(unsafe_code)]
//! Minimal job manifests and startup recovery scanner (`lib/production/jobs.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{atomic_write_json, payload_obj, py_str_or_empty};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

const MANIFEST_NAME: &str = "job.json";

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.jobs.write_manifest" => op_write_manifest(payload),
        "production.jobs.read_manifest" => op_read_manifest(payload),
        "production.jobs.scan_running_manifests" => op_scan_running_manifests(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn read_manifest_from_dir(workdir: &Path) -> Option<Value> {
    let path = workdir.join(MANIFEST_NAME);
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    if val.is_object() {
        Some(val)
    } else {
        None
    }
}

fn op_write_manifest(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let workdir = obj
        .get("workdir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if workdir.is_empty() {
        return Ok(json!({"ok": false, "error": null}));
    }
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or_default();
    let state = obj.get("state").and_then(Value::as_str).unwrap_or_default();
    let mut manifest = Map::new();
    if let Some(fields_data) = obj.get("fields_data").and_then(Value::as_object) {
        for (k, v) in fields_data {
            if !v.is_null() {
                manifest.insert(k.clone(), v.clone());
            }
        }
    }
    manifest.insert("kind".to_string(), Value::String(kind.to_string()));
    manifest.insert("state".to_string(), Value::String(state.to_string()));
    let dest = Path::new(workdir).join(MANIFEST_NAME);
    match atomic_write_json(&dest, &Value::Object(manifest)) {
        Ok(()) => Ok(json!({"ok": true, "error": null})),
        Err(err) => Ok(json!({"ok": false, "error": err.to_string()})),
    }
}

fn op_read_manifest(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let workdir = obj
        .get("workdir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match read_manifest_from_dir(Path::new(workdir)) {
        Some(m) => Ok(m),
        None => Ok(Value::Null),
    }
}

fn op_scan_running_manifests(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let jobs_dir = obj
        .get("jobs_dir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let root = Path::new(jobs_dir);
    if !root.is_dir() {
        return Ok(json!({"entries": [], "error": null}));
    }
    let dir_iter = match fs::read_dir(root) {
        Ok(it) => it,
        Err(err) => return Ok(json!({"entries": [], "error": err.to_string()})),
    };
    let mut names: Vec<String> = Vec::new();
    for entry in dir_iter.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();

    let mut entries: Vec<Value> = Vec::new();
    for name in names {
        let workdir = root.join(&name);
        let Some(manifest) = read_manifest_from_dir(&workdir) else {
            continue;
        };
        if manifest.get("state").and_then(Value::as_str) != Some("running") {
            continue;
        }
        let task_id_val = py_str_or_empty(manifest.get("task_id"));
        let task_id = if task_id_val.is_empty() {
            name.clone()
        } else {
            task_id_val
        };
        entries.push(json!({
            "task_id": task_id,
            "workdir": workdir.to_string_lossy(),
            "manifest": manifest,
        }));
    }
    Ok(json!({"entries": entries, "error": null}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn manifest_round_trip_and_scan() {
        let mut rand_bytes = [0u8; 6];
        let _ = getrandom::getrandom(&mut rand_bytes);
        let root = env::temp_dir().join(format!("tofu-jobs-test-{}", hex::encode(rand_bytes)));
        let job_r = root.join("r1");
        let job_d = root.join("d1");
        let w1 = dispatch(
            "production.jobs.write_manifest",
            &json!({
                "workdir": job_r.to_string_lossy(),
                "fields_data": {"task_id": "r1", "topic": "sky", "absent": null},
                "kind": "motion-video",
                "state": "running",
            }),
        )
        .unwrap();
        assert_eq!(w1["ok"], true);
        let m = dispatch(
            "production.jobs.read_manifest",
            &json!({"workdir": job_r.to_string_lossy()}),
        )
        .unwrap();
        assert_eq!(m["task_id"], "r1");
        assert!(m.get("absent").is_none());

        dispatch(
            "production.jobs.write_manifest",
            &json!({
                "workdir": job_d.to_string_lossy(),
                "fields_data": {"task_id": "d1"},
                "kind": "motion-video",
                "state": "done",
            }),
        )
        .unwrap();

        let scanned = dispatch(
            "production.jobs.scan_running_manifests",
            &json!({"jobs_dir": root.to_string_lossy()}),
        )
        .unwrap();
        assert_eq!(scanned["entries"].as_array().unwrap().len(), 1);
        assert_eq!(scanned["entries"][0]["task_id"], "r1");

        let _ = fs::remove_dir_all(&root);
    }
}
