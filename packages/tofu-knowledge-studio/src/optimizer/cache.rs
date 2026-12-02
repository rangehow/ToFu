//! Pure-Rust same-route prompt-cache read-share split collector.
//!
//! Discovers `app.log` and plain rotated siblings (`app.log.YYYY-MM-DD`,
//! `app.log.1`, skipping `.lock`/compressed archives) modified at or after
//! `cutoff_ts`, streams whole files line-by-line (NOT bounded to 4 MiB),
//! parses `[CacheRoundRecord]` JSON payloads, tallies `(dimension, model, group)`
//! over rounds with `call > 1`, and detects divergences rounded to 3 decimals.

use crate::error::{StudioError, StudioResult};
use crate::optimizer::common::{py_str, py_to_i64};
use crate::util::{char_slice, opt_str, py_round};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const RECORD_MARKER: &str = "[CacheRoundRecord]";
const UNRECORDED_GROUP: &str = "(unrecorded)";
const SPLIT_MIN_ROUNDS: i64 = 20;
const SPLIT_DIVERGENCE_RATIO: f64 = 0.5;
const SPLIT_DIMENSIONS: [&str; 3] = ["lane", "tool_surface", "tool_name_bytes"];

fn exact_int_field(rec: &Map<String, Value>, key: &str) -> Option<i64> {
    match rec.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn tool_surface_group(rec: &Map<String, Value>) -> String {
    let Some(tools) = exact_int_field(rec, "tools") else {
        return UNRECORDED_GROUP.to_string();
    };
    for edge in [16, 32, 64] {
        if tools <= edge {
            return if edge == 16 {
                format!("<={edge}")
            } else {
                format!("{}-{edge}", edge / 2 + 1)
            };
        }
    }
    ">64".to_string()
}

fn tool_name_bytes_group(rec: &Map<String, Value>) -> String {
    let Some(name_bytes) = exact_int_field(rec, "wire_tool_name_bytes") else {
        return UNRECORDED_GROUP.to_string();
    };
    let mut low = 0;
    for edge in [128, 256, 512, 1024] {
        if name_bytes <= edge {
            return if low == 0 {
                format!("<={edge}")
            } else {
                format!("{}-{edge}", low + 1)
            };
        }
        low = edge;
    }
    ">1024".to_string()
}

fn dimension_group(dimension: &str, rec: &Map<String, Value>) -> String {
    match dimension {
        "lane" => match rec.get("lane") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Null) | None => UNRECORDED_GROUP.to_string(),
            Some(other) => {
                let s = py_str(other);
                if s.is_empty() {
                    UNRECORDED_GROUP.to_string()
                } else {
                    s
                }
            }
        },
        "tool_surface" => tool_surface_group(rec),
        "tool_name_bytes" => tool_name_bytes_group(rec),
        _ => UNRECORDED_GROUP.to_string(),
    }
}

fn parse_round_record(line: &str) -> Option<(String, Map<String, Value>)> {
    let idx = line.find(RECORD_MARKER)?;
    let rest = line[idx + RECORD_MARKER.len()..].trim();
    let Value::Object(payload) = serde_json::from_str::<Value>(rest).ok()? else {
        return None;
    };
    let stamp = if line.len() >= 19 && line.is_char_boundary(19) {
        let head = &line[..19];
        let bytes = head.as_bytes();
        if bytes.len() == 19
            && bytes[0..4].iter().all(u8::is_ascii_digit)
            && bytes[4] == b'-'
            && bytes[10] == b' '
        {
            head.to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    Some((stamp, payload))
}

fn discover_app_log_files(app_log: &str, cutoff_ts: f64) -> StudioResult<Vec<PathBuf>> {
    if app_log.is_empty() {
        return Ok(Vec::new());
    }
    let target = Path::new(app_log);
    let Some(base_os) = target.file_name() else {
        return Ok(Vec::new());
    };
    let base_name = base_os.to_string_lossy();
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let Ok(read_dir) = fs::read_dir(parent) else {
        return Ok(Vec::new());
    };

    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(suffix) = name_str.strip_prefix(base_name.as_ref()) else {
            continue;
        };
        if !suffix.is_empty() {
            let tail = char_slice(suffix, 1, None).replace('-', "");
            if tail.is_empty() || !tail.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
        }
        let path = entry.path();
        candidates.push((path.to_string_lossy().into_owned(), path));
    }
    candidates.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut out = Vec::new();
    for (_, path) in candidates {
        let meta = fs::metadata(&path).map_err(|e| {
            StudioError::os_error(format!("failed to stat {}: {e}", path.display()))
        })?;
        let modified = meta.modified().map_err(|e| {
            StudioError::os_error(format!("failed to read mtime of {}: {e}", path.display()))
        })?;
        let mtime = match modified.duration_since(UNIX_EPOCH) {
            Ok(dur) => dur.as_secs_f64(),
            Err(err) => -err.duration().as_secs_f64(),
        };
        if mtime >= cutoff_ts {
            out.push(path);
        }
    }
    Ok(out)
}

pub fn op_collect_cache_read_share_divergence(payload: &Value) -> StudioResult<Value> {
    let app_log = opt_str(payload, "app_log").unwrap_or("");
    let cutoff_ts = payload
        .get("cutoff_ts")
        .and_then(Value::as_f64)
        .ok_or_else(|| StudioError::value_error("missing float field 'cutoff_ts'"))?;
    let cutoff_str = opt_str(payload, "cutoff_str")
        .ok_or_else(|| StudioError::value_error("missing string field 'cutoff_str'"))?;
    let min_rounds = payload
        .get("min_rounds")
        .and_then(py_to_i64)
        .unwrap_or(SPLIT_MIN_ROUNDS);
    let divergence_ratio = payload
        .get("divergence_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(SPLIT_DIVERGENCE_RATIO);

    let files = discover_app_log_files(app_log, cutoff_ts)?;
    // (dimension, model, group) -> (rounds, cache_read, cache_write)
    let mut totals: BTreeMap<(&'static str, String, String), (i64, i64, i64)> = BTreeMap::new();

    for path in files {
        let file = File::open(&path).map_err(|e| {
            StudioError::os_error(format!("failed to open {}: {e}", path.display()))
        })?;
        let mut reader = BufReader::new(file);
        let mut raw_buf = Vec::new();
        loop {
            raw_buf.clear();
            let n = reader.read_until(b'\n', &mut raw_buf).map_err(|e| {
                StudioError::os_error(format!("failed to read {}: {e}", path.display()))
            })?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&raw_buf);
            if !line.contains(RECORD_MARKER) {
                continue;
            }
            let Some((stamp, rec)) = parse_round_record(&line) else {
                continue;
            };
            if stamp.is_empty() || stamp.as_str() < cutoff_str {
                continue;
            }
            let (Some(read), Some(write)) = (
                exact_int_field(&rec, "cache_read"),
                exact_int_field(&rec, "cache_write"),
            ) else {
                continue;
            };
            let call = rec.get("call").and_then(py_to_i64).unwrap_or(0);
            if call <= 1 {
                continue;
            }
            let model = match rec.get("model") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                Some(Value::Null) | None => UNRECORDED_GROUP.to_string(),
                Some(other) => {
                    let s = py_str(other);
                    if s.is_empty() {
                        UNRECORDED_GROUP.to_string()
                    } else {
                        s
                    }
                }
            };
            for dimension in SPLIT_DIMENSIONS {
                let group = dimension_group(dimension, &rec);
                let entry = totals
                    .entry((dimension, model.clone(), group))
                    .or_insert((0, 0, 0));
                entry.0 += 1;
                entry.1 += read;
                entry.2 += write;
            }
        }
    }

    let mut found = Vec::new();
    for dimension in SPLIT_DIMENSIONS {
        let mut models = BTreeSet::new();
        for (dim, model, _) in totals.keys() {
            if *dim == dimension {
                models.insert(model.as_str());
            }
        }
        for model in models {
            let mut eligible: Vec<(&str, i64, f64)> = Vec::new();
            for ((dim, m, group), &(rounds, read, write)) in &totals {
                if *dim != dimension || m.as_str() != model {
                    continue;
                }
                if group == UNRECORDED_GROUP || rounds < min_rounds {
                    continue;
                }
                let denom = read + write;
                if denom == 0 {
                    continue;
                }
                eligible.push((group.as_str(), rounds, (read as f64) / (denom as f64)));
            }
            if eligible.len() < 2 {
                continue;
            }
            let cmp_row = |a: &(&str, i64, f64), b: &(&str, i64, f64)| -> Ordering {
                a.2.partial_cmp(&b.2)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.0.cmp(b.0))
            };
            let Some(cold) = eligible.iter().copied().min_by(cmp_row) else {
                continue;
            };
            let Some(warm) = eligible.iter().copied().max_by(cmp_row) else {
                continue;
            };
            if cold.2 < warm.2 * divergence_ratio {
                found.push(json!({
                    "dimension": dimension,
                    "model": model,
                    "cold_group": cold.0,
                    "cold_share": py_round(cold.2, 3),
                    "cold_rounds": cold.1,
                    "warm_group": warm.0,
                    "warm_share": py_round(warm.2, 3),
                    "warm_rounds": warm.1,
                }));
            }
        }
    }

    Ok(Value::Array(found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::SystemTime;

    #[test]
    fn test_collect_cache_divergence_folds_rotated_and_skips_lock() {
        let dir =
            std::env::temp_dir().join(format!("tofu_opt_cache_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let app_log = dir.join("app.log");
        let rotated = dir.join("app.log.2026-10-28");
        let lock_file = dir.join("app.log.lock");

        let recent = "2026-10-29 10:00:00";
        let stale = "2026-10-27 00:00:00";
        let row = |stamp: &str, lane: &str, read: i64, write: i64| {
            format!(
                "{stamp} [INFO] x: [CacheRoundRecord] {{\"call\":5,\"model\":\"claude-opus-5.5\",\"lane\":\"{lane}\",\"cache_read\":{read},\"cache_write\":{write}}}\n"
            )
        };
        {
            let mut f = File::create(&rotated).unwrap();
            for _ in 0..25 {
                f.write_all(row(recent, "conversation", 3_000, 97_000).as_bytes())
                    .unwrap();
            }
            for _ in 0..50 {
                f.write_all(row(stale, "isolated", 0, 100_000).as_bytes())
                    .unwrap();
            }
        }
        {
            let mut f = File::create(&app_log).unwrap();
            for _ in 0..25 {
                f.write_all(row(recent, "isolated", 95_000, 5_000).as_bytes())
                    .unwrap();
            }
        }
        {
            let mut f = File::create(&lock_file).unwrap();
            for _ in 0..99 {
                f.write_all(row(recent, "conversation", 95_000, 5_000).as_bytes())
                    .unwrap();
            }
        }

        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let res = op_collect_cache_read_share_divergence(&json!({
            "app_log": app_log.to_string_lossy(),
            "cutoff_ts": now_ts - 86400.0,
            "cutoff_str": "2026-10-28 12:00:00",
        }))
        .unwrap();
        let _ = fs::remove_dir_all(&dir);

        let lane_splits: Vec<&Value> = res
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["dimension"] == "lane")
            .collect();
        assert_eq!(lane_splits.len(), 1);
        assert_eq!(
            *lane_splits[0],
            json!({
                "dimension": "lane",
                "model": "claude-opus-5.5",
                "cold_group": "conversation",
                "cold_share": 0.03,
                "cold_rounds": 25,
                "warm_group": "isolated",
                "warm_share": 0.95,
                "warm_rounds": 25,
            })
        );
    }
}
