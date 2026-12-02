//! Registry record planning, TTL pruning, owner verification, and durable
//! video-asset manifest validation/resolution.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::video_analysis::config::RECORD_TTL_S;
use crate::video_analysis::json_as_i64_loose;

const OWNER_MANIFEST_SCHEMA: &str = "tofu.video-asset-owner/v1";

fn video_filename_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").expect("valid video filename regex")
    })
}

pub fn is_valid_video_filename(filename: &str) -> bool {
    if filename.is_empty() || filename.contains(['/', '\\']) {
        return false;
    }
    Path::new(filename).file_name() == Some(OsStr::new(filename))
        && video_filename_re().is_match(filename)
}

pub fn op_create_record_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let video_id = payload
        .get("video_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("video_id is required"))?;
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let size_bytes = json_as_i64_loose(payload.get("size_bytes"));
    let user_id = json_as_i64_loose(payload.get("user_id"));
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let ttl_s = payload
        .get("ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(RECORD_TTL_S);
    let process_owner = payload.get("process_owner").cloned().unwrap_or(Value::Null);

    let mut reg = payload
        .get("registry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let cutoff = now - ttl_s;
    let stale_keys: Vec<String> = reg
        .iter()
        .filter_map(|(k, v)| {
            let obj = v.as_object()?;
            let updated_at = obj.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if updated_at < cutoff && status != "processing" {
                Some(k.clone())
            } else {
                None
            }
        })
        .collect();

    let pruned = stale_keys.len();
    for k in stale_keys {
        reg.remove(&k);
    }

    let record = json!({
        "video_id": video_id,
        "user_id": user_id,
        "name": name,
        "size_bytes": size_bytes,
        "status": "processing",
        "phase": "probe",
        "error": "",
        "created_at": now,
        "updated_at": now,
        "process_owner": process_owner,
    });
    reg.insert(video_id.to_string(), record.clone());

    Ok(json!({
        "registry": Value::Object(reg),
        "record": record,
        "pruned": pruned,
    }))
}

pub fn op_lookup_record(payload: &Value) -> CoreUtilsResult<Value> {
    let video_id = payload
        .get("video_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner_user_id = json_as_i64_loose(payload.get("user_id"));

    let rec = payload
        .get("registry")
        .and_then(Value::as_object)
        .and_then(|reg| reg.get(video_id))
        .and_then(Value::as_object);

    let Some(rec_obj) = rec else {
        return Ok(json!({
            "record": Value::Null,
            "check_owner": false,
            "process_owner": Value::Null,
        }));
    };

    if json_as_i64_loose(rec_obj.get("user_id")) != owner_user_id {
        return Ok(json!({
            "record": Value::Null,
            "check_owner": false,
            "process_owner": Value::Null,
        }));
    }

    let is_processing = rec_obj.get("status").and_then(Value::as_str) == Some("processing");
    let process_owner = rec_obj.get("process_owner").cloned().unwrap_or(Value::Null);

    Ok(json!({
        "record": Value::Object(rec_obj.clone()),
        "check_owner": is_processing,
        "process_owner": process_owner,
    }))
}

pub fn op_merge_record(payload: &Value) -> CoreUtilsResult<Value> {
    let video_id = payload
        .get("video_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("video_id is required"))?;
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);

    let mut reg = payload
        .get("registry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut rec = reg
        .remove(video_id)
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("video_id".into(), Value::String(video_id.into()));
            m
        });

    if let Some(fields) = payload.get("fields").and_then(Value::as_object) {
        for (k, v) in fields {
            rec.insert(k.clone(), v.clone());
        }
    }
    rec.insert("updated_at".into(), json!(now));
    reg.insert(video_id.to_string(), Value::Object(rec));

    Ok(Value::Object(reg))
}

pub fn op_build_asset_manifest(payload: &Value) -> CoreUtilsResult<Value> {
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_valid_video_filename(filename) {
        return Err(CoreUtilsError::value_error(
            "video asset filename is invalid",
        ));
    }
    let video_id = payload
        .get("video_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_id = json_as_i64_loose(payload.get("user_id"));
    let videos_dir = payload
        .get("videos_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);

    let manifest_path = Path::new(videos_dir).join(format!("{filename}.owner.json"));
    Ok(json!({
        "path": manifest_path.to_string_lossy(),
        "manifest": {
            "schema": OWNER_MANIFEST_SCHEMA,
            "video_id": video_id,
            "filename": filename,
            "user_id": user_id,
            "created_at": now,
        }
    }))
}

pub fn op_resolve_owned_asset(payload: &Value) -> CoreUtilsResult<Value> {
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_valid_video_filename(filename) {
        return Ok(Value::String(String::new()));
    }
    let owner_user_id = json_as_i64_loose(payload.get("user_id"));
    let videos_dir = payload
        .get("videos_dir")
        .and_then(Value::as_str)
        .unwrap_or("");

    let manifest_path = Path::new(videos_dir).join(format!("{filename}.owner.json"));
    let raw = match fs::read_to_string(manifest_path) {
        Ok(s) => s,
        Err(_) => return Ok(Value::String(String::new())),
    };
    let manifest: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(Value::String(String::new())),
    };
    let Some(obj) = manifest.as_object() else {
        return Ok(Value::String(String::new()));
    };
    if obj.get("schema").and_then(Value::as_str) != Some(OWNER_MANIFEST_SCHEMA)
        || obj.get("filename").and_then(Value::as_str) != Some(filename)
        || json_as_i64_loose(obj.get("user_id")) != owner_user_id
    {
        return Ok(Value::String(String::new()));
    }
    let asset_path = Path::new(videos_dir).join(filename);
    if asset_path.is_file() {
        Ok(Value::String(asset_path.to_string_lossy().into_owned()))
    } else {
        Ok(Value::String(String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filename_validation() {
        assert!(is_valid_video_filename("owned-video.mp4"));
        assert!(is_valid_video_filename("a"));
        assert!(!is_valid_video_filename(""));
        assert!(!is_valid_video_filename("../escape.mp4"));
        assert!(!is_valid_video_filename("sub/file.mp4"));
        assert!(!is_valid_video_filename(".hidden.mp4"));
        assert!(!is_valid_video_filename(&"a".repeat(129)));
    }

    #[test]
    fn test_create_prunes_stale_non_processing_only() {
        let reg = json!({
            "old_done": { "status": "ready", "updated_at": 10.0, "user_id": 1 },
            "old_proc": { "status": "processing", "updated_at": 0.0, "user_id": 1 },
            "fresh_done": { "status": "ready", "updated_at": 999900.0, "user_id": 1 }
        });
        let res = op_create_record_plan(&json!({
            "registry": reg,
            "video_id": "v_new",
            "name": "clip.mp4",
            "size_bytes": 123,
            "user_id": 1,
            "now": 1000000.0,
            "ttl_s": 1000.0,
            "process_owner": null,
        }))
        .unwrap();
        assert_eq!(res["pruned"], 1);
        let updated = res["registry"].as_object().unwrap();
        assert!(!updated.contains_key("old_done"));
        assert!(updated.contains_key("old_proc"));
        assert!(updated.contains_key("fresh_done"));
        assert!(updated.contains_key("v_new"));
    }

    #[test]
    fn test_lookup_enforces_owner() {
        let reg = json!({
            "v1": { "video_id": "v1", "user_id": 7, "status": "processing", "process_owner": {"pid": 1} }
        });
        let ok =
            op_lookup_record(&json!({"registry": reg, "video_id": "v1", "user_id": 7})).unwrap();
        assert!(ok["record"].is_object());
        assert_eq!(ok["check_owner"], true);

        let denied =
            op_lookup_record(&json!({"registry": reg, "video_id": "v1", "user_id": 8})).unwrap();
        assert!(denied["record"].is_null());
        assert_eq!(denied["check_owner"], false);
    }
}
