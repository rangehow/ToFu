//! Observational hardware discovery for `tofu-node`.
//!
//! Reads CPU cores, physical memory, GPU accelerators, disk capacity and
//! lightweight dynamic load using standard local OS interfaces only.
//! Observational facts NEVER cap, queue, refuse or shrink local admission
//! (docs/RESOURCE_CONTROL.md, "Hardware never limits work").
//!
//! The local GPU probe queries device rows through the documented selective
//! `nvidia-smi` CSV format. Missing tools and successful reports (including a
//! genuine empty zero-card report) are cached until manifest resync; transient
//! failures or malformed output (such as a version banner) retry on the next
//! poll and never fabricate a device or a zero-card inventory
//! (docs/modules/resource_fabric.md).

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Command;
use tofu_resource_fabric::toolchain_discovery::find_program;

/// The documented NVIDIA selective-query command used for local device facts.
const NVIDIA_SMI_PROGRAM: &str = "nvidia-smi";
const NVIDIA_SMI_QUERY: &[&str] = &[
    "--query-gpu=name,memory.total",
    "--format=csv,noheader,nounits",
];

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn gib(bytes: u64) -> f64 {
    round1(bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Result of one local NVIDIA probe. The manifest carries only accelerator
/// facts, so probe outcomes (missing tool, transient failure, genuine zero
/// cards) are tracked here and never serialized into schema fields.
#[derive(Debug, Clone, PartialEq)]
enum AcceleratorProbe {
    /// `nvidia-smi` is not present on the current search path.
    Missing,
    /// The tool exists but the query failed or produced a malformed report.
    Transient,
    /// The query succeeded; its parsed accelerators, possibly empty for a
    /// genuine zero-card host, are authoritative until resync.
    Complete(Vec<Value>),
}

fn probe_accelerators() -> AcceleratorProbe {
    let Some(binary) = find_program(NVIDIA_SMI_PROGRAM, None) else {
        return AcceleratorProbe::Missing;
    };
    let mut cmd = Command::new(binary);
    cmd.args(NVIDIA_SMI_QUERY);
    let Ok(output) = crate::util::run_short_probe(cmd) else {
        return AcceleratorProbe::Transient;
    };
    if !output.success() || output.truncated {
        return AcceleratorProbe::Transient;
    }
    match std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(parse_nvidia_smi_report)
    {
        Some(accelerators) => AcceleratorProbe::Complete(accelerators),
        None => AcceleratorProbe::Transient,
    }
}

pub fn compute_facts() -> Value {
    probe_compute().0
}

pub(super) fn probe_compute() -> (Value, bool) {
    let mut obj = serde_json::Map::new();
    if let Ok(cores) = std::thread::available_parallelism() {
        obj.insert("cpu_cores".into(), json!(cores.get()));
    }
    if let Some((total_bytes, _avail_bytes)) = memory_bytes() {
        obj.insert("memory_gib".into(), json!(gib(total_bytes)));
    }
    let probe = probe_accelerators();
    let retry = matches!(probe, AcceleratorProbe::Transient);
    if let AcceleratorProbe::Complete(rows) = probe {
        obj.insert("accelerators".into(), Value::Array(rows));
    }
    (Value::Object(obj), retry)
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
    dynamic_state_with_gpu(active_tasks, observed_at, true)
}

pub(crate) fn dynamic_state_with_gpu(
    active_tasks: usize,
    observed_at: f64,
    sample_gpu: bool,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("observed_at".into(), json!(observed_at));
    obj.insert("active_tasks".into(), json!(active_tasks));
    if let Some(load) = load_avg_1m() {
        obj.insert("cpu_load_1m".into(), json!(round1(load)));
    }
    if let Some((_total, avail)) = memory_bytes() {
        obj.insert("memory_available_gib".into(), json!(gib(avail)));
    }
    if let Some(free_vram) = sample_gpu.then(free_accelerator_gib).flatten() {
        obj.insert("accelerator_free_gib".into(), json!(free_vram));
    }
    Value::Object(obj)
}

#[cfg(target_os = "linux")]
fn memory_bytes() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&text)
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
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
    let total = read_kb("MemTotal")?.saturating_mul(1024);
    let avail = read_kb("MemAvailable")
        .or_else(|| read_kb("MemFree"))
        .unwrap_or(0)
        .saturating_mul(1024);
    Some((total, avail))
}

#[cfg(target_os = "macos")]
fn memory_bytes() -> Option<(u64, u64)> {
    let mut cmd = Command::new("sysctl");
    cmd.args(["-n", "hw.memsize"]);
    let output = crate::util::run_short_probe(cmd).ok()?;
    if !output.success() {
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
    parse_loadavg(&text)
}

#[cfg(any(target_os = "linux", test))]
fn parse_loadavg(text: &str) -> Option<f64> {
    text.split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

#[cfg(target_os = "macos")]
fn load_avg_1m() -> Option<f64> {
    let mut avgs = [0.0f64; 3];
    // SAFETY: valid 3-element f64 buffer for BSD getloadavg.
    let rc = unsafe { libc::getloadavg(avgs.as_mut_ptr(), 3) };
    (rc >= 1 && avgs[0].is_finite()).then_some(avgs[0])
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    let free = (stat.f_bavail as u64).saturating_mul(frsize);
    Some((total, free))
}

#[cfg(not(unix))]
fn disk_bytes() -> Option<(u64, u64)> {
    None
}

/// Parse a completed `nvidia-smi --query-gpu` report. Empty stdout is a
/// genuine zero-card result; a non-empty non-CSV report (for example a
/// driver/version banner) returns `None` so callers treat it as transient
/// instead of fabricating a device.
fn parse_nvidia_smi_report(stdout: &str) -> Option<Vec<Value>> {
    let mut grouped: BTreeMap<(String, u64), u32> = BTreeMap::new();
    let mut saw_nonblank = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_nonblank = true;
        let (model_raw, memory_raw) = trimmed.split_once(',')?;
        let model = model_raw.trim();
        if model.is_empty() {
            continue;
        }
        let mem_mib = match memory_raw.trim() {
            "N/A" | "[N/A]" => 0,
            value => value
                .parse::<f64>()
                .ok()
                .filter(|m| m.is_finite() && *m >= 0.0 && *m < u64::MAX as f64)?
                .round() as u64,
        };
        *grouped.entry((model.to_string(), mem_mib)).or_insert(0) += 1;
    }
    if saw_nonblank && grouped.is_empty() {
        return None;
    }
    Some(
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
            .collect(),
    )
}

/// Live aggregate free GPU VRAM in GiB via read-only `nvidia-smi` query.
fn free_accelerator_gib() -> Option<f64> {
    let mut cmd = Command::new(NVIDIA_SMI_PROGRAM);
    cmd.args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"]);
    let output = crate::util::run_short_probe(cmd).ok()?;
    if !output.success() || output.truncated {
        return None;
    }
    parse_nvidia_smi_free_mib(&String::from_utf8_lossy(&output.stdout))
}

fn parse_nvidia_smi_free_mib(stdout: &str) -> Option<f64> {
    let mut total_mib = 0.0f64;
    let mut count = 0usize;
    for line in stdout.lines() {
        if let Ok(mib) = line.trim().parse::<f64>() {
            if mib.is_finite() && mib >= 0.0 {
                total_mib += mib;
                count += 1;
            }
        }
    }
    (count > 0).then(|| round1(total_mib / 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_and_gib_conversion_are_deterministic() {
        assert_eq!(round1(0.0), 0.0);
        assert_eq!(round1(1.24), 1.2);
        assert_eq!(round1(1.25), 1.3);
        assert_eq!(gib(0), 0.0);
        assert_eq!(gib(1024 * 1024 * 1024), 1.0);
        assert_eq!(gib(16 * 1024 * 1024 * 1024 + 512 * 1024 * 1024), 16.5);
    }

    #[test]
    fn parse_meminfo_prefers_available_and_falls_back_to_free() {
        let modern = "\
MemTotal:       33554432 kB
MemFree:         2097152 kB
MemAvailable:   16777216 kB
";
        assert_eq!(
            parse_meminfo(modern),
            Some((33_554_432 * 1024, 16_777_216 * 1024))
        );

        let legacy = "\
MemTotal:       8388608 kB
MemFree:        1048576 kB
";
        assert_eq!(
            parse_meminfo(legacy),
            Some((8_388_608 * 1024, 1_048_576 * 1024))
        );

        let total_only = "MemTotal: 4096 kB\n";
        assert_eq!(parse_meminfo(total_only), Some((4096 * 1024, 0)));
        assert_eq!(parse_meminfo("MemFree: 1024 kB\n"), None);
        assert_eq!(parse_meminfo(""), None);
    }

    #[test]
    fn parse_loadavg_extracts_one_minute_average_and_rejects_malformed() {
        assert_eq!(parse_loadavg("1.37 0.92 0.45 2/412 12345\n"), Some(1.37));
        assert_eq!(parse_loadavg("0.00 0.00 0.00 1/100 1"), Some(0.0));
        assert_eq!(parse_loadavg(""), None);
        assert_eq!(parse_loadavg("bad 0.50 0.25"), None);
        assert_eq!(parse_loadavg("NaN 0.50 0.25"), None);
        assert_eq!(parse_loadavg("inf 0.50 0.25"), None);
        assert_eq!(parse_loadavg("-1.0 0.50 0.25"), None);
    }

    #[test]
    fn parse_nvidia_smi_outputs_group_identical_gpus_and_aggregate_free_vram() {
        let long_model = format!("GPU-{}", "X".repeat(150));
        let csv = format!(
            "\n\
NVIDIA A100-SXM4-80GB, 81920\n\
NVIDIA A100-SXM4-80GB, 81920\n\
NVIDIA L4, 23034\n\
, 4096\n\
Custom GPU, N/A\n\
{long_model}, 16384\n"
        );
        let gpus = parse_nvidia_smi_report(&csv).unwrap();
        assert_eq!(gpus.len(), 4);

        let by_model: BTreeMap<&str, &Value> = gpus
            .iter()
            .map(|g| (g["model"].as_str().unwrap(), g))
            .collect();
        assert_eq!(by_model["NVIDIA A100-SXM4-80GB"]["kind"], "gpu");
        assert_eq!(by_model["NVIDIA A100-SXM4-80GB"]["count"], 2);
        assert_eq!(
            by_model["NVIDIA A100-SXM4-80GB"]["memory_gib_per_device"],
            80.0
        );
        assert_eq!(by_model["NVIDIA L4"]["count"], 1);
        assert_eq!(by_model["NVIDIA L4"]["memory_gib_per_device"], 22.5);
        assert_eq!(by_model["Custom GPU"]["count"], 1);
        assert!(by_model["Custom GPU"]
            .get("memory_gib_per_device")
            .is_none());

        let truncated_key = crate::util::truncate_chars(&long_model, 128);
        assert_eq!(truncated_key.len(), 128);
        assert_eq!(
            by_model[truncated_key.as_str()]["memory_gib_per_device"],
            16.0
        );

        assert_eq!(parse_nvidia_smi_report(""), Some(vec![]));

        assert_eq!(
            parse_nvidia_smi_free_mib("10240\n5120\n-100\nNaN\ninf\nN/A\n"),
            Some(15.0)
        );
        assert_eq!(parse_nvidia_smi_free_mib("0\n"), Some(0.0));
        assert_eq!(parse_nvidia_smi_free_mib("\nN/A\n-5\nNaN\n"), None);
    }

    #[test]
    fn parse_nvidia_smi_gpus_rejects_version_banner_without_device_rows() {
        let banner =
            "NVIDIA-SMI 550.54.15              Driver Version: 550.54.15      CUDA Version: 12.4\n";
        assert_eq!(parse_nvidia_smi_report(banner), None);
        assert_eq!(parse_nvidia_smi_report("driver, error"), None);
    }

    #[test]
    fn live_compute_facts_disk_and_dynamic_state_emit_valid_schema_shapes() {
        let compute = compute_facts();
        assert!(compute["cpu_cores"].as_u64().unwrap() >= 1);
        #[cfg(target_os = "linux")]
        assert!(compute["memory_gib"].as_f64().unwrap() > 0.0);

        let (total_gib, free_gib) = disk_gib();
        #[cfg(unix)]
        {
            let total = total_gib.expect("unix root disk total GiB");
            let free = free_gib.expect("unix root disk free GiB");
            assert!(total > 0.0);
            assert!(free >= 0.0 && free <= total + 0.1);
        }

        let state = dynamic_state(3, 1_700_000_000.5);
        assert_eq!(state["observed_at"], 1_700_000_000.5);
        assert_eq!(state["active_tasks"], 3);
        #[cfg(target_os = "linux")]
        {
            assert!(state["cpu_load_1m"].as_f64().unwrap() >= 0.0);
            assert!(state["memory_available_gib"].as_f64().unwrap() >= 0.0);
        }
    }
}
