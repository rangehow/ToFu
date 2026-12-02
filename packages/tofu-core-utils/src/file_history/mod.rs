//! Pure-Rust `file_history` domain module.
//!
//! Owns snapshot-log v2 delta encoding/materialization, bounded JSONL forward
//! and reverse streaming, tail-index cache validation/construction, compaction
//! staging & orphan blob GC, path boundary validation, backup staging,
//! rewind/restore planning, external-edit scanning, and unified diffing.

mod codec;
mod diff;
mod paths;
mod snapshot_log;
mod store_ops;

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

use codec::{
    apply_files_delta, build_reverse_files_delta, compact_json_string, encode_snapshot_record,
    materialize_snapshot_record, MIN_DELTA_SAVINGS_BYTES, SNAPSHOT_DELTA_ANCHOR_EVERY,
};
use paths::{backup_blob_path, hash_rel_path, normalize_rel, normalize_rel_list, restore_target};
use snapshot_log::{
    append_snapshot_record, collect_snapshot_refs, compact_finalize, compact_prepare,
    diff_name_status, diff_text, find_latest_by_metadata, find_snapshot,
    find_snapshot_with_previous, get_snapshot_file_maps, latest_snapshot_id, list_history,
    read_materialized_snapshots, snapshot_log_fingerprint, DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
    DEFAULT_MAX_SNAPSHOT_TAIL_BYTES,
};
use store_ops::{
    build_snapshot_record, disk_matches_last_backup, ensure_store, gc_old_versions, plan_restore,
    plan_rewind, reconcile_tracked_stats, scan_external_edits, stage_explicit, stage_from_disk,
};

pub const OP_NAMES: &[&str] = &[
    "fh_compact_json_bytes",
    "fh_encode_snapshot_record",
    "fh_materialize_snapshot_record",
    "fh_build_reverse_files_delta",
    "fh_apply_files_delta",
    "fh_hash_rel_path",
    "fh_backup_blob_path",
    "fh_normalize_rel",
    "fh_normalize_rel_list",
    "fh_restore_target",
    "fh_ensure_store",
    "fh_stage_from_disk",
    "fh_stage_explicit",
    "fh_gc_old_versions",
    "fh_collect_snapshot_refs",
    "fh_snapshot_log_fingerprint",
    "fh_read_materialized_snapshots",
    "fh_append_snapshot_record",
    "fh_latest_snapshot_id",
    "fh_find_latest_by_metadata",
    "fh_get_snapshot_file_maps",
    "fh_find_snapshot",
    "fh_find_snapshot_with_previous",
    "fh_compact_prepare",
    "fh_compact_finalize",
    "fh_build_snapshot_record",
    "fh_list_history",
    "fh_diff_name_status",
    "fh_plan_rewind",
    "fh_plan_restore",
    "fh_scan_external_edits",
    "fh_disk_matches_last_backup",
    "fh_reconcile_tracked_stats",
    "fh_diff_text",
];

fn req_str<'a>(payload: &'a Value, key: &str) -> CoreUtilsResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error(format!("missing string field '{key}'")))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn opt_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_u64(payload: &Value, key: &str, default: u64) -> u64 {
    payload.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(default)
}

fn opt_obj<'a>(payload: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    payload.get(key).and_then(Value::as_object)
}

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "fh_compact_json_bytes" => {
            let body = payload.get("payload").unwrap_or(&Value::Null);
            Ok(Value::String(compact_json_string(body)?))
        }
        "fh_encode_snapshot_record" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let previous = payload.get("previous_record").filter(|v| !v.is_null());
            let delta_depth = opt_i64(payload, "delta_depth", 0);
            let anchor_every = opt_i64(payload, "anchor_every", SNAPSHOT_DELTA_ANCHOR_EVERY);
            let min_savings = opt_usize(payload, "min_delta_savings", MIN_DELTA_SAVINGS_BYTES);
            let (stored, new_depth) =
                encode_snapshot_record(record, previous, delta_depth, anchor_every, min_savings)?;
            Ok(json!({"stored": stored, "delta_depth": new_depth}))
        }
        "fh_materialize_snapshot_record" => {
            let stored = payload.get("stored_record").unwrap_or(&Value::Null);
            let base_id = opt_str(payload, "base_id");
            let base_files = opt_obj(payload, "base_files");
            let delta_depth = opt_i64(payload, "delta_depth", 0);
            match materialize_snapshot_record(stored, base_id, base_files, delta_depth) {
                Some(m) => Ok(json!({
                    "materialized": m.record,
                    "snapshot_id": m.snapshot_id,
                    "files": Value::Object(m.files),
                    "delta_depth": m.delta_depth,
                })),
                None => Ok(Value::Null),
            }
        }
        "fh_build_reverse_files_delta" => {
            let prev = opt_obj(payload, "previous_files");
            let Some(cur) = opt_obj(payload, "current_files") else {
                return Ok(Value::Null);
            };
            Ok(build_reverse_files_delta(prev, cur).unwrap_or(Value::Null))
        }
        "fh_apply_files_delta" => {
            let Some(files) = opt_obj(payload, "files") else {
                return Ok(Value::Null);
            };
            let delta = payload.get("delta").unwrap_or(&Value::Null);
            Ok(apply_files_delta(files, delta)
                .map(Value::Object)
                .unwrap_or(Value::Null))
        }
        "fh_hash_rel_path" => {
            let rel_path = req_str(payload, "rel_path")?;
            Ok(Value::String(hash_rel_path(rel_path)))
        }
        "fh_backup_blob_path" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_path = req_str(payload, "rel_path")?;
            let version = opt_i64(payload, "version", 0);
            Ok(Value::String(
                backup_blob_path(base_path, rel_path, version)
                    .to_string_lossy()
                    .into_owned(),
            ))
        }
        "fh_normalize_rel" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_path = req_str(payload, "rel_path")?;
            Ok(normalize_rel(base_path, rel_path)
                .map(Value::String)
                .unwrap_or(Value::Null))
        }
        "fh_normalize_rel_list" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_paths: Vec<String> = payload
                .get("rel_paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let normalized = normalize_rel_list(base_path, &rel_paths);
            Ok(Value::Array(
                normalized.into_iter().map(Value::String).collect(),
            ))
        }
        "fh_restore_target" => {
            let base_path = req_str(payload, "base_path")?;
            let rel = payload.get("rel").and_then(Value::as_str);
            Ok(Value::String(restore_target(base_path, rel)?))
        }
        "fh_ensure_store" => {
            let base_path = req_str(payload, "base_path")?;
            Ok(Value::String(ensure_store(base_path)?))
        }
        "fh_stage_from_disk" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_path = req_str(payload, "rel_path")?;
            let empty = Map::new();
            let tracked = opt_obj(payload, "tracked").unwrap_or(&empty);
            let task_id = opt_str(payload, "task_id");
            let max_backup = opt_u64(payload, "max_backup_bytes", 16 * 1024 * 1024);
            let max_versions = opt_i64(payload, "max_versions_per_file", 20);
            Ok(stage_from_disk(
                base_path,
                rel_path,
                tracked,
                task_id,
                max_backup,
                max_versions,
            ))
        }
        "fh_stage_explicit" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_path = req_str(payload, "rel_path")?;
            let content_b64 = req_str(payload, "content_b64")?;
            let empty = Map::new();
            let tracked = opt_obj(payload, "tracked").unwrap_or(&empty);
            let task_id = opt_str(payload, "task_id");
            let max_backup = opt_u64(payload, "max_backup_bytes", 16 * 1024 * 1024);
            let max_versions = opt_i64(payload, "max_versions_per_file", 20);
            stage_explicit(
                base_path,
                rel_path,
                content_b64,
                tracked,
                task_id,
                max_backup,
                max_versions,
            )
        }
        "fh_gc_old_versions" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_path = req_str(payload, "rel_path")?;
            let latest = opt_i64(payload, "latest", 0);
            let max_versions = opt_i64(payload, "max_versions_per_file", 20);
            let referenced: HashSet<i64> = payload
                .get("referenced")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            Ok(Value::from(gc_old_versions(
                base_path,
                rel_path,
                latest,
                max_versions,
                &referenced,
            )))
        }
        "fh_collect_snapshot_refs" => {
            let snapshots = payload
                .get("snapshots")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let rel_path = req_str(payload, "rel_path")?;
            let max_pairs = opt_usize(payload, "max_pairs", 100_000);
            Ok(collect_snapshot_refs(snapshots, rel_path, max_pairs))
        }
        "fh_snapshot_log_fingerprint" => {
            let base_path = req_str(payload, "base_path")?;
            Ok(snapshot_log_fingerprint(base_path).unwrap_or(Value::Null))
        }
        "fh_read_materialized_snapshots" => {
            let base_path = req_str(payload, "base_path")?;
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            Ok(Value::Array(read_materialized_snapshots(
                base_path, max_record,
            )))
        }
        "fh_append_snapshot_record" => {
            let base_path = req_str(payload, "base_path")?;
            let record = payload.get("record").unwrap_or(&Value::Null);
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            append_snapshot_record(base_path, record, max_record, max_tail)
        }
        "fh_latest_snapshot_id" => {
            let base_path = req_str(payload, "base_path")?;
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(latest_snapshot_id(base_path, max_record, max_tail)
                .map(Value::String)
                .unwrap_or(Value::Null))
        }
        "fh_find_latest_by_metadata" => {
            let base_path = req_str(payload, "base_path")?;
            let task_id = opt_str(payload, "task_id");
            let conv_id = opt_str(payload, "conv_id");
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(
                find_latest_by_metadata(base_path, task_id, conv_id, max_record, max_tail)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            )
        }
        "fh_get_snapshot_file_maps" => {
            let base_path = req_str(payload, "base_path")?;
            let from_id = opt_str(payload, "from_id");
            let to_id = opt_str(payload, "to_id").unwrap_or("");
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            match get_snapshot_file_maps(base_path, from_id, to_id, max_record, max_tail) {
                Some((from_files, to_files)) => Ok(json!({
                    "fromFiles": Value::Object(from_files),
                    "toFiles": Value::Object(to_files),
                })),
                None => Ok(Value::Null),
            }
        }
        "fh_find_snapshot" => {
            let base_path = req_str(payload, "base_path")?;
            let snapshot_id = opt_str(payload, "snapshot_id").unwrap_or("");
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(find_snapshot(base_path, snapshot_id, max_record, max_tail).unwrap_or(Value::Null))
        }
        "fh_find_snapshot_with_previous" => {
            let base_path = req_str(payload, "base_path")?;
            let snapshot_id = opt_str(payload, "snapshot_id").unwrap_or("");
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            let (target, previous) =
                find_snapshot_with_previous(base_path, snapshot_id, max_record, max_tail);
            Ok(json!({"target": target, "previous": previous}))
        }
        "fh_compact_prepare" => {
            let base_path = req_str(payload, "base_path")?;
            let max_snapshots = opt_i64(payload, "max_snapshots", 2000);
            let rewrite_bytes = opt_u64(payload, "rewrite_bytes", 64 * 1024 * 1024);
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(compact_prepare(
                base_path,
                max_snapshots,
                rewrite_bytes,
                max_record,
                max_tail,
            ))
        }
        "fh_compact_finalize" => {
            let base_path = req_str(payload, "base_path")?;
            let written = opt_i64(payload, "written", 0);
            let latest = payload.get("latest").filter(|v| !v.is_null());
            let previous = payload.get("previous").filter(|v| !v.is_null());
            let delta_depth = opt_i64(payload, "delta_depth", 0);
            let references = opt_obj(payload, "references");
            let empty = Map::new();
            let tracked = opt_obj(payload, "tracked").unwrap_or(&empty);
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(compact_finalize(
                base_path,
                written,
                latest,
                previous,
                delta_depth,
                references,
                tracked,
                max_tail,
            ))
        }
        "fh_build_snapshot_record" => {
            let empty = Map::new();
            let tracked = opt_obj(payload, "tracked").unwrap_or(&empty);
            let task_id = opt_str(payload, "task_id");
            let conv_id = opt_str(payload, "conv_id");
            let message_id = opt_str(payload, "message_id");
            let tool_names = payload
                .get("tool_names")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let summary = opt_str(payload, "summary");
            let external = payload
                .get("external")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let redo_of = opt_str(payload, "redo_of");
            Ok(build_snapshot_record(
                tracked, task_id, conv_id, message_id, tool_names, summary, external, redo_of,
            )
            .unwrap_or(Value::Null))
        }
        "fh_list_history" => {
            let base_path = req_str(payload, "base_path")?;
            let path = opt_str(payload, "path");
            let limit = opt_i64(payload, "limit", 20);
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            Ok(Value::Array(list_history(
                base_path, path, limit, max_record,
            )))
        }
        "fh_diff_name_status" => {
            let base_path = req_str(payload, "base_path")?;
            let from_id = opt_str(payload, "from_id");
            let to_id = opt_str(payload, "to_id").unwrap_or("");
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(Value::Array(diff_name_status(
                base_path, from_id, to_id, max_record, max_tail,
            )))
        }
        "fh_plan_rewind" => {
            let target = payload.get("target").unwrap_or(&Value::Null);
            let prior = payload.get("prior").filter(|v| !v.is_null());
            Ok(plan_rewind(target, prior))
        }
        "fh_plan_restore" => {
            let target = payload.get("target").unwrap_or(&Value::Null);
            let prior = payload.get("prior").filter(|v| !v.is_null());
            Ok(plan_restore(target, prior))
        }
        "fh_scan_external_edits" => {
            let base_path = req_str(payload, "base_path")?;
            let empty = Map::new();
            let tracked = opt_obj(payload, "tracked").unwrap_or(&empty);
            let known: HashSet<String> = payload
                .get("known_task_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(scan_external_edits(base_path, tracked, &known))
        }
        "fh_disk_matches_last_backup" => {
            let base_path = req_str(payload, "base_path")?;
            let rel_path = req_str(payload, "rel_path")?;
            let empty = Map::new();
            let info = opt_obj(payload, "info").unwrap_or(&empty);
            let abs_p = req_str(payload, "abs_p")?;
            Ok(Value::Bool(disk_matches_last_backup(
                base_path, rel_path, info, abs_p,
            )))
        }
        "fh_reconcile_tracked_stats" => {
            let empty = Map::new();
            let fresh = opt_obj(payload, "fresh").unwrap_or(&empty);
            let reconcile = opt_obj(payload, "reconcile").unwrap_or(&empty);
            Ok(reconcile_tracked_stats(fresh, reconcile))
        }
        "fh_diff_text" => {
            let base_path = req_str(payload, "base_path")?;
            let from_id = opt_str(payload, "from_id");
            let to_id = opt_str(payload, "to_id").unwrap_or("");
            let path = opt_str(payload, "path");
            let max_chars = opt_usize(payload, "max_chars", 100_000);
            let max_record = opt_usize(
                payload,
                "max_record_bytes",
                DEFAULT_MAX_SNAPSHOT_RECORD_BYTES,
            );
            let max_tail = opt_usize(payload, "max_tail_bytes", DEFAULT_MAX_SNAPSHOT_TAIL_BYTES);
            Ok(Value::String(diff_text(
                base_path, from_id, to_id, path, max_chars, max_record, max_tail,
            )))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown file_history op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("tofu-fh-test-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn str_path(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn all_op_names_start_with_fh_and_dispatch() {
        let mut state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("fh_"), "op {op} missing fh_ prefix");
            let res = dispatch(&mut state, op, &json!({}));
            if let Err(err) = res {
                assert!(
                    !err.message.starts_with("unknown file_history op:"),
                    "op {op} was not wired into dispatch"
                );
            }
        }
    }

    #[test]
    fn ensure_store_rejects_missing_root_and_creates_nested_gitignore() {
        let mut state = RpcState::new();
        let root = TempRoot::new();
        let missing = root.0.join("retired-clone");
        let err = dispatch(
            &mut state,
            "fh_ensure_store",
            &json!({"base_path": missing.to_string_lossy()}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "FileNotFoundError");
        assert!(!missing.exists());

        let sd = dispatch(
            &mut state,
            "fh_ensure_store",
            &json!({"base_path": root.str_path()}),
        )
        .unwrap();
        assert!(sd.as_str().unwrap().ends_with(".tofu/file-history"));
        let gi = fs::read_to_string(root.0.join(".tofu/file-history/.gitignore")).unwrap();
        assert!(gi.lines().any(|l| l == "*"));
        assert!(gi.lines().any(|l| l == "!.gitignore"));
    }

    #[test]
    fn append_tail_diff_torn_line_and_compaction_lifecycle() {
        let mut state = RpcState::new();
        let root = TempRoot::new();
        let base = root.str_path();
        dispatch(&mut state, "fh_ensure_store", &json!({"base_path": base})).unwrap();

        let mut files = Map::new();
        for i in 0..300 {
            files.insert(format!("src/mod_{i:04}.py"), json!(1));
        }
        let r1 = json!({"id": "s1", "taskId": "t1", "convId": "c1", "files": files});
        let mut files2 = files.clone();
        files2.insert("src/mod_0003.py".to_owned(), json!(2));
        files2.insert("src/new.py".to_owned(), json!(1));
        files2.insert("src/mod_0000.py".to_owned(), json!(0));
        let r2 = json!({"id": "s2", "taskId": "t2", "convId": "c1", "files": files2});

        let a1 = dispatch(
            &mut state,
            "fh_append_snapshot_record",
            &json!({"base_path": base, "record": r1}),
        )
        .unwrap();
        assert_eq!(a1["snapshotCount"], json!(1));
        fs::write(
            paths::snapshot_tail_path(&base),
            serde_json::to_vec(&a1["tailPayload"]).unwrap(),
        )
        .unwrap();

        let a2 = dispatch(
            &mut state,
            "fh_append_snapshot_record",
            &json!({"base_path": base, "record": r2}),
        )
        .unwrap();
        assert_eq!(a2["snapshotCount"], json!(2));
        fs::write(
            paths::snapshot_tail_path(&base),
            serde_json::to_vec(&a2["tailPayload"]).unwrap(),
        )
        .unwrap();

        // Adjacent diff served via tail index.
        let diff = dispatch(
            &mut state,
            "fh_diff_name_status",
            &json!({"base_path": base, "from_id": "s1", "to_id": "s2"}),
        )
        .unwrap();
        let diff_arr = diff.as_array().unwrap();
        assert_eq!(diff_arr.len(), 3);
        assert!(diff_arr.contains(&json!({"path": "src/mod_0003.py", "action": "modified"})));
        assert!(diff_arr.contains(&json!({"path": "src/new.py", "action": "created"})));
        assert!(diff_arr.contains(&json!({"path": "src/mod_0000.py", "action": "deleted"})));

        // Torn suffix does not poison next append.
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(paths::snapshots_path(&base))
            .unwrap();
        std::io::Write::write_all(&mut f, b"{\"id\":\"torn\"").unwrap();
        let r3 = json!({"id": "s3", "taskId": "t3", "convId": "c2", "files": files2});
        let a3 = dispatch(
            &mut state,
            "fh_append_snapshot_record",
            &json!({"base_path": base, "record": r3}),
        )
        .unwrap();
        assert_eq!(a3["snapshotCount"], json!(3));

        // Compaction refuses when raw line count != materializable count (torn line present).
        let refused = dispatch(
            &mut state,
            "fh_compact_prepare",
            &json!({"base_path": base, "max_snapshots": 2, "rewrite_bytes": 1}),
        )
        .unwrap();
        assert_eq!(refused["action"], json!("refused"));
    }

    #[test]
    fn stage_backup_content_guard_and_diff_text() {
        let mut state = RpcState::new();
        let root = TempRoot::new();
        let base = root.str_path();
        dispatch(&mut state, "fh_ensure_store", &json!({"base_path": base})).unwrap();

        let file_path = root.0.join("a.txt");
        fs::write(&file_path, b"line1\nline2\n").unwrap();
        let s1 = dispatch(
            &mut state,
            "fh_stage_from_disk",
            &json!({"base_path": base, "rel_path": "a.txt", "tracked": {}, "task_id": "t1"}),
        )
        .unwrap();
        assert_eq!(s1["version"], json!(1));
        let tracked1 = json!({"a.txt": s1["entry"]});

        // Content guard confirms identical disk bytes match backup v1.
        let matches = dispatch(
            &mut state,
            "fh_disk_matches_last_backup",
            &json!({
                "base_path": base,
                "rel_path": "a.txt",
                "info": tracked1["a.txt"],
                "abs_p": file_path.to_string_lossy(),
            }),
        )
        .unwrap();
        assert_eq!(matches, json!(true));

        // Modify file with a distinct length (defeating same-tick size+mtime dedup) and stage v2.
        fs::write(&file_path, b"line1\nLINE2-updated\n").unwrap();
        let s2 = dispatch(
            &mut state,
            "fh_stage_from_disk",
            &json!({"base_path": base, "rel_path": "a.txt", "tracked": tracked1, "task_id": "t2"}),
        )
        .unwrap();
        assert_eq!(s2["version"], json!(2));

        dispatch(
            &mut state,
            "fh_append_snapshot_record",
            &json!({"base_path": base, "record": {"id": "snap1", "files": {"a.txt": 1}}}),
        )
        .unwrap();
        dispatch(
            &mut state,
            "fh_append_snapshot_record",
            &json!({"base_path": base, "record": {"id": "snap2", "files": {"a.txt": 2}}}),
        )
        .unwrap();

        let text = dispatch(
            &mut state,
            "fh_diff_text",
            &json!({"base_path": base, "from_id": "snap1", "to_id": "snap2"}),
        )
        .unwrap();
        let s = text.as_str().unwrap();
        assert!(s.contains("--- a/a.txt\n+++ b/a.txt\n"));
        assert!(s.contains("-line2\n+LINE2-updated\n"));
    }
}
