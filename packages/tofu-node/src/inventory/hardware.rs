//! Observational hardware discovery for `tofu-node`.
//!
//! Reads CPU cores, physical memory, GPU accelerators, disk capacity and
//! lightweight dynamic load using standard local OS interfaces only.
//! Observational facts NEVER cap, queue, refuse or shrink local admission
//! (docs/RESOURCE_CONTROL.md, "Hardware never limits work").

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Command;

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn gib(bytes: u64) -> f64 {
    round1(bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Static compute inventory (`ComputeFacts` in `node_manifest_v1.schema.json`).
pub fn compute_facts() -> Value {
    let mut obj = serde_json::Map::new();
    if let Ok(cores) = std::thread::available_parallelism() {
        obj.insert("cpu_cores".into(), json!(cores.get()));
    }
    if let Some((total_bytes, _avail_bytes)) = memory_bytes() {
        obj.insert("memory_gib".into(), json!(gib(total_bytes)));
    }
    let accelerators = detect_accelerators();
    if !accelerators.is_empty() {
        obj.insert("accelerators".into(), Value::Array(accelerators));
    }
    Value::Object(obj)
}

/// Root disk capacity `(total_gib, free_gib)` when available.
pub fn disk_gib() -> (Option<f64>, Option<f64>) {
    match disk_bytes() {
        Some((total, free)) => (Some(gib(total)), Some(gib(free))),
        None => (None, None),
    }
}

/// Lightweight heartbeat telemetry (`DynamicState` in `node_manifest_v1.schema.json`).
pub fn dynamic_state(active_tasks: usize, observed_at: f64) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("observed_at".into(), json!(observed_at));
    obj.insert("active_tasks".into(), json!(active_tasks));
    if let Some(load) = load_avg_1m() {
        obj.insert("cpu_load_1m".into(), json!(round1(load)));
    }
    if let Some((_total, avail)) = memory_bytes() {
        obj.insert("memory_available_gib".into(), json!(gib(avail)));
    }
    Value::Object(obj)
}

#[cfg(target_os = "linux")]
fn memory_bytes() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let read_kb = |key: &str| -> Option<u64> {
        text.lines().find_map(|line| {
            line.strip_prefix(key)?
                .strip_prefix(':')?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    let total = read_kb("MemTotal")? * 1024;
    let avail = read_kb("MemAvailable")
        .or_else(|| read_kb("MemFree"))
        .unwrap_or(0)
        * 1024;
    Some((total, avail))
}

#[cfg(target_os = "macos")]
fn memory_bytes() -> Option<(u64, u64)> {
    let output = Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let total = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some((total, total / 2))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_bytes() -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn load_avg_1m() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    text.split_whitespace().next()?.parse::<f64>().ok()
}

#[cfg(not(target_os = "linux"))]
fn load_avg_1m() -> Option<f64> {
    None
}

#[cfg(unix)]
fn disk_bytes() -> Option<(u64, u64)> {
    let root = std::ffi::CString::new("/").ok()?;
    // SAFETY: statvfs writes into the caller-owned struct.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(root.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let frsize = stat.f_frsize as u64;
    let total = stat.f_blocks as u64 * frsize;
    let free = stat.f_bavail as u64 * frsize;
    Some((total, free))
}

#[cfg(not(unix))]
fn disk_bytes() -> Option<(u64, u64)> {
    None
}

/// Detect local NVIDIA GPUs via read-only `nvidia-smi` query when installed.
fn detect_accelerators() -> Vec<Value> {
    let Ok(output) = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut grouped: BTreeMap<(String, u64), u32> = BTreeMap::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, ',');
        let model = parts.next().unwrap_or("").trim().to_string();
        let mem_mib = parts
            .next()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|m| m.round() as u64)
            .unwrap_or(0);
        if model.is_empty() {
            continue;
        }
        *grouped.entry((model, mem_mib)).or_insert(0) += 1;
    }
    grouped
        .into_iter()
        .map(|((model, mem_mib), count)| {
            let mut fact = serde_json::Map::new();
            fact.insert("kind".into(), json!("gpu"));
            fact.insert(
                "model".into(),
                json!(crate::util::truncate_chars(&model, 128)),
            );
            fact.insert("count".into(), json!(count));
            if mem_mib > 0 {
                fact.insert(
                    "memory_gib_per_device".into(),
                    json!(round1(mem_mib as f64 / 1024.0)),
                );
            }
            Value::Object(fact)
        })
        .collect()
}
