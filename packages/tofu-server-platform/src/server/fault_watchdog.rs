#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_fault_watchdog.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{
    opt_bool, opt_f64, opt_i64, opt_str, opt_str_or, parse_py_int, py_json_dumps_ascii,
    py_repr_str, req_str, truncate_chars, truncate_utf8_bytes,
};
use serde_json::{json, Map, Value};
use std::path::Path;

pub const FAULT_DUMP_PREFIX: &str = "tofu_faulthandler_";
pub const FAULT_DUMP_SUFFIX: &str = ".log";

pub fn listener_death_decide(
    was_bound: bool,
    bound: Option<bool>,
    misses: i64,
    k: i64,
) -> (bool, i64, bool) {
    let Some(is_bound) = bound else {
        return (was_bound, 0, false);
    };
    if is_bound {
        return (true, 0, false);
    }
    if !was_bound {
        return (false, 0, false);
    }
    let next_misses = misses + 1;
    (true, next_misses, next_misses >= k)
}

pub fn loop_stall_decide(age: f64, threshold: f64, already_dumped: bool) -> (bool, bool) {
    if threshold <= 0.0 {
        return (false, already_dumped);
    }
    if age <= threshold {
        return (false, false);
    }
    if already_dumped {
        return (false, true);
    }
    (true, true)
}

pub fn parse_fault_dump_pid(basename: &str, name_prefix: &str) -> Option<i64> {
    let rest = basename.strip_prefix(name_prefix)?;
    let core = rest.strip_suffix(FAULT_DUMP_SUFFIX)?;
    if core.is_empty() || !core.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    core.parse::<i64>().ok()
}

pub fn format_frame_stack(
    frames: &[Value],
    has_more: bool,
    max_frames: usize,
    max_bytes: usize,
) -> String {
    let mut out = String::new();
    let mut remaining = max_bytes;
    let mut truncated_by_limit = false;
    let mut consumed = 0usize;

    for frame in frames.iter().take(max_frames) {
        let filename = frame.get(0).and_then(Value::as_str).unwrap_or("");
        let lineno = frame.get(1).and_then(Value::as_i64).unwrap_or(0);
        let co_name = frame.get(2).and_then(Value::as_str).unwrap_or("");
        let line = format!(
            "  File {}, line {}, in {}\n",
            py_repr_str(truncate_chars(filename, 4096)),
            lineno,
            truncate_chars(co_name, 512),
        );
        if line.len() > remaining {
            out.push_str(truncate_utf8_bytes(&line, remaining));
            remaining = 0;
            truncated_by_limit = true;
            break;
        }
        out.push_str(&line);
        remaining -= line.len();
        consumed += 1;
    }

    if truncated_by_limit || has_more || consumed < frames.len() {
        let marker = "...<stack truncated>\n";
        out.push_str(truncate_utf8_bytes(marker, remaining));
    }
    out
}

pub fn capture_thread_stacks(
    threads: &[Value],
    max_bytes: usize,
    max_frames: usize,
    priority_thread_id: Option<i64>,
) -> String {
    let mut ordered: Vec<&Value> = threads.iter().collect();
    ordered.sort_by_key(|item| {
        let ident = item.get("ident").and_then(Value::as_i64).unwrap_or(0);
        (Some(ident) != priority_thread_id, ident)
    });

    let mut out = String::new();
    let mut remaining = max_bytes;
    let marker = "...<thread snapshot truncated>\n";
    let reserve = remaining.min(marker.len());
    remaining -= reserve;
    let mut captured = 0usize;

    for item in &ordered {
        let ident = item.get("ident").and_then(Value::as_i64).unwrap_or(0);
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let hex_ident = if ident < 0 {
            format!("-0x{:x}", ident.unsigned_abs())
        } else {
            format!("0x{ident:x}")
        };
        let header = format!("Thread {hex_ident} ({}):\n", truncate_chars(name, 128));
        if header.len() > remaining {
            break;
        }
        out.push_str(&header);
        remaining -= header.len();

        let frames = item
            .get("frames")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        let has_more = item
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let stack = format_frame_stack(frames, has_more, max_frames, remaining);
        remaining = remaining.saturating_sub(stack.len());
        out.push_str(&stack);
        captured += 1;
        if remaining == 0 {
            break;
        }
    }

    if captured < ordered.len() || remaining == 0 {
        out.push_str(truncate_utf8_bytes(marker, remaining + reserve));
    }
    out
}

pub fn extract_loop_top_frame(frames: &[Value], project_root: &str, path_sep: &str) -> String {
    if frames.is_empty() {
        return String::new();
    }
    let root_prefix = format!("{project_root}{path_sep}");
    let mut innermost: Option<String> = None;
    for frame in frames {
        let fname = frame.get(0).and_then(Value::as_str).unwrap_or("");
        let abspath = frame.get(1).and_then(Value::as_str);
        let lineno = frame.get(2).and_then(Value::as_i64).unwrap_or(0);
        let co_name = frame.get(3).and_then(Value::as_str).unwrap_or("");
        let formatted = format!("{fname}:{lineno} in {co_name}");
        if innermost.is_none() {
            innermost = Some(formatted.clone());
        }
        let in_project = abspath.is_some_and(|abs| abs.starts_with(&root_prefix));
        if in_project && !fname.contains("site-packages") {
            return formatted;
        }
    }
    innermost.unwrap_or_default()
}

fn clamp_env_int(raw: Option<&str>, default: i64, minimum: i64, maximum: i64) -> i64 {
    let val = match raw {
        Some(s) if !s.is_empty() => parse_py_int(s).unwrap_or(default),
        _ => default,
    };
    val.clamp(minimum, maximum)
}

pub fn fallback_fault_dump_limits(
    max_bytes_raw: Option<&str>,
    files_raw: Option<&str>,
    total_bytes_raw: Option<&str>,
) -> Value {
    json!({
        "active_bytes": clamp_env_int(max_bytes_raw, 16 * 1024 * 1024, 1024 * 1024, 256 * 1024 * 1024),
        "stale_files": clamp_env_int(files_raw, 8, 1, 64),
        "stale_bytes": clamp_env_int(total_bytes_raw, 64 * 1024 * 1024, 4 * 1024 * 1024, 1024 * 1024 * 1024),
    })
}

pub fn plan_budget_evictions(
    dead_entries: &[Value],
    max_dead_files: i64,
    max_dead_bytes: i64,
) -> Vec<String> {
    let max_files = max_dead_files.max(0) as u64;
    let max_bytes = max_dead_bytes.max(0) as u64;
    let mut items: Vec<(i64, String, String, u64)> = dead_entries
        .iter()
        .filter_map(|item| {
            let mtime_ns = item.get("mtime_ns").and_then(Value::as_i64)?;
            let base = item.get("base").and_then(Value::as_str)?.to_string();
            let path = item.get("path").and_then(Value::as_str)?.to_string();
            let size = item.get("size").and_then(Value::as_u64)?;
            Some((mtime_ns, base, path, size))
        })
        .collect();
    // Sort newest first, matching Python `sorted(dead, reverse=True)` on (mtime_ns, base, path, size).
    items.sort_by(|a, b| b.cmp(a));

    let mut kept_files: u64 = 0;
    let mut kept_bytes: u64 = 0;
    let mut to_unlink: Vec<String> = Vec::new();
    for (_mtime, _base, path, size) in items {
        if kept_files < max_files && kept_bytes.saturating_add(size) <= max_bytes {
            kept_files += 1;
            kept_bytes = kept_bytes.saturating_add(size);
        } else {
            to_unlink.push(path);
        }
    }
    to_unlink
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.fault_watchdog.listener_death_decide" => {
            let was_bound = opt_bool(payload, "was_bound", false);
            let bound = payload.get("bound").and_then(Value::as_bool);
            let misses = opt_i64(payload, "misses").unwrap_or(0);
            let k = opt_i64(payload, "k").unwrap_or(5);
            let (wb, m, lost) = listener_death_decide(was_bound, bound, misses, k);
            Ok(json!([wb, m, lost]))
        }
        "server.fault_watchdog.loop_stall_decide" => {
            let age = opt_f64(payload, "age").unwrap_or(0.0);
            let threshold = opt_f64(payload, "threshold").unwrap_or(0.0);
            let already_dumped = opt_bool(payload, "already_dumped", false);
            let (should_dump, next_latched) = loop_stall_decide(age, threshold, already_dumped);
            Ok(json!([should_dump, next_latched]))
        }
        "server.fault_watchdog.parse_fault_dump_pid" => {
            let basename = req_str(payload, "basename")?;
            let prefix = opt_str_or(payload, "name_prefix", FAULT_DUMP_PREFIX);
            Ok(json!(parse_fault_dump_pid(basename, prefix)))
        }
        "server.fault_watchdog.fallback_fault_dump_limits" => Ok(fallback_fault_dump_limits(
            opt_str(payload, "max_bytes"),
            opt_str(payload, "files"),
            opt_str(payload, "total_bytes"),
        )),
        "server.fault_watchdog.plan_unarmed_sinks" => {
            let pid = opt_i64(payload, "pid")
                .ok_or_else(|| RpcError::value_error("missing or invalid 'pid'"))?;
            let default_log_dir = req_str(payload, "default_log_dir")?;
            let shm_dir = req_str(payload, "shm_dir")?;
            let namespace = req_str(payload, "namespace")?;
            let shm_prefix = format!("{FAULT_DUMP_PREFIX}{namespace}_");
            let durable_name = format!("{FAULT_DUMP_PREFIX}{pid}{FAULT_DUMP_SUFFIX}");
            let shm_name = format!("{shm_prefix}{pid}{FAULT_DUMP_SUFFIX}");
            let durable_path = Path::new(default_log_dir)
                .join(durable_name)
                .to_string_lossy()
                .into_owned();
            let shm_path = Path::new(shm_dir)
                .join(shm_name)
                .to_string_lossy()
                .into_owned();
            Ok(json!({
                "durable_dir": default_log_dir,
                "durable_path": durable_path,
                "shm_path": shm_path,
                "shm_prefix": shm_prefix,
            }))
        }
        "server.fault_watchdog.format_frame_stack" => {
            let frames = payload
                .get("frames")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let has_more = opt_bool(payload, "has_more", false);
            let max_frames = opt_i64(payload, "max_frames").unwrap_or(128).max(0) as usize;
            let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(64 * 1024).max(0) as usize;
            Ok(Value::String(format_frame_stack(
                frames, has_more, max_frames, max_bytes,
            )))
        }
        "server.fault_watchdog.capture_thread_stacks" => {
            let threads = payload
                .get("threads")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(0).max(0) as usize;
            let max_frames = opt_i64(payload, "max_frames").unwrap_or(128).max(0) as usize;
            let priority_thread_id = opt_i64(payload, "priority_thread_id");
            Ok(Value::String(capture_thread_stacks(
                threads,
                max_bytes,
                max_frames,
                priority_thread_id,
            )))
        }
        "server.fault_watchdog.extract_loop_top_frame" => {
            let frames = payload
                .get("frames")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let project_root = opt_str_or(payload, "project_root", "");
            let path_sep = opt_str_or(payload, "path_sep", "/");
            Ok(Value::String(extract_loop_top_frame(
                frames,
                project_root,
                path_sep,
            )))
        }
        "server.fault_watchdog.filter_stale_candidates" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let prefix = opt_str_or(payload, "name_prefix", FAULT_DUMP_PREFIX);
            let keep = opt_str_or(payload, "keep_basename", "");
            let mut candidates = Vec::new();
            for item in entries {
                let base = item.get(0).and_then(Value::as_str).unwrap_or("");
                let path = item.get(1).and_then(Value::as_str).unwrap_or("");
                if !keep.is_empty() && base == keep {
                    continue;
                }
                if let Some(pid) = parse_fault_dump_pid(base, prefix) {
                    candidates.push(json!({"pid": pid, "base": base, "path": path}));
                }
            }
            Ok(Value::Array(candidates))
        }
        "server.fault_watchdog.plan_budget_evictions" => {
            let dead = payload
                .get("dead")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let max_files = opt_i64(payload, "max_dead_files").unwrap_or(8);
            let max_bytes = opt_i64(payload, "max_dead_bytes").unwrap_or(64 * 1024 * 1024);
            Ok(json!(plan_budget_evictions(dead, max_files, max_bytes)))
        }
        "server.fault_watchdog.native_runtime_header" => {
            let mut facts = Map::new();
            facts.insert(
                "python".to_string(),
                payload
                    .get("python")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            facts.insert(
                "executable".to_string(),
                payload
                    .get("executable")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            facts.insert(
                "fatal_thread_scope".to_string(),
                Value::String("faulting-thread-only".to_string()),
            );
            facts.insert(
                "stall_thread_scope".to_string(),
                Value::String("retained-python-frames".to_string()),
            );
            if let Some(rl) = payload.get("core_rlimit_bytes").filter(|v| !v.is_null()) {
                facts.insert("core_rlimit_bytes".to_string(), rl.clone());
            }
            if let Some(cp) = payload.get("core_pattern").filter(|v| !v.is_null()) {
                facts.insert("core_pattern".to_string(), cp.clone());
            }
            if let Some(cf) = payload.get("core_filter").filter(|v| !v.is_null()) {
                facts.insert("core_filter".to_string(), cf.clone());
            }
            let encoded = py_json_dumps_ascii(&Value::Object(facts), false);
            Ok(Value::String(format!(
                "=== native crash provenance {encoded} ===\n"
            )))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown fault_watchdog op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_decide_latches_and_rearms() {
        assert_eq!(loop_stall_decide(999.0, 0.0, false), (false, false));
        assert_eq!(loop_stall_decide(6.0, 5.0, false), (true, true));
        assert_eq!(loop_stall_decide(10.0, 5.0, true), (false, true));
        assert_eq!(loop_stall_decide(1.0, 5.0, true), (false, false));
    }

    #[test]
    fn pid_parse_is_strictly_ascii_decimal() {
        assert_eq!(
            parse_fault_dump_pid("tofu_faulthandler_1234.log", FAULT_DUMP_PREFIX),
            Some(1234)
        );
        assert_eq!(
            parse_fault_dump_pid("tofu_faulthandler_1_234.log", FAULT_DUMP_PREFIX),
            None
        );
        assert_eq!(
            parse_fault_dump_pid("tofu_faulthandler_+12.log", FAULT_DUMP_PREFIX),
            None
        );
    }

    #[test]
    fn snapshot_obeys_byte_budget() {
        let threads = vec![json!({
            "ident": 42,
            "name": "worker",
            "frames": [["/a/b.py", 10, "fn"]],
            "has_more": false,
        })];
        for budget in [0usize, 1, 20, 100, 1000] {
            let s = capture_thread_stacks(&threads, budget, 128, Some(42));
            assert!(s.len() <= budget, "budget={budget}, len={}", s.len());
        }
    }

    #[test]
    fn budget_evictions_keep_newest() {
        let dead = vec![
            json!({"mtime_ns": 1, "base": "a.log", "path": "/tmp/a.log", "size": 16}),
            json!({"mtime_ns": 2, "base": "b.log", "path": "/tmp/b.log", "size": 16}),
        ];
        assert_eq!(
            plan_budget_evictions(&dead, 1, 32),
            vec!["/tmp/a.log".to_string()]
        );
    }
}
