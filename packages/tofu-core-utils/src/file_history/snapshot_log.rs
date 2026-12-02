//! Bounded snapshot-log JSONL reader, tail-index cache, append, lookup, diff,
//! and compaction engine.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::file_history::codec::{
    apply_files_delta, build_reverse_files_delta, compact_json_string, encode_snapshot_record,
    materialize_snapshot_record, MaterializedSnapshot, MIN_DELTA_SAVINGS_BYTES,
    SNAPSHOT_DELTA_ANCHOR_EVERY,
};
use crate::file_history::diff::unified_diff;
use crate::file_history::paths::{
    backup_blob_path, normalize_rel, snapshot_tail_path, snapshots_path, store_dir,
};
use crate::file_history::store_ops::gc_orphan_blobs;

pub const DEFAULT_MAX_SNAPSHOT_RECORD_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_SNAPSHOT_TAIL_BYTES: usize = 8 * 1024 * 1024;
pub const SNAPSHOT_TAIL_READ_CHUNK_BYTES: usize = 64 * 1024;
pub const SNAPSHOT_TAIL_SCHEMA_VERSION: i64 = 1;

enum LineRead {
    Eof,
    Line(Vec<u8>),
    Oversized,
}

#[derive(Debug, Default)]
pub struct LogSummary {
    pub snapshot_count: i64,
    pub latest: Option<Value>,
    pub previous: Option<Value>,
    pub delta_depth: i64,
}

enum PathFilter {
    All,
    Outside,
    Exact(String),
}

/// File identity used to reject stale disposable indexes and caches.
pub fn snapshot_log_fingerprint(base_path: &str) -> Option<Value> {
    let meta = fs::metadata(snapshots_path(base_path)).ok()?;
    Some(metadata_fingerprint(&meta))
}

#[cfg(unix)]
fn metadata_fingerprint(meta: &fs::Metadata) -> Value {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    json!({
        "device": meta.dev(),
        "inode": meta.ino(),
        "size": meta.len(),
        "mtimeNs": mtime_ns,
    })
}

#[cfg(not(unix))]
fn metadata_fingerprint(meta: &fs::Metadata) -> Value {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0i64, |d| d.as_nanos() as i64);
    json!({
        "device": 0u64,
        "inode": 0u64,
        "size": meta.len(),
        "mtimeNs": mtime_ns,
    })
}

fn read_bounded_line(reader: &mut BufReader<File>, max_bytes: usize) -> io::Result<LineRead> {
    let mut out: Vec<u8> = Vec::new();
    let mut oversized = false;
    let hard_buf_limit = max_bytes.saturating_add(2);
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if oversized {
                return Ok(LineRead::Oversized);
            }
            if out.is_empty() {
                return Ok(LineRead::Eof);
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !oversized {
                if out.len().saturating_add(take) > hard_buf_limit {
                    oversized = true;
                    out.clear();
                } else {
                    out.extend_from_slice(&buf[..take]);
                }
            }
            reader.consume(take);
            if oversized {
                return Ok(LineRead::Oversized);
            }
            break;
        }
        let len = buf.len();
        if !oversized {
            if out.len().saturating_add(len) > hard_buf_limit {
                oversized = true;
                out.clear();
            } else {
                out.extend_from_slice(buf);
            }
        }
        reader.consume(len);
    }
    while matches!(out.last(), Some(b'\n' | b'\r')) {
        out.pop();
    }
    if out.len() > max_bytes {
        return Ok(LineRead::Oversized);
    }
    Ok(LineRead::Line(out))
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
        .unwrap_or(bytes.len());
    let end = bytes[start..]
        .iter()
        .rposition(|&b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
        .map_or(start, |idx| start + idx + 1);
    &bytes[start..end]
}

/// Stream materialized snapshots oldest-first in O(1) memory; malformed rows
/// and broken delta chains fail closed while later full anchors recover.
pub fn visit_materialized_snapshots<F>(base_path: &str, max_record_bytes: usize, mut on_entry: F)
where
    F: FnMut(MaterializedSnapshot) -> bool,
{
    let path = snapshots_path(base_path);
    let Ok(file) = File::open(&path) else {
        return;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut base_id: Option<String> = None;
    let mut base_files: Option<Map<String, Value>> = None;
    let mut delta_depth: i64 = 0;

    loop {
        match read_bounded_line(&mut reader, max_record_bytes) {
            Ok(LineRead::Eof) | Err(_) => break,
            Ok(LineRead::Oversized) => continue,
            Ok(LineRead::Line(raw)) => {
                let trimmed = trim_ascii_whitespace(&raw);
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(stored) = serde_json::from_slice::<Value>(trimmed) else {
                    continue;
                };
                if !stored.is_object() {
                    continue;
                }
                let Some(decoded) = materialize_snapshot_record(
                    &stored,
                    base_id.as_deref(),
                    base_files.as_ref(),
                    delta_depth,
                ) else {
                    continue;
                };
                base_id = Some(decoded.snapshot_id.clone());
                base_files = Some(decoded.files.clone());
                delta_depth = decoded.delta_depth;
                if !on_entry(decoded) {
                    break;
                }
            }
        }
    }
}

pub fn read_materialized_snapshots(base_path: &str, max_record_bytes: usize) -> Vec<Value> {
    let mut out = Vec::new();
    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        out.push(json!({
            "snapshot": m.record,
            "deltaDepth": m.delta_depth,
        }));
        true
    });
    out
}

pub fn scan_snapshot_log_summary(base_path: &str, max_record_bytes: usize) -> LogSummary {
    let mut summary = LogSummary::default();
    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        summary.previous = summary.latest.take();
        summary.latest = Some(m.record);
        summary.delta_depth = m.delta_depth;
        summary.snapshot_count += 1;
        true
    });
    summary
}

fn visit_snapshot_lines_newest_first<F>(base_path: &str, max_record_bytes: usize, mut on_line: F)
where
    F: FnMut(&[u8]) -> bool,
{
    let path = snapshots_path(base_path);
    let Ok(mut file) = File::open(&path) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    let size = meta.len();
    if size == 0 {
        return;
    }
    let mut position = size;
    let mut partial: Vec<u8> = Vec::new();
    let mut discarding_oversized = false;

    while position > 0 {
        let chunk_size = (SNAPSHOT_TAIL_READ_CHUNK_BYTES as u64).min(position) as usize;
        position -= chunk_size as u64;
        if file.seek(SeekFrom::Start(position)).is_err() {
            return;
        }
        let mut chunk = vec![0u8; chunk_size];
        if file.read_exact(&mut chunk).is_err() {
            return;
        }
        if discarding_oversized {
            if let Some(sep) = chunk.iter().rposition(|&b| b == b'\n') {
                chunk.truncate(sep);
                discarding_oversized = false;
            } else {
                continue;
            }
        }
        let mut data = chunk;
        data.extend_from_slice(&partial);
        while let Some(sep) = data.iter().rposition(|&b| b == b'\n') {
            let mut raw = &data[sep + 1..];
            while raw.ends_with(b"\r") {
                raw = &raw[..raw.len() - 1];
            }
            if !raw.is_empty() && raw.len() <= max_record_bytes && !on_line(raw) {
                return;
            }
            data.truncate(sep);
        }
        partial = data;
        if partial.len() > max_record_bytes {
            partial.clear();
            discarding_oversized = true;
        }
    }
    if !discarding_oversized {
        let mut raw = partial.as_slice();
        while raw.ends_with(b"\r") {
            raw = &raw[..raw.len() - 1];
        }
        if !raw.is_empty() && raw.len() <= max_record_bytes {
            let _ = on_line(raw);
        }
    }
}

fn read_last_stored_snapshot(base_path: &str, max_record_bytes: usize) -> Option<Value> {
    let mut found = None;
    visit_snapshot_lines_newest_first(base_path, max_record_bytes, |raw| {
        if let Ok(candidate) = serde_json::from_slice::<Value>(raw) {
            if candidate.is_object() {
                found = Some(candidate);
                return false;
            }
        }
        true
    });
    found
}

fn read_final_stored_snapshot(base_path: &str, max_record_bytes: usize) -> Option<Value> {
    let mut found = None;
    visit_snapshot_lines_newest_first(base_path, max_record_bytes, |raw| {
        if let Ok(candidate) = serde_json::from_slice::<Value>(raw) {
            if candidate.is_object() {
                found = Some(candidate);
            }
        }
        // Inspect ONLY the actual final non-empty row, never skipping a torn suffix.
        false
    });
    found
}

pub fn count_nonempty_snapshot_lines(base_path: &str) -> i64 {
    let Ok(mut file) = File::open(snapshots_path(base_path)) else {
        return 0;
    };
    let mut buf = vec![0u8; 1024 * 1024];
    let mut count: i64 = 0;
    let mut pending_nonspace = false;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' {
                        if pending_nonspace {
                            count += 1;
                            pending_nonspace = false;
                        }
                    } else if !matches!(b, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
                        pending_nonspace = true;
                    }
                }
            }
            Err(_) => return 0,
        }
    }
    if pending_nonspace {
        count += 1;
    }
    count
}

fn load_snapshot_tail_index(base_path: &str, max_tail_bytes: usize) -> Option<Map<String, Value>> {
    let path = snapshot_tail_path(base_path);
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > max_tail_bytes as u64 {
        return None;
    }
    let mut file = File::open(&path).ok()?;
    let mut buf = Vec::new();
    let limit = (max_tail_bytes as u64).saturating_add(1);
    std::io::Read::by_ref(&mut file)
        .take(limit)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_tail_bytes {
        return None;
    }
    let Value::Object(payload) = serde_json::from_slice::<Value>(&buf).ok()? else {
        return None;
    };
    if payload.get("schemaVersion").and_then(Value::as_i64) != Some(SNAPSHOT_TAIL_SCHEMA_VERSION) {
        return None;
    }
    let current_fp = snapshot_log_fingerprint(base_path)?;
    if payload.get("logFingerprint") != Some(&current_fp) {
        return None;
    }
    let latest = payload.get("latest").and_then(Value::as_object)?;
    latest.get("files").and_then(Value::as_object)?;
    latest
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let count = payload.get("snapshotCount").and_then(Value::as_i64)?;
    if count <= 0 {
        return None;
    }
    let depth = payload.get("deltaDepth").and_then(Value::as_i64)?;
    if !(0..SNAPSHOT_DELTA_ANCHOR_EVERY).contains(&depth) {
        return None;
    }
    Some(payload)
}

fn tail_previous_files(tail: &Map<String, Value>) -> Option<Map<String, Value>> {
    let latest_files = tail
        .get("latest")
        .and_then(Value::as_object)?
        .get("files")
        .and_then(Value::as_object)?;
    let delta = tail.get("previousFilesDelta")?;
    apply_files_delta(latest_files, delta)
}

pub fn build_tail_index_payload(
    base_path: &str,
    snapshot_count: i64,
    latest: Option<&Value>,
    previous: Option<&Value>,
    delta_depth: i64,
    max_tail_bytes: usize,
) -> Option<Value> {
    let path = snapshot_tail_path(base_path);
    let fingerprint = snapshot_log_fingerprint(base_path);
    let (Some(latest_val), Some(fp)) = (latest, fingerprint) else {
        let _ = fs::remove_file(&path);
        return None;
    };
    if snapshot_count <= 0 {
        let _ = fs::remove_file(&path);
        return None;
    }
    let latest_obj = latest_val.as_object()?;
    let latest_files = latest_obj.get("files").and_then(Value::as_object)?;
    let prev_obj = previous.and_then(Value::as_object);
    let prev_files = prev_obj
        .and_then(|p| p.get("files"))
        .and_then(Value::as_object);
    let prev_id = prev_obj
        .and_then(|p| p.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    let prev_delta = build_reverse_files_delta(prev_files, latest_files).unwrap_or(Value::Null);

    let payload = json!({
        "schemaVersion": SNAPSHOT_TAIL_SCHEMA_VERSION,
        "logFingerprint": fp,
        "snapshotCount": snapshot_count,
        "deltaDepth": delta_depth,
        "latest": latest_val,
        "previousId": prev_id,
        "previousFilesDelta": prev_delta,
    });
    let Ok(encoded) = compact_json_string(&payload) else {
        return None;
    };
    if encoded.len() > max_tail_bytes {
        let _ = fs::remove_file(&path);
        return None;
    }
    Some(payload)
}

fn load_append_state(
    base_path: &str,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> LogSummary {
    if let Some(tail) = load_snapshot_tail_index(base_path, max_tail_bytes) {
        return LogSummary {
            snapshot_count: tail
                .get("snapshotCount")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            latest: tail.get("latest").cloned(),
            previous: None,
            delta_depth: tail.get("deltaDepth").and_then(Value::as_i64).unwrap_or(0),
        };
    }
    if let Some(stored) = read_final_stored_snapshot(base_path, max_record_bytes) {
        if stored
            .as_object()
            .and_then(|o| o.get("files"))
            .and_then(Value::as_object)
            .is_some()
        {
            if let Some(decoded) = materialize_snapshot_record(&stored, None, None, 0) {
                return LogSummary {
                    snapshot_count: count_nonempty_snapshot_lines(base_path),
                    latest: Some(decoded.record),
                    previous: None,
                    delta_depth: decoded.delta_depth,
                };
            }
        }
    }
    scan_snapshot_log_summary(base_path, max_record_bytes)
}

/// Durably append one snapshot to `snapshots.jsonl` and build its tail cache
/// payload (leaving atomic tail cache publication to the Python store seam).
pub fn append_snapshot_record(
    base_path: &str,
    record: &Value,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> CoreUtilsResult<Value> {
    let path = snapshots_path(base_path);
    let old_fingerprint = snapshot_log_fingerprint(base_path);
    let state = load_append_state(base_path, max_record_bytes, max_tail_bytes);
    let (stored, delta_depth) = encode_snapshot_record(
        record,
        state.latest.as_ref(),
        state.delta_depth,
        SNAPSHOT_DELTA_ANCHOR_EVERY,
        MIN_DELTA_SAVINGS_BYTES,
    )?;
    let line = compact_json_string(&stored)?;
    if line.len() > max_record_bytes {
        return Err(CoreUtilsError::value_error(format!(
            "FileHistory snapshot record exceeds {max_record_bytes} bytes"
        )));
    }

    let mut needs_separator = false;
    if let Ok(mut reader) = File::open(&path) {
        if let Ok(meta) = reader.metadata() {
            if meta.len() > 0 && reader.seek(SeekFrom::End(-1)).is_ok() {
                let mut last = [0u8; 1];
                if reader.read_exact(&mut last).is_ok() {
                    needs_separator = last[0] != b'\n';
                }
            }
        }
    }

    let mut handle = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| CoreUtilsError::os_error(format!("open snapshots.jsonl failed: {e}")))?;
    if needs_separator {
        handle
            .write_all(b"\n")
            .map_err(|e| CoreUtilsError::os_error(format!("write separator failed: {e}")))?;
    }
    handle
        .write_all(line.as_bytes())
        .map_err(|e| CoreUtilsError::os_error(format!("write snapshot line failed: {e}")))?;
    handle
        .write_all(b"\n")
        .map_err(|e| CoreUtilsError::os_error(format!("write newline failed: {e}")))?;
    handle
        .flush()
        .map_err(|e| CoreUtilsError::os_error(format!("flush snapshots.jsonl failed: {e}")))?;
    handle
        .sync_all()
        .map_err(|e| CoreUtilsError::os_error(format!("fsync snapshots.jsonl failed: {e}")))?;

    let snapshot_count = state.snapshot_count + 1;
    let new_fingerprint = snapshot_log_fingerprint(base_path);
    let tail_payload = build_tail_index_payload(
        base_path,
        snapshot_count,
        Some(record),
        state.latest.as_ref(),
        delta_depth,
        max_tail_bytes,
    );

    Ok(json!({
        "snapshotCount": snapshot_count,
        "oldFingerprint": old_fingerprint,
        "newFingerprint": new_fingerprint,
        "tailPayload": tail_payload,
    }))
}

pub fn latest_snapshot_id(
    base_path: &str,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> Option<String> {
    if let Some(tail) = load_snapshot_tail_index(base_path, max_tail_bytes) {
        return tail
            .get("latest")
            .and_then(Value::as_object)
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(stored) = read_last_stored_snapshot(base_path, max_record_bytes) {
        if let Some(obj) = stored.as_object() {
            if obj.get("files").and_then(Value::as_object).is_some() {
                if let Some(id) = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Some(id.to_owned());
                }
            }
        }
    }
    let summary = scan_snapshot_log_summary(base_path, max_record_bytes);
    summary
        .latest
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub fn find_latest_by_metadata(
    base_path: &str,
    task_id: Option<&str>,
    conv_id: Option<&str>,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> Option<String> {
    let task_filter = task_id.filter(|s| !s.is_empty());
    let conv_filter = conv_id.filter(|s| !s.is_empty());
    if task_filter.is_none() && conv_filter.is_none() {
        return None;
    }
    let matches = |obj: &Map<String, Value>| -> bool {
        if let Some(tid) = task_filter {
            obj.get("taskId").and_then(Value::as_str) == Some(tid)
        } else if let Some(cid) = conv_filter {
            obj.get("convId").and_then(Value::as_str) == Some(cid)
        } else {
            false
        }
    };
    if let Some(tail) = load_snapshot_tail_index(base_path, max_tail_bytes) {
        if let Some(latest_obj) = tail.get("latest").and_then(Value::as_object) {
            if matches(latest_obj) {
                return latest_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    }
    let mut found: Option<String> = None;
    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        if let Some(obj) = m.record.as_object() {
            if matches(obj) && !m.snapshot_id.is_empty() {
                found = Some(m.snapshot_id);
            }
        }
        true
    });
    found
}

pub fn get_snapshot_file_maps(
    base_path: &str,
    from_id: Option<&str>,
    to_id: &str,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> Option<(Map<String, Value>, Map<String, Value>)> {
    if to_id.is_empty() {
        return None;
    }
    let from_nonempty = from_id.filter(|s| !s.is_empty());

    if let Some(tail) = load_snapshot_tail_index(base_path, max_tail_bytes) {
        if let Some(latest_obj) = tail.get("latest").and_then(Value::as_object) {
            let latest_id = latest_obj.get("id").and_then(Value::as_str);
            let latest_files = latest_obj.get("files").and_then(Value::as_object);
            if latest_id == Some(to_id) {
                if let Some(lf) = latest_files {
                    match from_nonempty {
                        None => return Some((Map::new(), lf.clone())),
                        Some(fid) if Some(fid) == latest_id => {
                            return Some((lf.clone(), lf.clone()));
                        }
                        Some(fid)
                            if tail.get("previousId").and_then(Value::as_str) == Some(fid) =>
                        {
                            if let Some(prev_files) = tail_previous_files(&tail) {
                                return Some((prev_files, lf.clone()));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let mut found_from: Option<Map<String, Value>> = if from_nonempty.is_none() {
        Some(Map::new())
    } else {
        None
    };
    let mut found_to: Option<Map<String, Value>> = None;

    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        if from_nonempty == Some(m.snapshot_id.as_str()) {
            found_from = Some(m.files.clone());
        }
        if m.snapshot_id == to_id {
            found_to = Some(m.files);
        }
        !(found_from.is_some() && found_to.is_some())
    });

    found_to.map(|to| (found_from.unwrap_or_default(), to))
}

pub fn find_snapshot(
    base_path: &str,
    snapshot_id: &str,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> Option<Value> {
    if snapshot_id.is_empty() {
        return None;
    }
    if let Some(tail) = load_snapshot_tail_index(base_path, max_tail_bytes) {
        if let Some(latest) = tail.get("latest") {
            if latest
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                == Some(snapshot_id)
            {
                return Some(latest.clone());
            }
        }
    }
    let mut found = None;
    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        if m.snapshot_id == snapshot_id {
            found = Some(m.record);
            return false;
        }
        true
    });
    found
}

pub fn find_snapshot_with_previous(
    base_path: &str,
    snapshot_id: &str,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> (Option<Value>, Option<Value>) {
    if snapshot_id.is_empty() {
        return (None, None);
    }
    if let Some(tail) = load_snapshot_tail_index(base_path, max_tail_bytes) {
        if let Some(latest) = tail.get("latest") {
            if latest
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                == Some(snapshot_id)
            {
                let previous = match (
                    tail.get("previousId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty()),
                    tail_previous_files(&tail),
                ) {
                    (Some(prev_id), Some(prev_files)) => Some(json!({
                        "id": prev_id,
                        "files": Value::Object(prev_files),
                    })),
                    _ => None,
                };
                return (Some(latest.clone()), previous);
            }
        }
    }
    let mut previous: Option<Value> = None;
    let mut found: Option<(Value, Option<Value>)> = None;
    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        if m.snapshot_id == snapshot_id {
            found = Some((m.record, previous.take()));
            return false;
        }
        previous = Some(m.record);
        true
    });
    match found {
        Some((target, prev)) => (Some(target), prev),
        None => (None, None),
    }
}

pub fn list_history(
    base_path: &str,
    path_filter: Option<&str>,
    limit: i64,
    max_record_bytes: usize,
) -> Vec<Value> {
    let filter = match path_filter.filter(|s| !s.is_empty()) {
        None => PathFilter::All,
        Some(p) => match normalize_rel(base_path, p) {
            Some(norm) => PathFilter::Exact(norm),
            None => PathFilter::Outside,
        },
    };
    let bounded_limit = limit.max(1) as usize;
    let mut recent: VecDeque<Value> = VecDeque::with_capacity(bounded_limit.min(1024));

    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        match &filter {
            PathFilter::All => {}
            PathFilter::Outside => return true,
            PathFilter::Exact(norm) => {
                if !m.files.contains_key(norm) {
                    return true;
                }
            }
        }
        let obj = m.record.as_object();
        let short_id: String = m.snapshot_id.chars().take(8).collect();
        let tools = obj
            .and_then(|o| o.get("tools"))
            .filter(|&v| json_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let files_changed: Vec<Value> = m.files.keys().map(|k| Value::String(k.clone())).collect();
        let external = obj.and_then(|o| o.get("external")).is_some_and(json_truthy);
        let summary = json!({
            "id": m.snapshot_id,
            "shortId": short_id,
            "taskId": obj.and_then(|o| o.get("taskId")).cloned().unwrap_or(Value::Null),
            "convId": obj.and_then(|o| o.get("convId")).cloned().unwrap_or(Value::Null),
            "tools": tools,
            "summary": obj.and_then(|o| o.get("summary")).cloned().unwrap_or(Value::Null),
            "when": obj.and_then(|o| o.get("when")).cloned().unwrap_or(Value::Null),
            "filesChanged": files_changed,
            "external": external,
            "redoOf": obj.and_then(|o| o.get("redoOf")).cloned().unwrap_or(Value::Null),
        });
        if recent.len() == bounded_limit {
            recent.pop_front();
        }
        recent.push_back(summary);
        true
    });

    recent.into_iter().rev().collect()
}

fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn version_is_absent(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null)) || v.and_then(Value::as_i64) == Some(0)
}

pub fn diff_name_status(
    base_path: &str,
    from_id: Option<&str>,
    to_id: &str,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> Vec<Value> {
    let Some((from_files, to_files)) =
        get_snapshot_file_maps(base_path, from_id, to_id, max_record_bytes, max_tail_bytes)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (rel, v) in &to_files {
        let prev = from_files.get(rel);
        if v.as_i64() == Some(0) {
            if !version_is_absent(prev) {
                out.push(json!({"path": rel, "action": "deleted"}));
            }
            continue;
        }
        if version_is_absent(prev) {
            out.push(json!({"path": rel, "action": "created"}));
        } else if prev != Some(v) {
            out.push(json!({"path": rel, "action": "modified"}));
        }
    }
    for (rel, v_prev) in &from_files {
        if !to_files.contains_key(rel) && !version_is_absent(Some(v_prev)) {
            out.push(json!({"path": rel, "action": "deleted"}));
        }
    }
    out
}

pub fn diff_text(
    base_path: &str,
    from_id: Option<&str>,
    to_id: &str,
    path_filter: Option<&str>,
    max_chars: usize,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> String {
    if to_id.is_empty() {
        return String::new();
    }
    let to_snap = find_snapshot(base_path, to_id, max_record_bytes, max_tail_bytes);
    let from_snap = from_id
        .filter(|s| !s.is_empty())
        .and_then(|id| find_snapshot(base_path, id, max_record_bytes, max_tail_bytes));
    let has_path = path_filter.is_some_and(|p| !p.is_empty());
    if to_snap.is_none() && !has_path {
        return String::new();
    }

    let rels: Vec<String> = if let Some(p) = path_filter.filter(|s| !s.is_empty()) {
        normalize_rel(base_path, p)
            .filter(|r| !r.is_empty())
            .into_iter()
            .collect()
    } else {
        to_snap
            .as_ref()
            .and_then(|s| s.get("files"))
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    };

    let from_files = from_snap
        .as_ref()
        .and_then(|s| s.get("files"))
        .and_then(Value::as_object);
    let to_files = to_snap
        .as_ref()
        .and_then(|s| s.get("files"))
        .and_then(Value::as_object);

    let mut pieces: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;

    for rel in rels {
        let v_from = from_files
            .and_then(|m| m.get(&rel))
            .and_then(Value::as_i64)
            .filter(|&v| v != 0);
        let v_to = to_files
            .and_then(|m| m.get(&rel))
            .and_then(Value::as_i64)
            .filter(|&v| v != 0);
        let a_bytes = v_from
            .and_then(|v| fs::read(backup_blob_path(base_path, &rel, v)).ok())
            .unwrap_or_default();
        let b_bytes = v_to
            .and_then(|v| fs::read(backup_blob_path(base_path, &rel, v)).ok())
            .unwrap_or_default();
        let a_text = String::from_utf8_lossy(&a_bytes);
        let b_text = String::from_utf8_lossy(&b_bytes);
        if let Some(diff) = unified_diff(&a_text, &b_text, &format!("a/{rel}"), &format!("b/{rel}"))
        {
            total_chars += diff.chars().count();
            pieces.push(diff);
        }
        if total_chars > max_chars {
            pieces.push(format!("\n… [truncated at {max_chars} chars] …\n"));
            break;
        }
    }

    let joined = pieces.concat();
    joined.chars().take(max_chars).collect()
}

/// Fold materialized snapshot records into pinned versions for `rel_path` plus
/// a bounded project-wide reference map.
pub fn collect_snapshot_refs(snapshots: &[Value], rel_path: &str, max_pairs: usize) -> Value {
    let mut references: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let mut target_versions: BTreeSet<i64> = BTreeSet::new();
    let mut cacheable = true;
    let mut pair_count: usize = 0;

    for snap in snapshots {
        let Some(files) = snap.get("files").and_then(Value::as_object) else {
            continue;
        };
        for (path, version) in files {
            let Some(v) = version.as_i64().filter(|&v| v > 0) else {
                continue;
            };
            if path == rel_path {
                target_versions.insert(v);
            }
            if !cacheable {
                continue;
            }
            let entry = references.entry(path.clone()).or_default();
            if entry.insert(v) {
                pair_count += 1;
                if pair_count > max_pairs {
                    references.clear();
                    cacheable = false;
                }
            }
        }
    }

    let refs_json: Map<String, Value> = references
        .into_iter()
        .map(|(k, vs)| (k, Value::Array(vs.into_iter().map(Value::from).collect())))
        .collect();
    let target_json: Vec<Value> = target_versions.into_iter().map(Value::from).collect();

    json!({
        "targetVersions": target_json,
        "cacheable": cacheable,
        "references": Value::Object(refs_json),
    })
}

/// Phase 1 of compaction: decide noop/refused/rewrite and write+fsync a
/// v2-reencoded temp snapshot log for the caller to atomically `os.replace`.
pub fn compact_prepare(
    base_path: &str,
    max_snapshots: i64,
    rewrite_bytes: u64,
    max_record_bytes: usize,
    max_tail_bytes: usize,
) -> Value {
    let empty_result = json!({
        "snapshots_before": 0,
        "snapshots_after": 0,
        "blobs_removed": 0,
        "bytes_before": 0,
        "bytes_after": 0,
    });
    let path = snapshots_path(base_path);
    let Ok(meta) = fs::metadata(&path) else {
        return json!({
            "action": "missing",
            "result": empty_result,
        });
    };
    let bytes_before = meta.len();
    let summary = scan_snapshot_log_summary(base_path, max_record_bytes);
    let snapshot_count = summary.snapshot_count;
    let raw_record_count = count_nonempty_snapshot_lines(base_path);

    let needs_rewrite = snapshot_count > max_snapshots || bytes_before > rewrite_bytes;
    if !needs_rewrite {
        let tail_payload = build_tail_index_payload(
            base_path,
            snapshot_count,
            summary.latest.as_ref(),
            summary.previous.as_ref(),
            summary.delta_depth,
            max_tail_bytes,
        );
        return json!({
            "action": "noop",
            "tailPayload": tail_payload,
            "result": {
                "snapshots_before": snapshot_count,
                "snapshots_after": snapshot_count,
                "blobs_removed": 0,
                "bytes_before": bytes_before,
                "bytes_after": bytes_before,
            },
        });
    }

    if raw_record_count != snapshot_count {
        return json!({
            "action": "refused",
            "rawRecordCount": raw_record_count,
            "snapshotCount": snapshot_count,
            "result": {
                "snapshots_before": snapshot_count,
                "snapshots_after": snapshot_count,
                "blobs_removed": 0,
                "bytes_before": bytes_before,
                "bytes_after": bytes_before,
            },
        });
    }

    let keep_count = snapshot_count.min(max_snapshots.max(0));
    let skip_count = snapshot_count - keep_count;
    let directory = store_dir(base_path);
    if let Err(err) = fs::create_dir_all(&directory) {
        return json!({
            "action": "failed",
            "error": err.to_string(),
            "result": {
                "snapshots_before": snapshot_count,
                "snapshots_after": snapshot_count,
                "blobs_removed": 0,
                "bytes_before": bytes_before,
                "bytes_after": 0,
            },
        });
    }

    let tmp_path = directory.join(format!(".fh-snap-{}.tmp", Uuid::new_v4().simple()));
    match write_compacted_temp(base_path, &tmp_path, skip_count, max_record_bytes) {
        Ok(staged) => {
            let refs_json: Map<String, Value> = staged
                .references
                .into_iter()
                .map(|(k, vs)| (k, Value::Array(vs.into_iter().map(Value::from).collect())))
                .collect();
            json!({
                "action": "replace",
                "tempPath": tmp_path.to_string_lossy(),
                "written": staged.written,
                "latest": staged.latest,
                "previous": staged.penultimate,
                "deltaDepth": staged.delta_depth,
                "references": Value::Object(refs_json),
                "result": {
                    "snapshots_before": snapshot_count,
                    "snapshots_after": snapshot_count,
                    "blobs_removed": 0,
                    "bytes_before": bytes_before,
                    "bytes_after": 0,
                },
            })
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            json!({
                "action": "failed",
                "error": err,
                "result": {
                    "snapshots_before": snapshot_count,
                    "snapshots_after": snapshot_count,
                    "blobs_removed": 0,
                    "bytes_before": bytes_before,
                    "bytes_after": 0,
                },
            })
        }
    }
}

struct CompactStaged {
    written: i64,
    latest: Option<Value>,
    penultimate: Option<Value>,
    delta_depth: i64,
    references: BTreeMap<String, BTreeSet<i64>>,
}

fn write_compacted_temp(
    base_path: &str,
    tmp_path: &Path,
    skip_count: i64,
    max_record_bytes: usize,
) -> Result<CompactStaged, String> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp_path)
        .map_err(|e| e.to_string())?;
    let mut writer = BufWriter::new(file);
    let mut references: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let mut penultimate: Option<Value> = None;
    let mut latest: Option<Value> = None;
    let mut delta_depth: i64 = 0;
    let mut written: i64 = 0;
    let mut index: i64 = 0;
    let mut stream_err: Option<String> = None;

    visit_materialized_snapshots(base_path, max_record_bytes, |m| {
        let cur_idx = index;
        index += 1;
        if cur_idx < skip_count {
            return true;
        }
        let encoded = encode_snapshot_record(
            &m.record,
            latest.as_ref(),
            delta_depth,
            SNAPSHOT_DELTA_ANCHOR_EVERY,
            MIN_DELTA_SAVINGS_BYTES,
        );
        let (stored, next_depth) = match encoded {
            Ok(pair) => pair,
            Err(e) => {
                stream_err = Some(e.message);
                return false;
            }
        };
        let line = match compact_json_string(&stored) {
            Ok(s) => s,
            Err(e) => {
                stream_err = Some(e.message);
                return false;
            }
        };
        if line.len() > max_record_bytes {
            stream_err = Some("materialized snapshot exceeds JSONL record cap".to_owned());
            return false;
        }
        if let Err(e) = writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
        {
            stream_err = Some(e.to_string());
            return false;
        }
        for (rel_path, version) in &m.files {
            if let Some(v) = version.as_i64().filter(|&v| v > 0) {
                references.entry(rel_path.clone()).or_default().insert(v);
            }
        }
        delta_depth = next_depth;
        penultimate = latest.take();
        latest = Some(m.record);
        written += 1;
        true
    });

    if let Some(err) = stream_err {
        return Err(err);
    }
    writer.flush().map_err(|e| e.to_string())?;
    let file = writer.into_inner().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;

    Ok(CompactStaged {
        written,
        latest,
        penultimate,
        delta_depth,
        references,
    })
}

/// Phase 2 of compaction (after atomic `os.replace`): compute post-replace
/// fingerprint & tail cache payload and reclaim orphan backup blobs.
#[allow(clippy::too_many_arguments)]
pub fn compact_finalize(
    base_path: &str,
    written: i64,
    latest: Option<&Value>,
    previous: Option<&Value>,
    delta_depth: i64,
    references_val: Option<&Map<String, Value>>,
    tracked: &Map<String, Value>,
    max_tail_bytes: usize,
) -> Value {
    let bytes_after = fs::metadata(snapshots_path(base_path))
        .map(|m| m.len())
        .unwrap_or(0);
    let tail_payload = build_tail_index_payload(
        base_path,
        written,
        latest,
        previous,
        delta_depth,
        max_tail_bytes,
    );
    let fingerprint = snapshot_log_fingerprint(base_path);

    let mut references: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    if let Some(refs_obj) = references_val {
        for (rel, arr) in refs_obj {
            if let Some(items) = arr.as_array() {
                let set: BTreeSet<i64> = items
                    .iter()
                    .filter_map(Value::as_i64)
                    .filter(|&v| v > 0)
                    .collect();
                if !set.is_empty() {
                    references.insert(rel.clone(), set);
                }
            }
        }
    }
    let blobs_removed = gc_orphan_blobs(base_path, &references, tracked);

    json!({
        "bytesAfter": bytes_after,
        "tailPayload": tail_payload,
        "fingerprint": fingerprint,
        "blobsRemoved": blobs_removed,
    })
}
