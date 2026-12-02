//! Automatic native fastpath selection, census, capacity governance, and projection reclaim.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::codecs::sha256_hex;
use crate::rpc::{RpcError, RpcResult};
use crate::storage::projection_paths::op_read_owner;

const MARKER_MAX_BYTES: usize = 16384;
const COPY_BYTES_PER_SECOND: f64 = (100 * 1024 * 1024) as f64;
const ADMISSION_GROWTH_RATIO: f64 = 1.0;
const INODE_RESERVE_FRACTION: f64 = 0.05;
const PRESSURE_HEADROOM_RATIO: f64 = 0.5;
const CRITICAL_HEADROOM_RATIO: f64 = 0.2;
const MIN_PRESSURE_HEADROOM_BYTES: i64 = 2 * 1024 * 1024 * 1024;
const MIN_CRITICAL_HEADROOM_BYTES: i64 = 1024 * 1024 * 1024;
const CENSUS_BLOCK_DIRECTORIES: usize = 4;
const CENSUS_SAMPLED_FILES: usize = 32;
const DEFAULT_BLOCK_BYTES: f64 = (16 * 1024) as f64;
const DETAIL_LIMIT: usize = 500;
const CENSUS_MAX_AGE_SECONDS: f64 = 24.0 * 3600.0;
const ACTIVATION_BUDGET_FRACTION: f64 = 0.5;
const EXIT_COOLDOWN_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
const EXIT_RETRY_SECONDS: f64 = 6.0 * 3600.0;
const RETIRED_MARK: &str = ".retired-";
const PROJECTION_NAMESPACE: &str = "tofudb-search";
const OWNER_MARKER_SUFFIX: &str = ".authority";

fn trunc_chars(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    values[values.len() / 2]
}

pub fn op_launch_inputs(payload: &Value) -> RpcResult<Value> {
    let vals = payload
        .get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    // Match Python's `json.dumps(values)` (which uses ", " separators and ASCII escaping).
    let mut parts = Vec::with_capacity(vals.len());
    for v in vals {
        let s = v.as_str().unwrap_or("");
        parts.push(crate::codecs::canonical_json_ascii(&Value::String(
            s.to_owned(),
        ))?);
    }
    let encoded = format!("[{}]", parts.join(", "));
    let digest = sha256_hex(encoded.as_bytes());
    Ok(Value::String(digest[..16].to_owned()))
}

pub fn op_read_marker(payload: &Value) -> RpcResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let path = Path::new(path_str);
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800) // O_NOFOLLOW | O_NONBLOCK on Linux
        .open(path);
    let Ok(mut f) = opened else {
        return Ok(json!({"marker": null, "base": ""}));
    };
    let Ok(meta) = f.metadata() else {
        return Ok(json!({"marker": null, "base": ""}));
    };
    if !meta.file_type().is_file() || meta.file_type().is_fifo() {
        return Ok(json!({"marker": null, "base": ""}));
    }
    let mut buf = vec![0u8; MARKER_MAX_BYTES + 1];
    let Ok(n) = f.read(&mut buf) else {
        return Ok(json!({"marker": null, "base": ""}));
    };
    if n > MARKER_MAX_BYTES {
        return Ok(json!({"marker": null, "base": ""}));
    }
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf[..n]) else {
        return Ok(json!({"marker": null, "base": ""}));
    };
    let base = marker_base_from_obj(&obj);
    Ok(json!({
        "marker": Value::Object(obj),
        "base": base,
    }))
}

fn marker_base_from_obj(obj: &Map<String, Value>) -> String {
    let local = obj
        .get("local_authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    if local.is_empty() || !Path::new(local).is_absolute() {
        return String::new();
    }
    Path::new(local)
        .parent()
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn op_measure_fsync_us(payload: &Value) -> RpcResult<Value> {
    let dir_str = payload
        .get("directory")
        .and_then(Value::as_str)
        .unwrap_or("");
    let samples = payload.get("samples").and_then(Value::as_u64).unwrap_or(16) as usize;
    if samples == 0 {
        return Ok(Value::Null);
    }
    let path = Path::new(dir_str).join(format!(".tofu-fastpath-fsync-{}", Uuid::new_v4().simple()));
    let opened = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path);
    let Ok(mut f) = opened else {
        return Ok(Value::Null);
    };
    let zeros = [0u8; 4096];
    let mut timings = Vec::with_capacity(samples);
    let res: std::io::Result<()> = (|| {
        for _ in 0..samples {
            let started = Instant::now();
            f.write_all(&zeros)?;
            f.sync_all()?;
            timings.push(started.elapsed().as_secs_f64() * 1e6);
        }
        Ok(())
    })();
    drop(f);
    let _ = fs::remove_file(&path);
    match res {
        Ok(()) => Ok(json!(median(timings))),
        Err(_) => Ok(Value::Null),
    }
}

pub fn op_measure_publish_us(payload: &Value) -> RpcResult<Value> {
    let dir_str = payload
        .get("directory")
        .and_then(Value::as_str)
        .unwrap_or("");
    let samples = payload.get("samples").and_then(Value::as_u64).unwrap_or(8) as usize;
    if samples == 0 {
        return Ok(Value::Null);
    }
    let dir = Path::new(dir_str);
    let Ok(dir_file) = File::open(dir) else {
        return Ok(Value::Null);
    };
    let zeros = [0u8; 4096];
    let mut timings = Vec::with_capacity(samples);
    for _ in 0..samples {
        let name = Uuid::new_v4().simple().to_string();
        let tmp = dir.join(format!(".tofu-fastpath-publish-{name}.tmp"));
        let fin = dir.join(format!(".tofu-fastpath-publish-{name}"));
        let started = Instant::now();
        let step: std::io::Result<()> = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&zeros)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &fin)?;
            dir_file.sync_all()?;
            timings.push(started.elapsed().as_secs_f64() * 1e6);
            fs::remove_file(&fin)?;
            Ok(())
        })();
        if step.is_err() {
            let _ = fs::remove_file(&tmp);
            let _ = fs::remove_file(&fin);
            return Ok(Value::Null);
        }
    }
    Ok(json!(median(timings)))
}

pub fn op_engine_admits(payload: &Value) -> RpcResult<Value> {
    let durable_fsync = payload["durable_fsync_us"].as_f64().unwrap_or(0.0);
    let local_fsync = payload["local_fsync_us"].as_f64().unwrap_or(0.0);
    let durable_lookup = payload["durable_lookup_us"].as_f64().unwrap_or(0.0);
    let local_lookup = payload["local_lookup_us"].as_f64().unwrap_or(0.0);
    let min_fsync = payload["min_fsync_speedup"].as_f64().unwrap_or(2.0);
    let min_meta = payload["min_metadata_speedup"].as_f64().unwrap_or(3.0);
    let max_reg = payload["max_fsync_regression"].as_f64().unwrap_or(1.5);
    let fsync_win = durable_fsync >= local_fsync * min_fsync;
    let meta_win =
        durable_lookup >= local_lookup * min_meta && local_fsync <= durable_fsync * max_reg;
    Ok(json!(fsync_win || meta_win))
}

fn py_round(v: f64) -> i64 {
    // Banker's rounding (round half to even), matching Python's `round()`.
    v.round_ties_even() as i64
}

pub fn op_take_census(payload: &Value) -> RpcResult<Value> {
    let auth_str = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(now_unix_secs);
    let started = Instant::now();
    let authority = Path::new(auth_str);
    let blocks_root = authority.join("blocks");

    let mut shards: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&blocks_root) {
        for ent in rd.flatten() {
            if let Ok(ft) = ent.file_type() {
                if ft.is_dir() {
                    if let Some(name) = ent.file_name().to_str() {
                        shards.push(name.to_owned());
                    }
                }
            }
        }
    }
    shards.sort();
    let shard_step = (shards.len() / CENSUS_BLOCK_DIRECTORIES).max(1);
    let sampled_shards: Vec<&String> = shards
        .iter()
        .step_by(shard_step)
        .take(CENSUS_BLOCK_DIRECTORIES)
        .collect();

    let mut shard_counts: Vec<usize> = Vec::new();
    let mut block_sizes: Vec<u64> = Vec::new();
    for name in &sampled_shards {
        let mut count = 0usize;
        if let Ok(rd) = fs::read_dir(blocks_root.join(name)) {
            for ent in rd.flatten() {
                if let Some(fname) = ent.file_name().to_str() {
                    if fname.starts_with('.') {
                        continue;
                    }
                }
                count += 1;
                if block_sizes.len() < CENSUS_SAMPLED_FILES {
                    if let Ok(meta) = fs::symlink_metadata(ent.path()) {
                        block_sizes.push(meta.len());
                    }
                }
            }
        }
        shard_counts.push(count);
    }

    let loose_files: i64 = if !shard_counts.is_empty() {
        let sum: usize = shard_counts.iter().sum();
        py_round((sum as f64 / shard_counts.len() as f64) * shards.len() as f64)
    } else {
        0
    };

    let seg_root = authority.join("payload-segments");
    let mut seg_names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&seg_root) {
        for ent in rd.flatten() {
            if let Some(name) = ent.file_name().to_str() {
                if name.ends_with(".pseg") {
                    seg_names.push(name.to_owned());
                }
            }
        }
    }
    let seg_step = (seg_names.len() / CENSUS_SAMPLED_FILES).max(1);
    let mut seg_sizes: Vec<u64> = Vec::new();
    for name in seg_names
        .iter()
        .step_by(seg_step)
        .take(CENSUS_SAMPLED_FILES)
    {
        if let Ok(meta) = fs::metadata(seg_root.join(name)) {
            seg_sizes.push(meta.len());
        }
    }
    let segment_bytes: i64 = if !seg_sizes.is_empty() {
        let sum: u64 = seg_sizes.iter().sum();
        py_round((sum as f64 / seg_sizes.len() as f64) * seg_names.len() as f64)
    } else {
        0
    };
    let block_bytes: f64 = if !block_sizes.is_empty() {
        let sum: u64 = block_sizes.iter().sum();
        sum as f64 / block_sizes.len() as f64
    } else {
        DEFAULT_BLOCK_BYTES
    };

    let mut root_bytes: i64 = 0;
    if let Ok(rd) = fs::read_dir(authority) {
        for ent in rd.flatten() {
            if let Ok(ft) = ent.file_type() {
                if ft.is_file() {
                    if let Ok(meta) = fs::symlink_metadata(ent.path()) {
                        root_bytes += meta.len() as i64;
                    }
                }
            }
        }
    }

    let packed_blocks = py_round(segment_bytes as f64 / block_bytes.max(1.0));
    let elapsed = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    Ok(json!({
        "authority": auth_str,
        "measuredAt": now,
        "looseBlockFiles": loose_files,
        "payloadSegmentFiles": seg_names.len(),
        "estimatedBlocks": loose_files + packed_blocks,
        "estimatedBytes": py_round(loose_files as f64 * block_bytes) + segment_bytes + root_bytes,
        "sampledShards": sampled_shards.len(),
        "elapsedSeconds": elapsed,
    }))
}

pub fn op_activation_seconds(payload: &Value) -> RpcResult<Value> {
    let blocks = payload["blocks"].as_i64().unwrap_or(0) as f64;
    let corpus_bytes = payload["corpus_bytes"].as_i64().unwrap_or(0) as f64;
    let src = payload["source_publish_us"].as_f64().unwrap_or(0.0);
    let dst = payload["target_publish_us"].as_f64().unwrap_or(0.0);
    let per_file = (src + dst) / 1e6;
    Ok(json!(
        blocks * per_file + 2.0 * corpus_bytes / COPY_BYTES_PER_SECOND
    ))
}

pub fn op_inode_check(payload: &Value) -> RpcResult<Value> {
    let f_files = payload["f_files"].as_i64().unwrap_or(0);
    let f_favail = payload["f_favail"].as_i64().unwrap_or(0);
    let required = payload["required"].as_i64().unwrap_or(0);
    if f_files == 0 {
        return Ok(json!({
            "passed": true,
            "detail": "filesystem reports no inode limit",
        }));
    }
    let reserve = (f_files as f64 * INODE_RESERVE_FRACTION) as i64;
    let passed = f_favail - required >= reserve;
    Ok(json!({
        "passed": passed,
        "detail": format!("{f_favail} free inodes for ~{required} block files (reserve {reserve})"),
    }))
}

pub fn op_headroom_status(payload: &Value) -> RpcResult<Value> {
    let total = payload["total_bytes"].as_i64().unwrap_or(0);
    let free = payload["free_bytes"].as_i64().unwrap_or(0);
    let reserve = payload["reserve_bytes"].as_i64().unwrap_or(0);
    let front_bytes = payload["front_bytes"].as_i64().unwrap_or(0);
    let front_files = payload["front_files"].as_i64().unwrap_or(0);
    let headroom = free - reserve;
    let pressure =
        MIN_PRESSURE_HEADROOM_BYTES.max((front_bytes as f64 * PRESSURE_HEADROOM_RATIO) as i64);
    let critical =
        MIN_CRITICAL_HEADROOM_BYTES.max((front_bytes as f64 * CRITICAL_HEADROOM_RATIO) as i64);
    let mut state = if headroom < critical {
        "critical"
    } else if headroom < pressure {
        "pressure"
    } else {
        "ok"
    };
    let mut out = Map::new();
    out.insert("freeBytes".into(), json!(free));
    out.insert("totalBytes".into(), json!(total));
    out.insert("headroomBytes".into(), json!(headroom));
    out.insert("frontBytes".into(), json!(front_bytes));
    out.insert("pressureBelowBytes".into(), json!(pressure));
    out.insert("criticalBelowBytes".into(), json!(critical));
    if let (Some(f_files), Some(f_favail)) = (
        payload.get("f_files").and_then(Value::as_i64),
        payload.get("f_favail").and_then(Value::as_i64),
    ) {
        if f_files != 0 {
            let inode_headroom = f_favail - (f_files as f64 * INODE_RESERVE_FRACTION) as i64;
            out.insert("inodesFree".into(), json!(f_favail));
            out.insert("inodeHeadroom".into(), json!(inode_headroom));
            let crit_i = 1i64.max((front_files as f64 * CRITICAL_HEADROOM_RATIO) as i64);
            let pres_i = 1i64.max((front_files as f64 * PRESSURE_HEADROOM_RATIO) as i64);
            if inode_headroom < crit_i {
                state = "critical";
            } else if state == "ok" && inode_headroom < pres_i {
                state = "pressure";
            }
        }
    }
    out.insert("state".into(), json!(state));
    Ok(Value::Object(out))
}

pub fn op_placement_detail(payload: &Value) -> RpcResult<Value> {
    let reason = payload["reason"].as_str().unwrap_or("");
    let corpus_bytes = payload["corpus_bytes"].as_i64().unwrap_or(0);
    let detail = match reason {
        "candidate-persistence-unknown" => "the only local candidate is a container overlay whose persistence the mount table cannot prove; TOFU_DB_FASTPATH=on accepts its loss window, or point TOFU_LOCAL_DIR at a persistent local disk".to_owned(),
        "candidate-persistence-ephemeral" => "temporary or memory-backed candidates cannot hold commits".to_owned(),
        "insufficient-space" => format!("the local tier cannot hold the ~{corpus_bytes} byte corpus plus equal growth room above its free-space reserve"),
        "insufficient-speedup" => "local metadata lookups are not decisively faster".to_owned(),
        "candidate-on-source-volume" => "the candidate shares the authority volume".to_owned(),
        "candidate-not-local" => "the candidate root is not on a local volume".to_owned(),
        "no-candidate" => "no candidate root is configured".to_owned(),
        other => other.to_owned(),
    };
    Ok(Value::String(detail))
}

pub fn op_projection_admission(payload: &Value) -> RpcResult<Value> {
    let blocks = payload["blocks"].as_i64().unwrap_or(0);
    let est_bytes = payload["estimated_bytes"].as_i64().unwrap_or(0);
    let size = (est_bytes as f64 * (1.0 + ADMISSION_GROWTH_RATIO)) as i64;
    let space = payload["space"].as_bool().unwrap_or(false);
    let inodes = payload["inodes"].as_bool().unwrap_or(false);
    let inode_detail = payload["inode_detail"].as_str().unwrap_or("");
    let selected = space && inodes;
    let avail = if space { "available" } else { "not available" };
    let detail = trunc_chars(
        &format!(
            "rebuilding the ~{blocks}-block data-volume projection with equal growth room needs ~{size} bytes ({avail}); {inode_detail}"
        ),
        DETAIL_LIMIT,
    );
    Ok(json!({
        "selected": selected,
        "reason": if selected { "selected" } else { "insufficient-capacity" },
        "detail": detail,
    }))
}

pub fn op_record_launch(payload: &Value) -> RpcResult<Value> {
    let now = payload["now"].as_f64().unwrap_or_else(now_unix_secs);
    let mode = payload["mode"].as_str().unwrap_or("");
    let selected = payload["selected"].as_bool().unwrap_or(false);
    let base = payload["base"].as_str().unwrap_or("");
    let reason = payload["reason"].as_str().unwrap_or("");
    let detail = payload["detail"].as_str().unwrap_or("");
    let checks = payload.get("checks").cloned().unwrap_or_else(|| json!([]));
    let census_at = payload
        .get("census_measured_at")
        .cloned()
        .unwrap_or(Value::Null);
    let inputs = payload["inputs"].as_str().unwrap_or("");
    let witness = payload.get("witness").and_then(Value::as_object);
    let declined = payload.get("declined").and_then(Value::as_object);
    let prev_front = payload
        .get("previous_active_front")
        .and_then(Value::as_object);
    let has_marker = payload["has_fastpath_marker"].as_bool().unwrap_or(false);

    let outcome = if witness.is_some() {
        "active"
    } else if selected {
        "engine-declined"
    } else {
        "classic"
    };
    let eng_reason = declined
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let eng_detail = declined
        .and_then(|d| d.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let record = json!({
        "at": now,
        "mode": mode,
        "reason": reason,
        "detail": detail,
        "base": base,
        "outcome": outcome,
        "engineReason": trunc_chars(eng_reason, 80),
        "engineDetail": trunc_chars(eng_detail, DETAIL_LIMIT),
        "censusMeasuredAt": census_at,
        "inputs": inputs,
        "checks": checks,
    });

    let mut active_front = Value::Null;
    let mut pop_active_front = false;
    if outcome == "active" {
        let w = witness.unwrap();
        let front = w
            .get("localAuthority")
            .and_then(Value::as_str)
            .unwrap_or("");
        let shadow = w
            .get("shadowDirectory")
            .and_then(Value::as_str)
            .unwrap_or("");
        let same = prev_front
            .and_then(|p| p.get("localAuthority"))
            .and_then(Value::as_str)
            == Some(front);
        let prev_origin = prev_front
            .and_then(|p| p.get("origin"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let origin = if let Some(po) = prev_origin.filter(|_| same) {
            po
        } else if matches!(reason, "selected" | "preparation-resume") {
            "automatic"
        } else if mode == "explicit" {
            "explicit"
        } else {
            "unknown"
        };
        let since = if same {
            prev_front
                .and_then(|p| p.get("since"))
                .cloned()
                .unwrap_or_else(|| json!(now))
        } else {
            json!(now)
        };
        active_front = json!({
            "localAuthority": front,
            "shadowDirectory": shadow,
            "origin": origin,
            "since": since,
        });
    } else if !has_marker {
        pop_active_front = true;
    }

    Ok(json!({
        "outcome": outcome,
        "record": record,
        "active_front": active_front,
        "pop_active_front": pop_active_front,
    }))
}

fn is_fresh<'a>(
    record: Option<&'a Value>,
    subject: &str,
    now: f64,
    max_age: f64,
) -> Option<&'a Map<String, Value>> {
    let obj = record?.as_object()?;
    if obj.get("authority").and_then(Value::as_str) != Some(subject) {
        return None;
    }
    let measured = obj.get("measuredAt").and_then(Value::as_f64)?;
    if now - measured > max_age {
        return None;
    }
    Some(obj)
}

pub fn op_exit_reason(payload: &Value) -> RpcResult<Value> {
    let has_marker = payload["has_fastpath_marker"].as_bool().unwrap_or(false);
    if !has_marker {
        return Ok(Value::Null);
    }
    let mode = payload["mode"].as_str().unwrap_or("");
    if mode == "explicit" {
        return Ok(Value::Null);
    }
    let now = payload["now"].as_f64().unwrap_or_else(now_unix_secs);
    let state = payload.get("state").and_then(Value::as_object);
    let journal = state.and_then(|s| s.get("exit")).and_then(Value::as_object);
    if let Some(j) = journal {
        if j.get("phase").and_then(Value::as_str) == Some("failed") {
            if let Some(failed_at) = j.get("failedAt").and_then(Value::as_f64) {
                if now - failed_at < EXIT_RETRY_SECONDS {
                    return Ok(Value::Null);
                }
            }
        }
    }
    let requested = state
        .and_then(|s| s.get("exitRequested"))
        .and_then(Value::as_object);
    if let Some(req) = requested {
        if !req.is_empty() && matches!(mode, "auto" | "on") {
            let reason = req
                .get("reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("capacity");
            return Ok(Value::String(reason.to_owned()));
        }
    }
    let origin = state
        .and_then(|s| s.get("activeFront"))
        .and_then(Value::as_object)
        .and_then(|af| af.get("origin"))
        .and_then(Value::as_str);
    if mode == "off" && origin == Some("automatic") {
        return Ok(Value::String("disabled".into()));
    }
    Ok(Value::Null)
}

pub fn op_may_seed(payload: &Value) -> RpcResult<Value> {
    let mode = payload["mode"].as_str().unwrap_or("off");
    if mode == "explicit" {
        return Ok(json!(true));
    }
    if payload["has_fastpath_marker"].as_bool().unwrap_or(false)
        || payload["has_pending_marker"].as_bool().unwrap_or(false)
    {
        return Ok(json!(true));
    }
    if mode == "off" {
        return Ok(json!(false));
    }
    let state = payload.get("state").and_then(Value::as_object);
    if let Some(phase) = state
        .and_then(|s| s.get("exit"))
        .and_then(Value::as_object)
        .and_then(|e| e.get("phase"))
        .and_then(Value::as_str)
    {
        if matches!(phase, "exporting" | "swapping") {
            return Ok(json!(true));
        }
    }
    let authority = payload["authority"].as_str().unwrap_or("");
    let now = payload["now"].as_f64().unwrap_or_else(now_unix_secs);
    let Some(census) = is_fresh(
        state.and_then(|s| s.get("census")),
        authority,
        now,
        CENSUS_MAX_AGE_SECONDS,
    ) else {
        return Ok(json!(false));
    };
    let last = state
        .and_then(|s| s.get("lastLaunch"))
        .and_then(Value::as_object);
    let inputs = payload["inputs"].as_str().unwrap_or("");
    let declined_same = last.is_some_and(|l| {
        matches!(
            l.get("outcome").and_then(Value::as_str),
            Some("classic" | "engine-declined")
        ) && l.get("censusMeasuredAt") == census.get("measuredAt")
            && l.get("inputs").and_then(Value::as_str) == Some(inputs)
    });
    Ok(json!(!declined_same))
}

pub fn op_retire_projection_copy(payload: &Value) -> RpcResult<Value> {
    let copy_str = payload
        .get("copy")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("copy is required"))?;
    match retire_copy_path(Path::new(copy_str)) {
        Some(p) => Ok(Value::String(p.to_string_lossy().into_owned())),
        None => Ok(Value::Null),
    }
}

fn retire_copy_path(copy: &Path) -> Option<PathBuf> {
    let lock_path = copy.join("LOCK");
    let lock_file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0x20000) // O_NOFOLLOW
        .open(&lock_path)
    {
        Ok(f) => Some(f),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    if let Some(ref f) = lock_file {
        if f.try_lock_exclusive().is_err() {
            return None;
        }
    }
    let name = copy.file_name()?.to_str()?;
    let retired = copy.with_file_name(format!("{name}{RETIRED_MARK}{}", Uuid::new_v4().simple()));
    let renamed = fs::rename(copy, &retired).is_ok();
    drop(lock_file);
    if renamed {
        Some(retired)
    } else {
        None
    }
}

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_retired_copy_name(name: &str, identity: &str) -> bool {
    let prefix = format!("{identity}{RETIRED_MARK}");
    name.strip_prefix(&prefix)
        .is_some_and(|suffix| suffix.len() == 32 && is_hex(suffix))
}

fn owned_directory(path: &Path, uid: Option<u32>) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_dir() && uid.is_none_or(|u| meta.uid() == u)
}

fn forget_owner_marker_path(namespaced: &Path) {
    if fs::symlink_metadata(namespaced).is_ok() {
        return;
    }
    let Some(name) = namespaced.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let Some(parent) = namespaced.parent() else {
        return;
    };
    if let Ok(rd) = fs::read_dir(parent) {
        for ent in rd.flatten() {
            if let Some(other) = ent.file_name().to_str() {
                if is_retired_copy_name(other, name) {
                    return;
                }
            }
        }
    }
    let marker = namespaced.with_file_name(format!("{name}{OWNER_MARKER_SUFFIX}"));
    let _ = fs::remove_file(marker);
}

fn add_check(checks: &mut Vec<Value>, name: &str, passed: bool, detail: &str) -> bool {
    checks.push(json!({
        "check": name,
        "passed": passed,
        "detail": trunc_chars(detail, DETAIL_LIMIT),
    }));
    passed
}

fn decided_plan(
    selected: bool,
    base: &str,
    reason: &str,
    detail: &str,
    checks: Vec<Value>,
    census_at: Option<f64>,
) -> Value {
    json!({
        "decided": true,
        "selected": selected,
        "base": base,
        "reason": reason,
        "detail": trunc_chars(detail, DETAIL_LIMIT),
        "checks": checks,
        "census_measured_at": census_at,
    })
}

pub fn op_plan_launch_pre(payload: &Value) -> RpcResult<Value> {
    let mode = payload["mode"].as_str().unwrap_or("off");
    let authority = payload["authority"].as_str().unwrap_or("");
    let transport = payload["transport"].as_str().unwrap_or("");
    let durability = payload["durability"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let wal_flush = payload["wal_flush_interval_ms"]
        .as_str()
        .unwrap_or("")
        .trim();
    let disable_online_bg = payload["disable_online_bg"].as_bool().unwrap_or(false);
    let src_class = payload["source_storage_class"].as_str().unwrap_or("");
    let src_fs = payload["source_fs_type"].as_str().unwrap_or("");
    let remote_classes: HashSet<&str> = payload["remote_classes"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let state = payload.get("state").and_then(Value::as_object);
    let now = payload["now"].as_f64().unwrap_or_else(now_unix_secs);
    let mut checks: Vec<Value> = Vec::new();

    if mode == "explicit" {
        return Ok(decided_plan(
            false,
            "",
            "explicit",
            "TOFU_DB_FASTPATH_DIR selects the base; engine admission is required",
            checks,
            None,
        ));
    }
    if payload["has_fastpath_marker"].as_bool().unwrap_or(false) {
        let base = payload
            .get("fastpath_marker")
            .and_then(Value::as_object)
            .map(marker_base_from_obj)
            .unwrap_or_default();
        if base.is_empty() {
            return Ok(decided_plan(
                false,
                "",
                "fenced-unreadable",
                "the relocation fence is unreadable; recover it with the documented operator path",
                checks,
                None,
            ));
        }
        add_check(&mut checks, "relocation-fence", true, &base);
        let mut detail = "resuming the recorded local front".to_owned();
        if mode == "off" {
            detail.push_str("; TOFU_DB_FASTPATH=off applies after a completed planned exit");
        }
        return Ok(decided_plan(
            true,
            &base,
            "fenced-resume",
            &detail,
            checks,
            None,
        ));
    }
    if mode == "off" {
        return Ok(decided_plan(
            false,
            "",
            "disabled",
            "TOFU_DB_FASTPATH=off",
            checks,
            None,
        ));
    }
    if payload["has_pending_marker"].as_bool().unwrap_or(false) {
        let base = payload
            .get("pending_marker")
            .and_then(Value::as_object)
            .map(marker_base_from_obj)
            .unwrap_or_default();
        let last = state
            .and_then(|s| s.get("lastLaunch"))
            .and_then(Value::as_object);
        let declined_same = last.is_some_and(|l| {
            l.get("base").and_then(Value::as_str) == Some(base.as_str())
                && l.get("outcome").and_then(Value::as_str) == Some("engine-declined")
        });
        if base.is_empty() || declined_same {
            return Ok(decided_plan(
                false,
                "",
                "preparation-blocked",
                "an interrupted preparation no longer matches its source; review and retire FASTPATH_PENDING and its shadow (docs/TOFUDB_FASTPATH.md)",
                checks,
                None,
            ));
        }
        add_check(&mut checks, "pending-preparation", true, &base);
        return Ok(decided_plan(
            true,
            &base,
            "preparation-resume",
            "resuming an interrupted seed",
            checks,
            None,
        ));
    }
    if !add_check(
        &mut checks,
        "daemon-transport",
        transport == "daemon",
        transport,
    ) {
        return Ok(decided_plan(
            false,
            "",
            "embedded-transport",
            "shadow replication needs the daemon transport",
            checks,
            None,
        ));
    }
    let strict = matches!(durability.as_str(), "" | "strict") && wal_flush.is_empty();
    let dur_label = if durability.is_empty() {
        "automatic"
    } else {
        durability.as_str()
    };
    if !add_check(&mut checks, "strict-durability", strict, dur_label) {
        return Ok(decided_plan(
            false,
            "",
            "durability-override",
            "an explicit Normal durability tier stays classic",
            checks,
            None,
        ));
    }
    if !add_check(&mut checks, "online-replication", !disable_online_bg, "") {
        return Ok(decided_plan(
            false,
            "",
            "online-background-disabled",
            "the shadow needs the online backup worker",
            checks,
            None,
        ));
    }
    let src_detail = format!("{src_fs} ({src_class})");
    if !add_check(
        &mut checks,
        "remote-source",
        remote_classes.contains(src_class),
        &src_detail,
    ) {
        return Ok(decided_plan(
            false,
            "",
            "source-local",
            "the authority already lives on a local volume",
            checks,
            None,
        ));
    }
    let census = is_fresh(
        state.and_then(|s| s.get("census")),
        authority,
        now,
        CENSUS_MAX_AGE_SECONDS,
    );
    if !add_check(&mut checks, "census", census.is_some(), "") {
        return Ok(decided_plan(
            false,
            "",
            "census-pending",
            "the corpus has not been measured yet; the running server measures it in the background for the next launch",
            checks,
            None,
        ));
    }
    let census = census.unwrap();
    let census_at = census.get("measuredAt").and_then(Value::as_f64);
    if let Some(exit_rec) = state.and_then(|s| s.get("exit")).and_then(Value::as_object) {
        if exit_rec.get("reason").and_then(Value::as_str) == Some("capacity") {
            if let Some(completed_at) = exit_rec.get("completedAt").and_then(Value::as_f64) {
                if now - completed_at < EXIT_COOLDOWN_SECONDS {
                    add_check(
                        &mut checks,
                        "exit-cooldown",
                        false,
                        &format!("capacity exit at {completed_at:.0}"),
                    );
                    return Ok(decided_plan(
                        false,
                        "",
                        "capacity-exit-cooldown",
                        "the last front left this tier for capacity",
                        checks,
                        census_at,
                    ));
                }
            }
        }
    }
    let corpus_bytes = census
        .get("estimatedBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let corpus_blocks = census
        .get("estimatedBlocks")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(json!({
        "decided": false,
        "checks": checks,
        "census_measured_at": census_at,
        "corpus_bytes": corpus_bytes,
        "corpus_blocks": corpus_blocks,
        "required_bytes": (corpus_bytes as f64 * (1.0 + ADMISSION_GROWTH_RATIO)) as i64,
        "required_blocks": (corpus_blocks as f64 * (1.0 + ADMISSION_GROWTH_RATIO)) as i64,
        "source_publish": census.get("sourcePublishMicros").cloned().unwrap_or(Value::Null),
    }))
}

pub fn op_plan_launch_mid(payload: &Value) -> RpcResult<Value> {
    let mode = payload["mode"].as_str().unwrap_or("auto");
    let mut checks = payload["checks"].as_array().cloned().unwrap_or_default();
    let census_at = payload["census_measured_at"].as_f64();
    let corpus_bytes = payload["corpus_bytes"].as_i64().unwrap_or(0);
    let corpus_blocks = payload["corpus_blocks"].as_i64().unwrap_or(0);
    let placement_selected = payload["placement_selected"].as_bool().unwrap_or(false);
    let placement_reason = payload["placement_reason"].as_str().unwrap_or("");
    let placement_status = payload["placement_status_json"].as_str().unwrap_or("");
    let base_str = payload["base"].as_str().unwrap_or("");

    if !add_check(
        &mut checks,
        "placement",
        placement_selected,
        placement_status,
    ) {
        let detail = op_placement_detail(
            &json!({"reason": placement_reason, "corpus_bytes": corpus_bytes}),
        )?
        .as_str()
        .unwrap_or("")
        .to_owned();
        return Ok(decided_plan(
            false,
            "",
            &format!("placement-{placement_reason}"),
            &detail,
            checks,
            census_at,
        ));
    }
    let proj_str = payload["projection_directory"].as_str().unwrap_or("");
    if !proj_str.is_empty() {
        let proj = Path::new(proj_str);
        let base = Path::new(base_str);
        let overlap = proj.starts_with(base) || base.starts_with(proj);
        if !add_check(&mut checks, "projection-disjoint", !overlap, proj_str) {
            return Ok(decided_plan(
                false,
                "",
                "projection-overlap",
                "the search projection must stay outside the front",
                checks,
                census_at,
            ));
        }
    }
    let inodes_ok = payload["inodes_ok"].as_bool().unwrap_or(false);
    let inode_detail = payload["inode_detail"].as_str().unwrap_or("");
    if !add_check(&mut checks, "inodes", inodes_ok, inode_detail) {
        return Ok(decided_plan(
            false,
            "",
            "inode-capacity",
            &format!("the local tier cannot hold the corpus as files: {inode_detail}"),
            checks,
            census_at,
        ));
    }
    let src_pub = payload.get("source_publish").and_then(Value::as_f64);
    let dst_pub = payload.get("target_publish").and_then(Value::as_f64);
    let (Some(sp), Some(dp)) = (src_pub, dst_pub) else {
        add_check(
            &mut checks,
            "activation-cost",
            false,
            "publication cost unmeasured",
        );
        return Ok(decided_plan(
            false,
            "",
            "activation-unmeasured",
            "per-file publication cost could not be measured",
            checks,
            census_at,
        ));
    };
    let seconds = (corpus_blocks as f64) * ((sp + dp) / 1e6)
        + 2.0 * (corpus_bytes as f64) / COPY_BYTES_PER_SECOND;
    let budget = payload["seed_timeout"].as_f64().unwrap_or(0.0) * ACTIVATION_BUDGET_FRACTION;
    if !add_check(
        &mut checks,
        "activation-cost",
        seconds <= budget,
        &format!(
            "{seconds:.0}s for ~{corpus_blocks} blocks / {corpus_bytes} bytes; budget {budget:.0}s"
        ),
    ) {
        return Ok(decided_plan(
            false,
            "",
            "activation-too-costly",
            &format!("first activation copies ~{corpus_blocks} block files twice (~{:.1} h); the seed budget allows {budget:.0}s", seconds / 3600.0),
            checks,
            census_at,
        ));
    }
    if mode == "on" {
        add_check(
            &mut checks,
            "speedup",
            true,
            "operator consent (TOFU_DB_FASTPATH=on); the engine probe decides",
        );
        return Ok(decided_plan(
            true,
            base_str,
            "selected",
            "operator consent",
            checks,
            census_at,
        ));
    }
    Ok(json!({"decided": false, "checks": checks}))
}

pub fn op_plan_launch_speedup(payload: &Value) -> RpcResult<Value> {
    let mut checks = payload["checks"].as_array().cloned().unwrap_or_default();
    let census_at = payload["census_measured_at"].as_f64();
    let base_str = payload["base"].as_str().unwrap_or("");
    let (Some(df), Some(lf), Some(dl), Some(ll)) = (
        payload.get("durable_fsync").and_then(Value::as_f64),
        payload.get("local_fsync").and_then(Value::as_f64),
        payload.get("durable_lookup").and_then(Value::as_f64),
        payload.get("local_lookup").and_then(Value::as_f64),
    ) else {
        add_check(&mut checks, "speedup", false, "unmeasured");
        return Ok(decided_plan(
            false,
            "",
            "speedup-unmeasured",
            "fsync or lookup latency could not be measured",
            checks,
            census_at,
        ));
    };
    let detail = format!("fsync {df:.0}->{lf:.0}us, lookup {dl:.0}->{ll:.0}us");
    let admits = op_engine_admits(&json!({
        "durable_fsync_us": df, "local_fsync_us": lf,
        "durable_lookup_us": dl, "local_lookup_us": ll,
        "min_fsync_speedup": payload["min_fsync_speedup"],
        "min_metadata_speedup": payload["min_metadata_speedup"],
        "max_fsync_regression": payload["max_fsync_regression"],
    }))?
    .as_bool()
    .unwrap_or(false);
    if !add_check(&mut checks, "speedup", admits, &detail) {
        return Ok(decided_plan(
            false,
            "",
            "speedup-insufficient",
            &detail,
            checks,
            census_at,
        ));
    }
    Ok(decided_plan(
        true, base_str, "selected", &detail, checks, census_at,
    ))
}

pub fn op_reclaim_projections(payload: &Value) -> RpcResult<Value> {
    let ns_str = payload["namespace_dir"].as_str().unwrap_or("");
    let identity = payload["identity"].as_str().unwrap_or("");
    let active = payload["active"].as_str().unwrap_or("");
    let serving_selected = payload["serving_selected"].as_bool().unwrap_or(false);
    let serving_candidate = payload["serving_candidate"].as_str().unwrap_or("");
    let now = payload["now"].as_f64().unwrap_or_else(now_unix_secs);
    let uid = payload
        .get("current_uid")
        .and_then(Value::as_u64)
        .map(|u| u as u32);
    let namespace = Path::new(ns_str);
    let ns_ok = namespace.file_name().and_then(|s| s.to_str()) == Some(PROJECTION_NAMESPACE);

    let mut waiting: Vec<String> = Vec::new();
    let mut outcomes: Vec<Value> = Vec::new();
    let mut retired: Vec<String> = Vec::new();
    let mut seen_pending: HashSet<String> = HashSet::new();
    if let Some(arr) = payload.get("pending").and_then(Value::as_array) {
        for item in arr {
            let Some(text) = item.as_str() else {
                continue;
            };
            if !seen_pending.insert(text.to_owned()) {
                continue;
            }
            let copy = Path::new(text);
            let same_parent = copy.parent() == Some(namespace);
            let same_name = copy.file_name().and_then(|s| s.to_str()) == Some(identity);
            let outcome = if text == active
                || (serving_selected && text == serving_candidate)
                || !ns_ok
                || !same_parent
                || !same_name
                || !owned_directory(copy, uid)
            {
                if fs::symlink_metadata(copy).is_ok() {
                    "refused"
                } else {
                    "absent"
                }
            } else if let Some(moved) = retire_copy_path(copy) {
                retired.push(moved.to_string_lossy().into_owned());
                "retired"
            } else {
                waiting.push(text.to_owned());
                "in-use"
            };
            outcomes.push(json!({"directory": text, "outcome": outcome}));
        }
    }

    let state_reclaim = if !outcomes.is_empty() {
        json!({"pending": waiting, "last": {"at": now, "outcomes": outcomes}})
    } else {
        Value::Null
    };

    let mut orphan_logs: Vec<String> = Vec::new();
    if ns_ok && owned_directory(namespace, uid) {
        let mut names: Vec<String> = Vec::new();
        if let Ok(rd) = fs::read_dir(namespace) {
            for ent in rd.flatten() {
                if let Some(s) = ent.file_name().to_str() {
                    names.push(s.to_owned());
                }
            }
        }
        let marked: BTreeSet<String> = names
            .iter()
            .filter_map(|n| n.strip_suffix(OWNER_MARKER_SUFFIX).map(str::to_owned))
            .collect();
        for name in marked {
            if name == identity || name.len() != 64 || !is_hex(&name) {
                continue;
            }
            let copy = namespace.join(&name);
            let owner = op_read_owner(&json!({"namespaced": copy.to_string_lossy()}))
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned));
            let Some(owner_str) = owner else {
                continue;
            };
            if fs::symlink_metadata(&owner_str).is_ok() {
                continue;
            }
            for other in &names {
                if is_retired_copy_name(other, &name)
                    && owned_directory(&namespace.join(other), uid)
                {
                    let p = namespace.join(other).to_string_lossy().into_owned();
                    outcomes.push(json!({"directory": p, "outcome": "orphan-retired"}));
                    retired.push(p);
                }
            }
            if owned_directory(&copy, uid) {
                if let Some(moved) = retire_copy_path(&copy) {
                    orphan_logs.push(format!(
                        "Retiring the search projection {}: its authority {} no longer exists",
                        copy.display(),
                        owner_str
                    ));
                    let p = moved.to_string_lossy().into_owned();
                    outcomes.push(json!({"directory": p, "outcome": "orphan-retired"}));
                    retired.push(p);
                }
            } else if fs::symlink_metadata(&copy).is_err() {
                forget_owner_marker_path(&copy);
            }
        }
        for name in &names {
            if is_retired_copy_name(name, identity) && owned_directory(&namespace.join(name), uid) {
                retired.push(namespace.join(name).to_string_lossy().into_owned());
            }
        }
    }

    let mut dedup_retired: Vec<String> = Vec::new();
    let mut seen_ret: HashSet<String> = HashSet::new();
    for p in retired {
        if seen_ret.insert(p.clone()) {
            dedup_retired.push(p);
        }
    }

    Ok(json!({
        "retired": dedup_retired,
        "waiting": waiting,
        "has_work": !dedup_retired.is_empty() || !outcomes.is_empty(),
        "state_reclaim": state_reclaim,
        "orphan_logs": orphan_logs,
    }))
}

pub fn op_forget_owner_markers(payload: &Value) -> RpcResult<Value> {
    let ns = Path::new(payload["namespace_dir"].as_str().unwrap_or(""));
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(arr) = payload.get("retired").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str() {
                if let Some(fname) = Path::new(p).file_name().and_then(|s| s.to_str()) {
                    let base = fname.split(RETIRED_MARK).next().unwrap_or("");
                    if !base.is_empty() && seen.insert(base.to_owned()) {
                        forget_owner_marker_path(&ns.join(base));
                    }
                }
            }
        }
    }
    Ok(json!({"ok": true}))
}

fn utc_compact_stamp(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant civil-from-days algorithm (UTC, Gregorian proleptic).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}{m:02}{d:02}T{hour:02}{minute:02}{second:02}")
}

pub fn op_exit_init_journal(payload: &Value) -> RpcResult<Value> {
    let data_dir = Path::new(payload["data_dir"].as_str().unwrap_or(""));
    let authority_name = payload["authority_name"]
        .as_str()
        .unwrap_or("tofudb-authority");
    let reason = payload["reason"].as_str().unwrap_or("capacity");
    let now = payload["now"].as_f64().unwrap_or_else(now_unix_secs);
    let marker = payload.get("marker").and_then(Value::as_object);
    let front = marker
        .and_then(|m| m.get("local_authority"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if front.is_empty() {
        return Ok(Value::Null);
    }
    let shadow = marker
        .and_then(|m| m.get("shadow_directory"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let stamp = utc_compact_stamp(now.floor() as i64);
    Ok(json!({
        "phase": "exporting",
        "reason": reason,
        "startedAt": now,
        "stamp": stamp,
        "target": data_dir.join(format!("{authority_name}.fastpath-exit-{stamp}")).to_string_lossy(),
        "retiredSeed": data_dir.join(format!("{authority_name}.fastpath-seed-{stamp}")).to_string_lossy(),
        "front": front,
        "shadow": shadow,
    }))
}

pub fn op_exit_finish_swap(payload: &Value) -> RpcResult<Value> {
    let data_dir = Path::new(payload["data_dir"].as_str().unwrap_or(""));
    let authority = Path::new(payload["authority"].as_str().unwrap_or(""));
    let target = Path::new(payload["target"].as_str().unwrap_or(""));
    let retired_seed = Path::new(payload["retired_seed"].as_str().unwrap_or(""));
    let marker_name = payload["fastpath_marker"].as_str().unwrap_or("FASTPATH");
    let stamp = payload["stamp"].as_str().unwrap_or("");
    let shadow = payload["shadow"].as_str().unwrap_or("");
    let front = payload["front"].as_str().unwrap_or("");

    let sync_dir = |dir: &Path| -> RpcResult<()> {
        let f = File::open(dir).map_err(|e| RpcError::runtime(e.to_string()))?;
        f.sync_all().map_err(|e| RpcError::runtime(e.to_string()))
    };

    if fs::symlink_metadata(authority).is_ok()
        && fs::symlink_metadata(authority.join(marker_name)).is_ok()
    {
        if fs::symlink_metadata(retired_seed).is_ok() {
            return Err(RpcError::runtime(format!(
                "native fastpath exit cannot retire the seed: {} exists",
                retired_seed.display()
            )));
        }
        fs::rename(authority, retired_seed).map_err(|e| RpcError::runtime(e.to_string()))?;
        sync_dir(data_dir)?;
    }
    if fs::symlink_metadata(target).is_ok() && fs::symlink_metadata(authority).is_err() {
        fs::rename(target, authority).map_err(|e| RpcError::runtime(e.to_string()))?;
        sync_dir(data_dir)?;
    }
    if !authority.is_dir() || fs::symlink_metadata(authority.join(marker_name)).is_ok() {
        return Err(RpcError::runtime(
            "native fastpath exit could not install the exported authority",
        ));
    }

    let mut warnings: Vec<String> = Vec::new();
    if !shadow.is_empty() && fs::symlink_metadata(shadow).is_ok() {
        if let Err(e) = fs::rename(shadow, format!("{shadow}{RETIRED_MARK}{stamp}")) {
            warnings.push(format!(
                "Native fastpath exit could not retire {shadow}: {e}"
            ));
        }
    }
    if !front.is_empty() && fs::symlink_metadata(front).is_ok() {
        if let Err(e) = fs::remove_dir_all(front) {
            warnings.push(format!(
                "Native fastpath exit could not remove {front}: {e}"
            ));
        }
    }
    Ok(json!({"warnings": warnings}))
}
