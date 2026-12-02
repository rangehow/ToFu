#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/rootless_terminal_bench_21.py`.

use crate::error::{RpcError, RpcResult};
use chrono::{DateTime, NaiveDateTime};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

const DEFAULT_TRIAL_CONCURRENCY_HARD_CEILING: i64 = 4;
const QEMU_HOST_OVERHEAD_MIB: i64 = 512;
const HOST_MEMORY_RESERVE_MIN_MIB: i64 = 2 * 1024;
const HOST_DISK_RESERVE_MIN_MIB: i64 = 8 * 1024;
const LEADERBOARD_MINIMUM_ATTEMPTS: i64 = 5;

const VALID_SCORE_LABELS: &[&str] = &[
    "passed",
    "model_semantic",
    "model_timeout",
    "model_environment_damage",
];

const NETWORK_MARKERS: &[&str] = &[
    "failed to download",
    "failed to fetch",
    "tunnel error",
    "temporary failure resolving",
    "could not resolve host",
    "connection reset by peer",
    "connection failed [ip:",
    "network is unreachable",
    "connection timed out",
    "502 bad gateway",
];

const API_MARKERS: &[&str] = &[
    "retryableapierror",
    "readtimeout",
    "scheduler unavailable",
    "inference_engine",
    "first token timeout",
    "首包超时",
    "api http 500",
    "api http 502",
    "api http 503",
    "api http 504",
];

const PROVENANCE_REQUIREMENTS: &[(&str, &str)] = &[
    ("expected_agent_name", "agent_name"),
    ("expected_agent_version", "agent_version"),
    ("expected_reasoning_effort", "reasoning_effort"),
    ("expected_temperature", "temperature"),
    ("expected_top_p", "top_p"),
    ("expected_max_rounds", "max_rounds"),
    (
        "expected_context_checkpoint_tokens",
        "context_checkpoint_tokens",
    ),
    ("expected_max_output_tokens", "max_output_tokens"),
    ("expected_context_window_tokens", "context_window_tokens"),
    (
        "expected_environment_import_path",
        "environment_import_path",
    ),
    ("expected_base_disk_sha256", "base_disk_sha256"),
];

static MIRROR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9.-]+(?::[0-9]+)?(?:/[A-Za-z0-9._/-]+)?$").unwrap());
static SHA256_HEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").unwrap());
static VERIFIER_FAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(FAILED|ERROR)\b").unwrap());
static VERIFIER_ZERO_FAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^FAILED\s*\(\s*0\s*/\s*\d+\s*\)\s*:\s*(?:None)?$").unwrap());
static BASH_TIMEOUT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[command timed out after \d+ seconds\]").unwrap());
static CAFFE_ITER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"iteration\s+3\d\d\b").unwrap());
static STAN_ITER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"iteration:\s*[67]0000\s*/\s*100000").unwrap());
static VIM_EXIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"vim exit=0 elapsed=\d+s").unwrap());
static DOWNLOADING_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:downloading|fetching|resolving)\s+").unwrap());
static PYTEST_STARTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^(?:=+\s*test session starts\s*=+|collected\s+\d+\s+items?\b|\.{0,2}/?tests/[^\n]*test[^\n]*\.py\b)",
    )
    .unwrap()
});
static CANCEL_ASYNC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)>\s*assert\s+stdout\.count\(["']Task started\.["']\)\s*==\s*2\s*\nE\s+AssertionError:\s+assert\s+0\s*==\s*2"#,
    )
    .unwrap()
});
static ARTIFACT_SAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
static JOB_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,100}$").unwrap());

fn round_ties_even(value: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (value * factor).round_ties_even() / factor
}

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_repr_val(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_repr_str(s),
        Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(py_repr_val).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", py_repr_str(k), py_repr_val(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                ia == ib
            } else if let (Some(fa), Some(fb)) = (na.as_f64(), nb.as_f64()) {
                fa == fb
            } else {
                na == nb
            }
        }
        _ => a == b,
    }
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

fn sha256_file(path: &Path) -> RpcResult<String> {
    let mut file = File::open(path)
        .map_err(|e| RpcError::os_error(format!("failed to open {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 4 * 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| RpcError::os_error(format!("failed to read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn repository_without_tag(reference: &str) -> String {
    let base = reference.split('@').next().unwrap_or(reference);
    let slash = base.rfind('/');
    let colon = base.rfind(':');
    match (slash, colon) {
        (Some(s), Some(c)) if c > s => base[..c].to_string(),
        (None, Some(c)) => base[..c].to_string(),
        _ => base.to_string(),
    }
}

fn registry_candidates(image: &str, mirrors: &[String]) -> RpcResult<Vec<String>> {
    let docker_hub_path = if let Some((first, remainder)) = image.split_once('/') {
        if first.contains('.') || first.contains(':') || first == "localhost" {
            if first != "docker.io" && first != "index.docker.io" {
                return Ok(vec![image.to_string()]);
            }
            remainder
        } else {
            image
        }
    } else {
        image
    };
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for mirror in mirrors {
        let normalized = mirror.trim().trim_end_matches('/');
        if normalized.is_empty() || normalized.contains("://") || !MIRROR_RE.is_match(normalized) {
            return Err(RpcError::value_error(format!(
                "invalid registry mirror: {}",
                py_repr_str(mirror)
            )));
        }
        let candidate = format!("{normalized}/{docker_hub_path}");
        if seen.insert(candidate.clone()) {
            candidates.push(candidate);
        }
    }
    if seen.insert(image.to_string()) {
        candidates.push(image.to_string());
    }
    Ok(candidates)
}

fn run_git(repo: &Path, args: &[&str]) -> RpcResult<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| RpcError::runtime_error(format!("git failed: {e}")))?;
    if !output.status.success() {
        let detail = if !output.stderr.is_empty() {
            String::from_utf8_lossy(&output.stderr)
        } else {
            String::from_utf8_lossy(&output.stdout)
        };
        let trimmed = detail.trim();
        let tail: String = trimmed
            .chars()
            .rev()
            .take(2000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        return Err(RpcError::runtime_error(format!(
            "command failed ({}): {tail}",
            output.status.code().unwrap_or(-1)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn load_tasks(
    tasks_root_str: &str,
    dataset_commit: &str,
    task_count: usize,
) -> RpcResult<Vec<Value>> {
    let tasks_root = fs::canonicalize(Path::new(tasks_root_str)).map_err(|e| {
        RpcError::file_not_found(format!("tasks root not found ({tasks_root_str}): {e}"))
    })?;
    let repository = tasks_root
        .parent()
        .ok_or_else(|| RpcError::value_error("tasks root has no parent directory"))?;
    let revision = run_git(repository, &["rev-parse", "HEAD"])?
        .trim()
        .to_string();
    if revision != dataset_commit {
        return Err(RpcError::value_error(format!(
            "Terminal-Bench checkout must be {dataset_commit}, found {revision}"
        )));
    }
    let root_name = tasks_root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| RpcError::value_error("invalid tasks root name"))?;
    let dirty = run_git(
        repository,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            root_name,
        ],
    )?;
    if !dirty.trim().is_empty() {
        return Err(RpcError::value_error(
            "Terminal-Bench task checkout must be clean",
        ));
    }

    let mut dirs: Vec<PathBuf> = fs::read_dir(&tasks_root)
        .map_err(|e| RpcError::os_error(format!("failed to read tasks root: {e}")))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    dirs.sort();

    let mut tasks = Vec::new();
    for path in dirs {
        let config_path = path.join("task.toml");
        if !path.is_dir() || !config_path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&config_path).map_err(|e| {
            RpcError::os_error(format!("failed to read {}: {e}", config_path.display()))
        })?;
        let config: toml::Value = toml::from_str(&raw).map_err(|e| {
            RpcError::value_error(format!("invalid TOML in {}: {e}", config_path.display()))
        })?;
        let dir_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let expected_name = format!("terminal-bench/{dir_name}");
        let task_name = config
            .get("task")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("name"))
            .and_then(toml::Value::as_str);
        let env_tbl = config.get("environment").and_then(toml::Value::as_table);
        let image = env_tbl
            .and_then(|t| t.get("docker_image"))
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        if task_name != Some(expected_name.as_str()) || image.is_empty() {
            return Err(RpcError::value_error(format!(
                "invalid task metadata: {}",
                path.display()
            )));
        }
        let toml_int_or =
            |tbl: Option<&toml::map::Map<String, toml::Value>>, key: &str, default: i64| -> i64 {
                match tbl.and_then(|t| t.get(key)) {
                    Some(toml::Value::Integer(v)) if *v != 0 => *v,
                    Some(toml::Value::Float(f)) if *f != 0.0 => *f as i64,
                    _ => default,
                }
            };
        let toml_float_or =
            |tbl: Option<&toml::map::Map<String, toml::Value>>, key: &str, default: f64| -> f64 {
                match tbl.and_then(|t| t.get(key)) {
                    Some(toml::Value::Float(f)) if *f != 0.0 => *f,
                    Some(toml::Value::Integer(v)) if *v != 0 => *v as f64,
                    _ => default,
                }
            };
        let cpus = toml_int_or(env_tbl, "cpus", 1);
        let memory_mib = toml_int_or(env_tbl, "memory_mb", 2048);
        let storage_mib = toml_int_or(env_tbl, "storage_mb", 10 * 1024);
        let agent_tbl = config.get("agent").and_then(toml::Value::as_table);
        let verifier_tbl = config.get("verifier").and_then(toml::Value::as_table);
        let agent_timeout_sec = toml_float_or(agent_tbl, "timeout_sec", 900.0);
        let verifier_timeout_sec = toml_float_or(verifier_tbl, "timeout_sec", 900.0);
        let resolved = fs::canonicalize(&path).unwrap_or(path);
        tasks.push(json!({
            "name": dir_name,
            "path": resolved.to_string_lossy(),
            "image": image,
            "cpus": cpus,
            "memory_mib": memory_mib,
            "agent_timeout_sec": agent_timeout_sec,
            "verifier_timeout_sec": verifier_timeout_sec,
            "storage_mib": storage_mib,
        }));
    }
    if tasks.len() != task_count {
        return Err(RpcError::value_error(format!(
            "expected {task_count} tasks, found {}",
            tasks.len()
        )));
    }
    Ok(tasks)
}

fn load_frozen_task_checksums(
    checksums_path: &Path,
    dataset_commit: &str,
    expected_names: &HashSet<String>,
) -> RpcResult<Value> {
    let raw = fs::read_to_string(checksums_path).map_err(|_| {
        RpcError::value_error("Terminal-Bench task checksum manifest is unavailable")
    })?;
    let payload: Value = serde_json::from_str(&raw).map_err(|_| {
        RpcError::value_error("Terminal-Bench task checksum manifest is unavailable")
    })?;
    let Some(obj) = payload.as_object() else {
        return Err(RpcError::value_error(
            "Terminal-Bench task checksum manifest is invalid",
        ));
    };
    let Some(checksums) = obj
        .get("task_checksums")
        .and_then(Value::as_object)
        .filter(|_| obj.get("dataset_commit").and_then(Value::as_str) == Some(dataset_commit))
    else {
        return Err(RpcError::value_error(
            "Terminal-Bench task checksum manifest is invalid",
        ));
    };
    let actual_names: HashSet<String> = checksums.keys().cloned().collect();
    if actual_names != *expected_names {
        return Err(RpcError::value_error(
            "Terminal-Bench task checksum manifest has wrong task identities",
        ));
    }
    let mut out = Map::new();
    for (name, val) in checksums {
        let Some(cs) = val.as_str() else {
            return Err(RpcError::value_error(format!(
                "invalid frozen task checksum for {name}"
            )));
        };
        if !SHA256_HEX_RE.is_match(cs) {
            return Err(RpcError::value_error(format!(
                "invalid frozen task checksum for {name}"
            )));
        }
        out.insert(format!("terminal-bench/{name}"), json!(cs));
    }
    Ok(Value::Object(out))
}

fn valid_asset(task_name: &str, task_image: &str, task_dir: &Path, asset_schema: i64) -> Value {
    let metadata_path = task_dir.join("asset.json");
    let iso_path = task_dir.join("task-image.iso");
    if fs::symlink_metadata(&metadata_path).is_ok_and(|m| m.file_type().is_symlink())
        || fs::symlink_metadata(&iso_path).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Value::Null;
    }
    let Ok(raw) = fs::read_to_string(&metadata_path) else {
        return Value::Null;
    };
    let Ok(metadata) = serde_json::from_str::<Value>(&raw) else {
        return Value::Null;
    };
    let Some(obj) = metadata.as_object() else {
        return Value::Null;
    };
    if obj.get("schema").and_then(Value::as_i64) != Some(asset_schema) {
        return Value::Null;
    }
    if obj.get("task").and_then(Value::as_str) != Some(task_name)
        || obj.get("image").and_then(Value::as_str) != Some(task_image)
    {
        return Value::Null;
    }
    let Some(expected) = obj.get("iso_sha256").and_then(Value::as_str) else {
        return Value::Null;
    };
    if !iso_path.is_file() {
        return Value::Null;
    }
    match sha256_file(&iso_path) {
        Ok(actual) if actual == expected => metadata,
        _ => Value::Null,
    }
}

fn resolve_concurrency(trials: i64, agents: Option<i64>) -> RpcResult<(i64, i64)> {
    if !(1..=32).contains(&trials) {
        return Err(RpcError::value_error(
            "trial concurrency must be between 1 and 32",
        ));
    }
    let agent_concurrency = agents.unwrap_or(trials);
    if !(1..=trials).contains(&agent_concurrency) {
        return Err(RpcError::value_error(
            "agent concurrency must be positive and no greater than trial concurrency",
        ));
    }
    Ok((trials, agent_concurrency))
}

fn select_tasks(tasks: &[Value], requested_values: Option<&[String]>) -> RpcResult<Vec<Value>> {
    let Some(req) = requested_values else {
        return Ok(tasks.to_vec());
    };
    if req.is_empty() {
        return Ok(tasks.to_vec());
    }
    let requested: HashSet<&str> = req.iter().map(String::as_str).collect();
    let available: HashSet<&str> = tasks
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    let mut missing: Vec<String> = requested
        .iter()
        .filter(|n| !available.contains(*n))
        .map(|s| (*s).to_string())
        .collect();
    missing.sort();
    if !missing.is_empty() {
        let missing_val = json!(missing);
        return Err(RpcError::value_error(format!(
            "unknown Terminal-Bench tasks: {}",
            py_repr_val(&missing_val)
        )));
    }
    Ok(tasks
        .iter()
        .filter(|t| {
            t.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| requested.contains(n))
        })
        .cloned()
        .collect())
}

fn adaptive_trial_concurrency(
    tasks: &[Value],
    snapshot: Option<&Value>,
    probe_error_type: Option<&str>,
) -> RpcResult<Value> {
    if tasks.is_empty() {
        return Err(RpcError::value_error(
            "at least one Terminal-Bench task is required",
        ));
    }
    if let Some(err_type) = probe_error_type {
        return Ok(json!({
            "concurrency": 1,
            "evidence": {
                "schema": 1,
                "adaptive": false,
                "fallback": "resource_probe_failed",
                "probe_error_type": err_type,
                "resolved_trial_concurrency": 1,
                "hard_ceiling": DEFAULT_TRIAL_CONCURRENCY_HARD_CEILING,
            }
        }));
    }
    let snap = snapshot
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("snapshot must be an object"))?;

    let maximum_task_cpus = tasks
        .iter()
        .filter_map(|t| t.get("cpus").and_then(Value::as_i64))
        .max()
        .unwrap_or(1)
        .max(1);
    let host_cpus_per_vm = maximum_task_cpus.min(2);
    let effective_cpus = snap
        .get("effective_cpu_count")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let cpu_slots = (effective_cpus / host_cpus_per_vm).max(1);

    let maximum_task_memory_mib = tasks
        .iter()
        .filter_map(|t| t.get("memory_mib").and_then(Value::as_i64))
        .max()
        .unwrap_or(512)
        .max(512);
    let memory_per_vm_mib = maximum_task_memory_mib + QEMU_HOST_OVERHEAD_MIB;
    let mem_cap = snap
        .get("effective_memory_capacity_mb")
        .and_then(Value::as_i64);
    let mem_avail = snap
        .get("effective_memory_available_mb")
        .and_then(Value::as_i64);
    let (memory_slots, memory_reserve_mib) = match (mem_cap, mem_avail) {
        (Some(cap), Some(avail)) => {
            let reserve = HOST_MEMORY_RESERVE_MIN_MIB.max((cap as f64 * 0.25).ceil() as i64);
            let slots = ((avail - reserve).max(0) / memory_per_vm_mib).max(1);
            (slots, Some(reserve))
        }
        _ => (1, None),
    };

    let disk_per_vm_mib = tasks
        .iter()
        .filter_map(|t| t.get("storage_mib").and_then(Value::as_i64))
        .max()
        .unwrap_or(2 * 1024)
        .max(2 * 1024);
    let disk_total = snap.get("disk_total_mb").and_then(Value::as_i64);
    let disk_free = snap.get("disk_free_mb").and_then(Value::as_i64);
    let (disk_slots, disk_reserve_mib) = match (disk_total, disk_free) {
        (Some(total), Some(free)) => {
            let reserve = HOST_DISK_RESERVE_MIN_MIB.max((total as f64 * 0.02).ceil() as i64);
            let slots = ((free - reserve).max(0) / disk_per_vm_mib).max(1);
            (slots, Some(reserve))
        }
        _ => (1, None),
    };

    let resolved = DEFAULT_TRIAL_CONCURRENCY_HARD_CEILING
        .min(cpu_slots)
        .min(memory_slots)
        .min(disk_slots)
        .max(1);

    Ok(json!({
        "concurrency": resolved,
        "evidence": {
            "schema": 1,
            "adaptive": true,
            "probe": Value::Object(snap.clone()),
            "task_envelope": {
                "maximum_cpus": maximum_task_cpus,
                "maximum_memory_mib": maximum_task_memory_mib,
                "maximum_storage_mib": disk_per_vm_mib,
                "qemu_host_overhead_mib": QEMU_HOST_OVERHEAD_MIB,
            },
            "reservations": {
                "memory_mib": memory_reserve_mib,
                "disk_mib": disk_reserve_mib,
            },
            "slot_limits": {
                "cpu": cpu_slots,
                "memory": memory_slots,
                "disk": disk_slots,
            },
            "hard_ceiling": DEFAULT_TRIAL_CONCURRENCY_HARD_CEILING,
            "resolved_trial_concurrency": resolved,
        }
    }))
}

fn validate_write_config(payload: &Value) -> RpcResult<Value> {
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing args"))?;
    let profile = payload
        .get("profile")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing profile"))?;
    let tasks = payload
        .get("tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("missing tasks"))?;

    let profile_id = profile
        .get("profile_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if profile_id == "codex-kimi" {
        return Err(RpcError::value_error(
            "codex-kimi must run through `python -m evaluations.swebench run` so its host-only proxy and per-trial evidence are lifecycle-owned",
        ));
    }
    let requires_guest = profile
        .get("requires_guest_credentials")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let allow_guest = args
        .get("allow_guest_credentials")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if requires_guest && !allow_guest {
        return Err(RpcError::permission_error(format!(
            "harness {} runs inside the task container and requires guest-visible model credentials; pass --allow-guest-credentials only with explicitly authorized, short-lived credentials",
            py_repr_str(profile_id)
        )));
    }

    let max_rounds = args
        .get("max_rounds")
        .and_then(Value::as_i64)
        .or_else(|| profile.get("default_max_rounds").and_then(Value::as_i64));
    let max_output_tokens = args
        .get("max_output_tokens")
        .and_then(Value::as_i64)
        .or_else(|| {
            profile
                .get("default_max_output_tokens")
                .and_then(Value::as_i64)
        });
    let context_checkpoint_tokens = args
        .get("context_checkpoint_tokens")
        .and_then(Value::as_i64)
        .or_else(|| {
            profile
                .get("default_context_checkpoint_tokens")
                .and_then(Value::as_i64)
        });

    if let Some(mr) = max_rounds {
        if mr < 1 {
            return Err(RpcError::value_error("max rounds must be positive"));
        }
    }
    if let Some(mot) = max_output_tokens {
        if mot < 256 {
            return Err(RpcError::value_error(
                "max output tokens must be at least 256",
            ));
        }
    }
    if let Some(cct) = context_checkpoint_tokens {
        if !(1024..=1_000_000).contains(&cct) {
            return Err(RpcError::value_error(
                "context checkpoint tokens must be between 1024 and 1000000",
            ));
        }
    }
    let gdc = args
        .get("global_dispatch_concurrency")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !(1..=32).contains(&gdc) {
        return Err(RpcError::value_error(
            "global dispatch concurrency must be between 1 and 32",
        ));
    }
    let egc = args
        .get("egress_global_concurrency")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !(1..=128).contains(&egc) {
        return Err(RpcError::value_error(
            "egress global concurrency must be between 1 and 128",
        ));
    }
    let top_p = args.get("top_p").and_then(Value::as_f64).unwrap_or(-1.0);
    if !(0.0..=1.0).contains(&top_p) {
        return Err(RpcError::value_error("top_p must be between 0 and 1"));
    }
    let rtm = args
        .get("runtime_timeout_multiplier")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if rtm < 1.0 {
        return Err(RpcError::value_error(
            "runtime timeout multiplier must be at least 1",
        ));
    }
    let vtm = args
        .get("verifier_timeout_multiplier")
        .and_then(Value::as_f64)
        .unwrap_or(rtm);
    if vtm < 1.0 {
        return Err(RpcError::value_error(
            "verifier timeout multiplier must be at least 1",
        ));
    }

    let req_tasks: Option<Vec<String>> = args.get("task").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect()
    });
    let selected = select_tasks(tasks, req_tasks.as_deref())?;
    let max_verifier_timeout = selected
        .iter()
        .filter_map(|t| t.get("verifier_timeout_sec").and_then(Value::as_f64))
        .fold(0.0_f64, f64::max);
    let default_exec_timeout_sec = 900.0_f64.max(max_verifier_timeout * vtm);
    if default_exec_timeout_sec > 86400.0 {
        return Err(RpcError::value_error(
            "scaled verifier timeout exceeds the 24 hour safety cap",
        ));
    }

    Ok(json!({
        "selected_tasks": selected,
        "max_rounds": max_rounds,
        "max_output_tokens": max_output_tokens,
        "context_checkpoint_tokens": context_checkpoint_tokens,
        "verifier_timeout_multiplier": vtm,
        "default_exec_timeout_sec": default_exec_timeout_sec,
    }))
}

fn build_write_config(payload: &Value) -> RpcResult<Value> {
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing args"))?;
    let profile = payload
        .get("profile")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing profile"))?;
    let validated = payload
        .get("validated")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing validated"))?;
    let paths = payload
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing paths"))?;
    let trial_concurrency = payload
        .get("trial_concurrency")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let agent_concurrency = payload
        .get("agent_concurrency")
        .and_then(Value::as_i64)
        .unwrap_or(1);

    let profile_id = profile
        .get("profile_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host_dispatch = profile
        .get("host_dispatch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rtm = args
        .get("runtime_timeout_multiplier")
        .and_then(Value::as_f64)
        .unwrap_or(4.0);
    let vtm = validated
        .get("verifier_timeout_multiplier")
        .and_then(Value::as_f64)
        .unwrap_or(rtm);

    let control_root = paths
        .get("control_root")
        .and_then(Value::as_str)
        .unwrap_or("");

    let agent_kwargs = if host_dispatch {
        let mut kw = Map::new();
        kw.insert(
            "reasoning_effort".to_string(),
            args.get("reasoning_effort").cloned().unwrap_or(Value::Null),
        );
        kw.insert(
            "temperature".to_string(),
            args.get("temperature").cloned().unwrap_or(Value::Null),
        );
        kw.insert(
            "top_p".to_string(),
            args.get("top_p").cloned().unwrap_or(Value::Null),
        );
        kw.insert(
            "dispatch_max_retries".to_string(),
            args.get("dispatch_max_retries")
                .cloned()
                .unwrap_or(Value::Null),
        );
        kw.insert(
            "global_dispatch_concurrency".to_string(),
            args.get("global_dispatch_concurrency")
                .cloned()
                .unwrap_or(Value::Null),
        );
        kw.insert(
            "dispatch_gate_dir".to_string(),
            json!(Path::new(control_root)
                .join("dispatch-gate")
                .to_string_lossy()),
        );
        if let Some(mr) = validated.get("max_rounds").filter(|v| !v.is_null()) {
            kw.insert("max_rounds".to_string(), mr.clone());
        }
        if let Some(mot) = validated.get("max_output_tokens").filter(|v| !v.is_null()) {
            kw.insert("max_output_tokens".to_string(), mot.clone());
        }
        if profile_id == "tofu" {
            let cct = validated
                .get("context_checkpoint_tokens")
                .cloned()
                .unwrap_or(Value::Null);
            kw.insert("context_checkpoint_tokens".to_string(), cct);
            let cmd_timeout = 1800_i64.min((120.0 * rtm).round_ties_even() as i64);
            kw.insert("command_timeout_sec".to_string(), json!(cmd_timeout));
            kw.insert("command_timeout_multiplier".to_string(), json!(rtm));
        } else if profile_id == "deepseek-minimal" {
            let bash_timeout = 1800_i64.min((300.0 * rtm).round_ties_even() as i64);
            kw.insert("bash_timeout_sec".to_string(), json!(bash_timeout));
            let ctx_win = profile
                .get("default_context_window_tokens")
                .cloned()
                .unwrap_or(Value::Null);
            kw.insert("context_window_tokens".to_string(), ctx_win);
        }
        Value::Object(kw)
    } else {
        json!({
            "reasoning_effort": args.get("reasoning_effort").cloned().unwrap_or(Value::Null),
        })
    };

    let selected_tasks = validated
        .get("selected_tasks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let task_entries: Vec<Value> = selected_tasks
        .iter()
        .map(|t| json!({"path": t.get("path").cloned().unwrap_or(Value::Null)}))
        .collect();
    let egress_max_gib = args
        .get("egress_max_gib")
        .and_then(Value::as_i64)
        .unwrap_or(16);

    Ok(json!({
        "job_name": args.get("job_name").cloned().unwrap_or(Value::Null),
        "jobs_dir": paths.get("jobs_dir").cloned().unwrap_or(Value::Null),
        "n_attempts": args.get("attempts").cloned().unwrap_or_else(|| json!(1)),
        "n_concurrent_trials": trial_concurrency,
        "agent_timeout_multiplier": rtm,
        "verifier_timeout_multiplier": vtm,
        "environment_build_timeout_multiplier": 6.0,
        "retry": { "max_retries": args.get("max_retries").cloned().unwrap_or_else(|| json!(2)) },
        "environment": {
            "import_path": "rootless_vm.harbor_environment:RootlessQemuEnvironment",
            "kwargs": {
                "base_disk": paths.get("base_disk").cloned().unwrap_or(Value::Null),
                "base_disk_sha256": paths.get("base_disk_sha256").cloned().unwrap_or(Value::Null),
                "image_store": paths.get("assets_root").cloned().unwrap_or(Value::Null),
                "state_root": paths.get("state_root").cloned().unwrap_or(Value::Null),
                "prepared_cache_root": paths.get("cache_root").cloned().unwrap_or(Value::Null),
                "qemu_path": paths.get("qemu").cloned().unwrap_or(Value::Null),
                "qemu_img_path": paths.get("qemu_img").cloned().unwrap_or(Value::Null),
                "egress_max_bytes": egress_max_gib * (1024_i64.pow(3)),
                "egress_global_concurrency": args.get("egress_global_concurrency").cloned().unwrap_or_else(|| json!(16)),
                "image_prepare_timeout_sec": 3600,
                "default_exec_timeout_sec": validated.get("default_exec_timeout_sec").cloned().unwrap_or_else(|| json!(900.0)),
                "verifier_timeout_multiplier": vtm,
                "virtual_time_shift": args.get("virtual_time_shift").cloned().unwrap_or(Value::Null),
            },
        },
        "agents": [
            {
                "name": profile.get("harbor_agent").cloned().unwrap_or(Value::Null),
                "model_name": args.get("model").cloned().unwrap_or(Value::Null),
                "n_concurrent": agent_concurrency,
                "kwargs": agent_kwargs,
            }
        ],
        "tasks": task_entries,
    }))
}

fn validate_config_tasks_parse(config_path: &Path) -> RpcResult<Value> {
    let raw = fs::read_to_string(config_path).map_err(|e| {
        RpcError::os_error(format!("failed to read {}: {e}", config_path.display()))
    })?;
    let payload: Value = serde_json::from_str(&raw).map_err(|_| {
        RpcError::value_error(format!(
            "invalid Harbor config JSON: {}",
            config_path.display()
        ))
    })?;
    let rows = payload
        .as_object()
        .and_then(|o| o.get("tasks"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        return Err(RpcError::value_error(
            "Harbor config must contain at least one task",
        ));
    };
    if rows.is_empty() {
        return Err(RpcError::value_error(
            "Harbor config must contain at least one task",
        ));
    }
    let mut task_paths = Vec::with_capacity(rows.len());
    let mut seen = HashSet::new();
    let mut parents = HashSet::new();
    for row in rows {
        let raw_path = row
            .as_object()
            .and_then(|o| o.get("path"))
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("every Harbor config task must have a path"))?;
        let canonical = fs::canonicalize(Path::new(raw_path)).map_err(|e| {
            RpcError::file_not_found(format!("task path not found ({raw_path}): {e}"))
        })?;
        if !seen.insert(canonical.clone()) {
            return Err(RpcError::value_error(
                "Harbor config contains duplicate task paths",
            ));
        }
        if let Some(parent) = canonical.parent() {
            parents.insert(parent.to_path_buf());
        }
        task_paths.push(canonical.to_string_lossy().to_string());
    }
    let mut parent_iter = parents.into_iter();
    let (Some(parent), None) = (parent_iter.next(), parent_iter.next()) else {
        return Err(RpcError::value_error(
            "Harbor config tasks must share one pinned checkout",
        ));
    };
    Ok(json!({
        "parent": parent.to_string_lossy(),
        "task_paths": task_paths,
    }))
}

fn tail_text(path: &Path, limit: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return String::new();
    };
    let start = size.saturating_sub(limit);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn edge_text(path: &Path, limit: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let mut head = vec![0_u8; limit as usize];
    let head_len = match file.read(&mut head) {
        Ok(n) => n,
        Err(_) => return String::new(),
    };
    head.truncate(head_len);
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return String::new();
    };
    let mut tail = Vec::new();
    if size > limit {
        let start = limit.max(size.saturating_sub(limit));
        if file.seek(SeekFrom::Start(start)).is_ok() {
            let mut tbuf = vec![0_u8; limit as usize];
            if let Ok(n) = file.read(&mut tbuf) {
                tbuf.truncate(n);
                tail = tbuf;
            }
        }
    }
    head.push(b'\n');
    head.extend_from_slice(&tail);
    String::from_utf8_lossy(&head).into_owned()
}

fn verifier_failure_signatures(verifier_text: &str) -> Vec<String> {
    let mut signatures = Vec::new();
    for line in verifier_text.lines() {
        let stripped = line.trim();
        if !VERIFIER_FAIL_RE.is_match(stripped) {
            continue;
        }
        if VERIFIER_ZERO_FAIL_RE.is_match(stripped) {
            continue;
        }
        signatures.push(stripped.chars().take(500).collect());
    }
    if signatures.len() > 8 {
        signatures.split_off(signatures.len() - 8)
    } else {
        signatures
    }
}

enum ParsedTimestamp {
    Aware(DateTime<chrono::FixedOffset>),
    Naive(NaiveDateTime),
}

fn parse_iso_timestamp(raw: &str) -> Option<ParsedTimestamp> {
    let normalized = if let Some(prefix) = raw.strip_suffix('Z') {
        format!("{prefix}+00:00")
    } else if let Some(prefix) = raw.strip_suffix('z') {
        format!("{prefix}+00:00")
    } else {
        raw.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(ParsedTimestamp::Aware(dt));
    }
    let with_t = normalized.replacen(' ', "T", 1);
    if let Ok(dt) = DateTime::parse_from_rfc3339(&with_t) {
        return Some(ParsedTimestamp::Aware(dt));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(&with_t, fmt) {
            return Some(ParsedTimestamp::Aware(dt));
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&with_t, fmt) {
            return Some(ParsedTimestamp::Naive(ndt));
        }
    }
    None
}

fn seconds_between(start: Option<&str>, finish: Option<&str>) -> Option<f64> {
    let (Some(s), Some(f)) = (start, finish) else {
        return None;
    };
    match (parse_iso_timestamp(s)?, parse_iso_timestamp(f)?) {
        (ParsedTimestamp::Aware(a), ParsedTimestamp::Aware(b)) => {
            let dur = b.signed_duration_since(a);
            Some(dur.num_seconds() as f64 + (dur.subsec_nanos() as f64 / 1e9))
        }
        (ParsedTimestamp::Naive(a), ParsedTimestamp::Naive(b)) => {
            let dur = b.signed_duration_since(a);
            Some(dur.num_seconds() as f64 + (dur.subsec_nanos() as f64 / 1e9))
        }
        _ => None,
    }
}

fn positive_float(value: Option<&Value>, default: f64) -> f64 {
    let parsed = match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => default,
    }
}

fn host_transcript_path(trial_dir: &Path) -> PathBuf {
    let agent_dir = trial_dir.join("agent");
    let generic = agent_dir.join("host-dispatch-transcript.json");
    if generic.is_file() {
        generic
    } else {
        agent_dir.join("tofu-host-transcript.json")
    }
}

#[derive(Debug, Default)]
struct DispatchAudit {
    dispatches: i64,
    retries_429: i64,
    max_retries_429: i64,
    slot_wait_cycles: i64,
    upstream_429_retries: i64,
    gate_wait_ms: i64,
    persistent_bash_timeouts: i64,
    maximum_assistant_tool_calls: i64,
}

impl DispatchAudit {
    fn to_json(&self) -> Value {
        json!({
            "dispatches": self.dispatches,
            "429_retries": self.retries_429,
            "max_429_retries": self.max_retries_429,
            "slot_wait_cycles": self.slot_wait_cycles,
            "upstream_429_retries": self.upstream_429_retries,
            "gate_wait_ms": self.gate_wait_ms,
            "persistent_bash_timeouts": self.persistent_bash_timeouts,
            "maximum_assistant_tool_calls": self.maximum_assistant_tool_calls,
        })
    }
}

fn value_as_int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn transcript_audit(trial_dir: &Path) -> (Vec<String>, i64, DispatchAudit) {
    let transcript = host_transcript_path(trial_dir);
    let Ok(raw) = fs::read_to_string(&transcript) else {
        return (Vec::new(), 0, DispatchAudit::default());
    };
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&raw) else {
        return (Vec::new(), 0, DispatchAudit::default());
    };
    let mut models = BTreeSet::new();
    let mut raw_reasoning: i64 = 0;
    let mut audit = DispatchAudit::default();
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let dispatch = obj
            .get("usage")
            .and_then(Value::as_object)
            .and_then(|u| u.get("_dispatch"))
            .and_then(Value::as_object);
        if let Some(d) = dispatch {
            if let Some(model) = d.get("model").and_then(Value::as_str) {
                if !model.is_empty() {
                    models.insert(model.to_string());
                }
            }
            audit.dispatches += 1;
            let retries = value_as_int_or_zero(d.get("429_retries"));
            audit.retries_429 += retries;
            audit.max_retries_429 = audit.max_retries_429.max(retries);
            audit.slot_wait_cycles += value_as_int_or_zero(d.get("slot_wait_cycles"));
            audit.upstream_429_retries += value_as_int_or_zero(d.get("upstream_429_retries"));
            audit.gate_wait_ms += value_as_int_or_zero(d.get("gate_wait_ms"));
        }
        if let Some(assistant) = obj.get("assistant").and_then(Value::as_object) {
            if let Some(tcs) = assistant.get("tool_calls").and_then(Value::as_array) {
                audit.maximum_assistant_tool_calls =
                    audit.maximum_assistant_tool_calls.max(tcs.len() as i64);
            }
            if let Some(reasoning) = assistant.get("reasoning_content").and_then(Value::as_str) {
                if !reasoning.is_empty() {
                    raw_reasoning += 1;
                }
            }
        }
        if let Some(result_text) = obj.get("result").and_then(Value::as_str) {
            if BASH_TIMEOUT_RE.is_match(result_text) {
                audit.persistent_bash_timeouts += 1;
            }
        }
    }
    (models.into_iter().collect(), raw_reasoning, audit)
}

fn root_cause_attribution(row: &Value) -> Value {
    let label = row
        .get("classification")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("harness_error");
    let (layer, confidence, retry_scope) = if label == "passed" {
        ("none", 1.0, "none")
    } else if label.starts_with("model_") {
        ("model", 0.82, "new_model_attempt")
    } else if label.starts_with("harness_") {
        ("harness", 0.92, "fix_harness")
    } else if label == "infrastructure_api" {
        ("provider", 0.95, "retry_infrastructure")
    } else if label.starts_with("infrastructure_verifier") {
        ("verifier", 0.93, "retry_infrastructure")
    } else if label.starts_with("infrastructure_network") {
        ("network", 0.94, "retry_infrastructure")
    } else if label.starts_with("infrastructure_") {
        ("infrastructure", 0.9, "retry_infrastructure")
    } else if label.starts_with("environment_") {
        ("environment", 0.9, "calibrated_retry")
    } else if label.starts_with("routing_") {
        ("routing", 0.99, "fix_routing")
    } else if label == "privacy_violation" {
        ("security", 1.0, "security_investigation")
    } else if label.starts_with("task_") {
        ("dataset", 0.98, "fix_dataset")
    } else {
        ("unknown", 0.5, "manual_review")
    };

    let mut evidence_codes = vec![format!("classification:{label}")];
    if let Some(reward) = row.get("reward").filter(|v| !v.is_null()) {
        evidence_codes.push(format!("verifier_reward:{reward}"));
    }
    if let Some(exc) = row.get("exception_type").and_then(Value::as_str) {
        if !exc.is_empty() {
            evidence_codes.push(format!("exception:{exc}"));
        }
    }
    if row
        .get("served_models")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        evidence_codes.push("physical_route_audited".to_string());
    }
    if row
        .get("failure_signatures")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        evidence_codes.push("verifier_failure_signature".to_string());
    }
    let summary = row
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(label);

    json!({
        "layer": layer,
        "cause": label,
        "confidence": confidence,
        "retry_scope": retry_scope,
        "summary": summary,
        "evidence_codes": evidence_codes,
    })
}

fn find_profile_for_agent<'a>(
    profiles: &'a [Value],
    agent_identifier: Option<&str>,
) -> Option<&'a Value> {
    let raw = agent_identifier?;
    if raw.is_empty() {
        return None;
    }
    for profile in profiles {
        let h_agent = profile.get("harbor_agent").and_then(Value::as_str);
        let a_name = profile.get("agent_name").and_then(Value::as_str);
        if h_agent == Some(raw) || a_name == Some(raw) {
            return Some(profile);
        }
    }
    None
}

fn find_profile_by_id<'a>(profiles: &'a [Value], profile_id: &str) -> Option<&'a Value> {
    profiles
        .iter()
        .find(|p| p.get("profile_id").and_then(Value::as_str) == Some(profile_id))
}

fn classify_trial(
    trial: &Value,
    trial_dir: &Path,
    expected_model: &str,
    configured_profile: Option<&Value>,
) -> Value {
    let trial_obj = trial.as_object();
    let verifier_result = trial_obj
        .and_then(|t| t.get("verifier_result"))
        .and_then(Value::as_object);
    let rewards = verifier_result
        .and_then(|vr| vr.get("rewards"))
        .and_then(Value::as_object);
    let reward_raw = rewards.and_then(|r| r.get("reward"));
    let mut reward_value: Option<f64> = match reward_raw {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(0.0) => Some(0.0),
            Some(1.0) => Some(1.0),
            _ => None,
        },
        _ => None,
    };

    let exception_raw = trial_obj.and_then(|t| t.get("exception_info"));
    let (exception_nonempty, exception_type, exception_message) = match exception_raw {
        None | Some(Value::Null) => (false, String::new(), String::new()),
        Some(Value::Object(m)) => {
            let et = m
                .get("exception_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let em = m
                .get("exception_message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (!m.is_empty(), et, em)
        }
        Some(Value::Bool(false)) => (false, String::new(), String::new()),
        Some(Value::String(s)) if s.is_empty() => (false, String::new(), String::new()),
        Some(Value::Array(a)) if a.is_empty() => (false, String::new(), String::new()),
        Some(_) => (true, "MalformedExceptionInfo".to_string(), String::new()),
    };

    let verifier_stdout_path = trial_dir.join("verifier").join("test-stdout.txt");
    let verifier_text = tail_text(&verifier_stdout_path, 256 * 1024);
    let verifier_stdout_exists = verifier_stdout_path.is_file();
    let verifier_report_exists = trial_dir.join("verifier").join("ctrf.json").is_file();

    let dir_name = trial_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let trial_name = trial_obj
        .and_then(|t| t.get("trial_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(dir_name);
    let task_name = trial_obj
        .and_then(|t| t.get("task_name"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut operator_control: Option<Map<String, Value>> = None;
    if let Ok(raw) = fs::read_to_string(trial_dir.join("infrastructure-control.json")) {
        if let Ok(Value::Object(loaded)) = serde_json::from_str::<Value>(&raw) {
            if loaded.get("schema").and_then(Value::as_i64) == Some(1)
                && loaded.get("trial").and_then(Value::as_str) == Some(trial_name)
                && loaded.get("action").and_then(Value::as_str) == Some("qmp_quit")
                && loaded.get("cause").and_then(Value::as_str).is_some()
            {
                operator_control = Some(loaded);
            }
        }
    }

    let transcript_path = host_transcript_path(trial_dir);
    let audit_text = tail_text(&transcript_path, 256 * 1024);
    let audit_edge_text = edge_text(&transcript_path, 256 * 1024);
    let exception_text = tail_text(&trial_dir.join("exception.txt"), 256 * 1024);
    let combined =
        format!("{exception_type}\n{exception_message}\n{exception_text}\n{verifier_text}");
    let lowered = combined.to_lowercase();
    let audit_lower = audit_text.to_lowercase();
    let audit_edge_lower = audit_edge_text.to_lowercase();
    let exception_lower = exception_text.to_lowercase();

    let verifier_last_line = verifier_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");

    let (served_models, raw_reasoning, dispatch_audit) = transcript_audit(trial_dir);
    let verifier_timing = trial_obj
        .and_then(|t| t.get("verifier"))
        .and_then(Value::as_object);
    let verifier_elapsed = seconds_between(
        verifier_timing
            .and_then(|v| v.get("started_at"))
            .and_then(Value::as_str),
        verifier_timing
            .and_then(|v| v.get("finished_at"))
            .and_then(Value::as_str),
    );
    let agent_timing = trial_obj
        .and_then(|t| t.get("agent_execution"))
        .and_then(Value::as_object);
    let agent_elapsed = seconds_between(
        agent_timing
            .and_then(|v| v.get("started_at"))
            .and_then(Value::as_str),
        agent_timing
            .and_then(|v| v.get("finished_at"))
            .and_then(Value::as_str),
    );

    let agent_result = trial_obj
        .and_then(|t| t.get("agent_result"))
        .and_then(Value::as_object);
    let trial_config = trial_obj
        .and_then(|t| t.get("config"))
        .and_then(Value::as_object);
    let agent_timeout_multiplier = positive_float(
        trial_config
            .and_then(|c| c.get("agent_timeout_multiplier"))
            .filter(|v| !matches!(v, Value::Null) && positive_float(Some(v), 0.0) > 0.0)
            .or_else(|| trial_config.and_then(|c| c.get("timeout_multiplier"))),
        1.0,
    );
    let verifier_timeout_multiplier = positive_float(
        trial_config
            .and_then(|c| c.get("verifier_timeout_multiplier"))
            .filter(|v| !matches!(v, Value::Null) && positive_float(Some(v), 0.0) > 0.0)
            .or_else(|| trial_config.and_then(|c| c.get("timeout_multiplier"))),
        1.0,
    );
    let agent_metadata = agent_result
        .and_then(|r| r.get("metadata"))
        .and_then(Value::as_object);
    let agent_info = trial_obj
        .and_then(|t| t.get("agent_info"))
        .and_then(Value::as_object);
    let agent_config = trial_config
        .and_then(|c| c.get("agent"))
        .and_then(Value::as_object);
    let agent_kwargs = agent_config
        .and_then(|a| a.get("kwargs"))
        .and_then(Value::as_object);
    let environment_config = trial_config
        .and_then(|c| c.get("environment"))
        .and_then(Value::as_object);
    let environment_kwargs = environment_config
        .and_then(|e| e.get("kwargs"))
        .and_then(Value::as_object);
    let failure_signatures = verifier_failure_signatures(&verifier_text);

    let route_matches = served_models.len() == 1 && served_models[0] == expected_model;
    let has_network_marker = NETWORK_MARKERS.iter().any(|m| lowered.contains(m));
    let has_api_marker = API_MARKERS.iter().any(|m| lowered.contains(m));

    let (mut classification, mut reason): (String, String) = if raw_reasoning != 0 {
        (
            "privacy_violation".to_string(),
            "raw reasoning was persisted in the audit transcript".to_string(),
        )
    } else if !served_models.is_empty() && !route_matches {
        let models_val = json!(served_models);
        (
            "routing_violation".to_string(),
            format!("served models were {}", py_repr_val(&models_val)),
        )
    } else if exception_type == "CancelledError" && reward_value.is_none() {
        (
            "infrastructure_cancelled".to_string(),
            "the Harbor run was cancelled before a numeric verifier result; this is an interrupted trial, not a model score or network diagnosis".to_string(),
        )
    } else if let Some(ctrl) = operator_control.as_ref().filter(|_| reward_value.is_none()) {
        let cause = ctrl
            .get("cause")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('_', " ");
        (
            "infrastructure_operator_terminated".to_string(),
            format!(
                "the disposable VM was explicitly ended after an audited {cause}; regenerate this trial slot"
            ),
        )
    } else if route_matches && reward_value == Some(1.0) {
        ("passed".to_string(), "verifier reward is 1".to_string())
    } else if route_matches
        && reward_value.is_some()
        && agent_metadata
            .and_then(|m| m.get("exit_reason"))
            .and_then(Value::as_str)
            == Some("round_limit")
    {
        (
            "harness_round_limit".to_string(),
            "legacy Tofu round cap stopped the agent before Harbor's task time budget; retry with the non-binding round cap".to_string(),
        )
    } else if task_name.contains("compile-compcert")
        && route_matches
        && lowered.contains("agenttimeouterror")
        && audit_edge_lower.contains("make proof")
        && audit_edge_lower.contains("coqc")
        && agent_timeout_multiplier < 8.0
    {
        (
            "environment_timing_sensitive".to_string(),
            "the requested CompCert proof build was still running when the agent wall clock expired under contended pure TCG; rerun all attempts for this task at low VM load".to_string(),
        )
    } else if task_name.contains("caffe-cifar-10")
        && route_matches
        && lowered.contains("agenttimeouterror")
        && reward_value == Some(0.0)
        && verifier_report_exists
        && lowered.contains("training did not complete 500 iterations")
        && audit_edge_lower.contains("caffe train")
        && CAFFE_ITER_RE.is_match(&audit_edge_lower)
        && agent_timeout_multiplier < 8.0
    {
        (
            "environment_timing_sensitive".to_string(),
            "the required CIFAR-10 training reached at least iteration 300 but the agent wall clock expired before iteration 500 under pure TCG; rerun this task at low VM load with the calibrated timeout".to_string(),
        )
    } else if task_name.contains("mcmc-sampling-stan")
        && route_matches
        && lowered.contains("agenttimeouterror")
        && reward_value.is_none()
        && verifier_elapsed.is_some_and(|e| e >= 7100.0)
        && audit_edge_text.contains("100000")
        && STAN_ITER_RE.is_match(&audit_edge_lower)
        && agent_timeout_multiplier < 8.0
    {
        (
            "environment_timing_sensitive".to_string(),
            "the required 100,000-iteration Stan sampling was still making progress at 60-70%, and the independent verifier rerun also exhausted the same pure-TCG wall clock without a reward".to_string(),
        )
    } else if (task_name.contains("qemu-startup") || task_name.contains("qemu-alpine-ssh"))
        && route_matches
        && lowered.contains("agenttimeouterror")
        && audit_edge_lower.contains("qemu-system-x86_64")
        && (audit_edge_lower.contains("6665 open")
            || (audit_edge_lower.contains("alpine init") && audit_edge_lower.contains("openrc")))
        && agent_timeout_multiplier < 16.0
    {
        (
            "environment_nested_emulation".to_string(),
            "the benchmark's inner QEMU was still running and showed guest boot or forwarded-port progress when the outer QEMU/TCG agent clock expired; TCG-on-TCG is not timing-equivalent to the Docker reference".to_string(),
        )
    } else if task_name.contains("install-windows-3.11")
        && route_matches
        && reward_value.is_none()
        && lowered.contains("verifiertimeouterror")
        && audit_edge_lower.contains("qemu running")
        && audit_edge_lower.contains("gui screen rendered")
        && audit_edge_lower.contains("all checks passed")
        && verifier_timeout_multiplier < 16.0
    {
        (
            "environment_nested_emulation".to_string(),
            "the submitted Windows guest had a live QEMU, VNC/web ports, monitor, keyboard control, and rendered GUI, but its verifier exhausted the outer pure-TCG clock; retry this TCG-on-TCG task alone".to_string(),
        )
    } else if task_name.contains("hf-model-inference")
        && route_matches
        && lowered.contains("agenttimeouterror")
        && !verifier_report_exists
        && audit_edge_lower.contains("connection reset by peer")
        && audit_edge_lower.contains("huggingface")
        && has_network_marker
    {
        (
            "infrastructure_network".to_string(),
            "the required Hugging Face model route remained unavailable through the restricted proxy, and verifier dependency download failed on the same reset before tests could start".to_string(),
        )
    } else if route_matches
        && lowered.contains("addtestsdirerror")
        && exception_lower.contains("read-only file system")
        && audit_edge_lower.contains("emergency_ro")
    {
        (
            "infrastructure_storage".to_string(),
            "the qcow2 host file limit was derived from a smaller task storage hint instead of the inherited backing size, so guest write I/O forced ext4 into emergency read-only mode before verifier upload".to_string(),
        )
    } else if route_matches
        && lowered.contains("addtestsdirerror")
        && exception_lower.contains("guest-file-write")
        && exception_lower.contains("timeouterror")
    {
        (
            "infrastructure_transfer".to_string(),
            "the verifier test bundle timed out while crossing the QEMU guest agent channel, before any independent tests could run".to_string(),
        )
    } else if route_matches
        && lowered.contains("agenttimeouterror")
        && reward_value.is_none()
        && verifier_elapsed.is_some()
    {
        (
            "infrastructure_timeout".to_string(),
            "agent time expired, but the subsequent verifier also ended without a numeric reward; the final workspace is unscored and must be retried".to_string(),
        )
    } else if route_matches
        && lowered.contains("agenttimeouterror")
        && reward_value.is_some()
        && !verifier_report_exists
        && has_network_marker
        && lowered.contains("/tests/test.sh")
    {
        (
            "infrastructure_network".to_string(),
            "agent time expired, but the independent verifier then failed its dependency/bootstrap network before producing a test report; the wrapper's numeric zero is not a semantic verdict on the workspace".to_string(),
        )
    } else if route_matches
        && lowered.contains("agenttimeouterror")
        && reward_value.is_some()
        && agent_elapsed.is_some_and(|ae| {
            dispatch_audit.gate_wait_ms >= 120_000
                && (dispatch_audit.gate_wait_ms as f64) >= ae * 1000.0 * 0.05
        })
    {
        (
            "environment_dispatch_contention".to_string(),
            format!(
                "the local global-dispatch gate consumed {:.3} seconds inside the benchmark agent wall-clock budget; retry without an artificial model-request queue before assigning a timeout score",
                dispatch_audit.gate_wait_ms as f64 / 1000.0
            ),
        )
    } else if route_matches && lowered.contains("agenttimeouterror") && reward_value.is_some() {
        reward_value = Some(0.0);
        (
            "model_timeout".to_string(),
            "agent exhausted the benchmark time budget".to_string(),
        )
    } else if task_name.contains("configure-git-webserver")
        && lowered.contains("web server returned http 403")
        && audit_lower.contains("unix-socket")
        && audit_text.contains("0.0.0.0:8080")
        && audit_lower.contains("hello world")
    {
        (
            "infrastructure_network".to_string(),
            "legacy rootless proxy settings intercepted a verified localhost service request"
                .to_string(),
        )
    } else if lowered.contains("dpkg was interrupted")
        && reward_value.is_some()
        && !verifier_report_exists
        && audit_text.contains("exit_code=124")
        && audit_lower.contains("apt-get install")
        && agent_metadata
            .and_then(|m| m.get("command_timeout_multiplier"))
            .is_none_or(Value::is_null)
    {
        (
            "environment_timing_sensitive".to_string(),
            "legacy pure-TCG command watchdog did not scale the model-requested package-install timeout".to_string(),
        )
    } else if lowered.contains("dpkg was interrupted")
        && reward_value.is_some()
        && !verifier_report_exists
    {
        (
            "model_environment_damage".to_string(),
            "agent left dpkg interrupted, so verifier dependencies and tests could not start"
                .to_string(),
        )
    } else if task_name.contains("build-cython-ext")
        && reward_value.is_some()
        && verifier_report_exists
        && lowered.contains("repository tests failed")
        && lowered.contains("file or directory not found")
        && audit_edge_lower.contains("git clone")
        && audit_edge_lower.contains("connect tunnel failed, response 407")
    {
        (
            "infrastructure_network".to_string(),
            "legacy authenticated egress proxy blocked Git/libcurl, forcing a source archive without the repository test directory".to_string(),
        )
    } else if task_name.contains("reshard-c4-data")
        && reward_value.is_some()
        && verifier_report_exists
        && lowered.contains("couldn't find cache for allenai/c4")
        && lowered.contains("couldn't be found on the hugging face hub")
    {
        (
            "infrastructure_network".to_string(),
            "the verifier's external C4 fixture download failed and datasets fell back to an incompatible cached shard before exercising the submitted compression scripts".to_string(),
        )
    } else if task_name.contains("large-scale-text-editing")
        && reward_value.is_some()
        && verifier_report_exists
        && lowered.contains("timed out after 600 seconds")
        && VIM_EXIT_RE.is_match(&audit_edge_lower)
        && audit_edge_lower.contains("byte-for-byte match")
    {
        (
            "environment_timing_sensitive".to_string(),
            "the unchanged Vim transformation completed and matched byte-for-byte during agent validation, but verifier's fixed 600 second subprocess deadline expired under contended pure TCG".to_string(),
        )
    } else if reward_value.is_some()
        && lowered.contains("source: not found")
        && lowered.contains("uvx: not found")
        && lowered.contains("/tests/test.sh")
    {
        (
            "environment_shell_mismatch".to_string(),
            "legacy direct-runc adapter used POSIX sh for Harbor's Bash main-service contract, so the verifier bootstrap could not source uv's environment".to_string(),
        )
    } else if reward_value.is_some()
        && verifier_report_exists
        && lowered.contains("failed to resolve 'localhost'")
    {
        (
            "infrastructure_network".to_string(),
            "legacy direct-runc environment omitted Docker's runtime /etc/hosts mapping, so the verifier could not resolve localhost".to_string(),
        )
    } else if lowered.contains("rewardfilenotfounderror")
        && reward_value.is_none()
        && !verifier_report_exists
        && verifier_elapsed.is_some_and(|e| e >= 600.0)
        && DOWNLOADING_LINE_RE.is_match(verifier_last_line)
    {
        (
            "infrastructure_network".to_string(),
            "verifier dependency bootstrap spent at least ten minutes and ended mid-download without a test report or reward".to_string(),
        )
    } else if lowered.contains("rewardfilenotfounderror")
        && reward_value.is_none()
        && !verifier_report_exists
        && verifier_elapsed.is_some_and(|e| e >= 600.0)
        && PYTEST_STARTED_RE.is_match(&verifier_text)
    {
        (
            "infrastructure_verifier_stall".to_string(),
            "verifier dependency bootstrap completed and pytest started, but the pure-TCG run ended without a test report or reward".to_string(),
        )
    } else if has_network_marker && (reward_value.is_none() || !verifier_report_exists) {
        (
            "infrastructure_network".to_string(),
            "verifier dependency bootstrap failed before a test report existed".to_string(),
        )
    } else if has_api_marker && reward_value.is_none() {
        (
            "infrastructure_api".to_string(),
            "model gateway or inference scheduler failed transiently".to_string(),
        )
    } else if lowered.contains("rewardfilenotfounderror")
        && reward_value.is_none()
        && !verifier_report_exists
        && verifier_elapsed.is_some_and(|e| e >= 600.0 && !(890.0..=930.0).contains(&e))
    {
        (
            "infrastructure_verifier_stall".to_string(),
            "verifier bootstrap or test execution ran for at least ten minutes without a test report or reward and without a proven network error".to_string(),
        )
    } else if lowered.contains("prompttoolongerror") {
        (
            "harness_context_limit".to_string(),
            "the harness requested more input-plus-completion tokens than the physical provider context window; correct request budgeting or context management before retrying".to_string(),
        )
    } else if lowered.contains("rewardfilenotfounderror")
        && verifier_elapsed.is_some_and(|e| (890.0..=930.0).contains(&e))
    {
        (
            "infrastructure_timeout".to_string(),
            "environment exec hit its legacy 900 second inner watchdog".to_string(),
        )
    } else if task_name.contains("cancel-async-tasks") && CANCEL_ASYNC_RE.is_match(&verifier_text) {
        (
            "environment_timing_sensitive".to_string(),
            "fixed 500ms signal fired before Python started under pure TCG".to_string(),
        )
    } else if served_models.is_empty() {
        (
            "routing_unverified".to_string(),
            "no audited model dispatch record was persisted".to_string(),
        )
    } else if reward_value.is_some()
        && agent_metadata
            .and_then(|m| m.get("exit_reason"))
            .and_then(Value::as_str)
            == Some("no_progress")
    {
        (
            "model_timeout".to_string(),
            "agent exhausted the repeated-progress recovery budget before producing a verifier-passing artifact".to_string(),
        )
    } else if reward_value.is_some() {
        (
            "model_semantic".to_string(),
            "verifier ran and returned a non-passing reward".to_string(),
        )
    } else if lowered.contains("verifiertimeouterror") && !verifier_stdout_exists {
        (
            "infrastructure_verifier_stall".to_string(),
            "verifier reached the outer phase deadline without producing its redirected stdout; retry at the normal budget instead of assuming that a longer model or verifier budget changes the score".to_string(),
        )
    } else if lowered.contains("verifiertimeouterror") {
        (
            "infrastructure_timeout".to_string(),
            "verifier exceeded the local backend time budget".to_string(),
        )
    } else {
        let fallback_reason = if exception_type.is_empty() {
            "trial completed without a numeric reward".to_string()
        } else {
            exception_type.clone()
        };
        ("harness_error".to_string(), fallback_reason)
    };

    let mut underlying_classification: Option<String> = None;
    let profile_id = configured_profile
        .and_then(|p| p.get("profile_id"))
        .and_then(Value::as_str);
    let credential_boundary = configured_profile
        .and_then(|p| p.get("credential_boundary"))
        .and_then(Value::as_str);

    let agent_version_str = agent_info
        .and_then(|a| a.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let legacy_timeout_cleanup_bug = agent_version_str == "1.0.1"
        && dispatch_audit.persistent_bash_timeouts > 0
        && profile_id == Some("deepseek-minimal");
    if legacy_timeout_cleanup_bug
        && !matches!(
            classification.as_str(),
            "privacy_violation"
                | "routing_violation"
                | "infrastructure_cancelled"
                | "infrastructure_operator_terminated"
        )
    {
        underlying_classification = Some(classification);
        classification = "harness_timeout_process_leak".to_string();
        reason = "DeepSeek Minimal host agent 1.0.1 reset only the persistent Bash leader after a command deadline; foreground descendants in the same guest process group could continue mutating the workspace, so this trial is invalid and must be regenerated with fixed process-group cleanup".to_string();
    }

    let mut score_validity_issues: Vec<String> = Vec::new();
    if reward_value.is_none() {
        score_validity_issues.push("missing_or_invalid_binary_reward".to_string());
    }
    if verifier_elapsed.is_none_or(|e| e < 0.0) {
        score_validity_issues.push("verifier_not_completed".to_string());
    }
    if exception_nonempty && exception_type != "AgentTimeoutError" {
        score_validity_issues.push("unresolved_execution_exception".to_string());
    }
    if VALID_SCORE_LABELS.contains(&classification.as_str()) && !score_validity_issues.is_empty() {
        underlying_classification = Some(classification);
        classification = "harness_invalid_result".to_string();
        reason = score_validity_issues.join("; ");
    }

    let runtime_provenance = match (agent_config, environment_config) {
        (Some(ac), Some(ec)) if !ac.is_empty() && !ec.is_empty() => {
            let prov_obj = json!({
                "timeout_multiplier": trial_config.and_then(|c| c.get("timeout_multiplier")).cloned().unwrap_or(Value::Null),
                "agent_timeout_multiplier": trial_config.and_then(|c| c.get("agent_timeout_multiplier")).cloned().unwrap_or(Value::Null),
                "verifier_timeout_multiplier": trial_config.and_then(|c| c.get("verifier_timeout_multiplier")).cloned().unwrap_or(Value::Null),
                "agent": Value::Object(ac.clone()),
                "environment": Value::Object(ec.clone()),
                "verifier": trial_config.and_then(|c| c.get("verifier")).cloned().unwrap_or(Value::Null),
                "agent_setup_timeout_multiplier": trial_config.and_then(|c| c.get("agent_setup_timeout_multiplier")).cloned().unwrap_or(Value::Null),
                "environment_build_timeout_multiplier": trial_config.and_then(|c| c.get("environment_build_timeout_multiplier")).cloned().unwrap_or(Value::Null),
            });
            let canonical = canonicalize_json(&prov_obj);
            let encoded = serde_json::to_string(&canonical).unwrap_or_default();
            let mut hasher = Sha256::new();
            hasher.update(encoded.as_bytes());
            Some(hex::encode(hasher.finalize()))
        }
        _ => None,
    };

    let parent_name = trial_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let task_out = if task_name.is_empty() {
        "unknown"
    } else {
        task_name
    };

    let get_opt = |m: Option<&Map<String, Value>>, k: &str| -> Value {
        m.and_then(|o| o.get(k)).cloned().unwrap_or(Value::Null)
    };

    let mut obj = Map::new();
    obj.insert("trial".into(), json!(trial_name));
    obj.insert("task".into(), json!(task_out));
    obj.insert("source".into(), json!(trial_dir.to_string_lossy()));
    obj.insert("reward".into(), json!(reward_value));
    obj.insert("score_validity_issues".into(), json!(score_validity_issues));
    obj.insert("runtime_provenance".into(), json!(runtime_provenance));
    obj.insert(
        "result_dependent_retry".into(),
        json!(parent_name.contains("-diagnostic-retry-")),
    );
    obj.insert("classification".into(), json!(classification));
    obj.insert(
        "underlying_classification".into(),
        json!(underlying_classification),
    );
    obj.insert("reason".into(), json!(reason));
    obj.insert(
        "exception_type".into(),
        if exception_type.is_empty() {
            Value::Null
        } else {
            Value::String(exception_type)
        },
    );
    obj.insert(
        "agent_elapsed_sec".into(),
        json!(agent_elapsed.map(|e| round_ties_even(e, 3))),
    );
    obj.insert(
        "verifier_elapsed_sec".into(),
        json!(verifier_elapsed.map(|e| round_ties_even(e, 3))),
    );
    obj.insert("served_models".into(), json!(served_models));
    obj.insert("raw_reasoning_records".into(), json!(raw_reasoning));
    obj.insert("dispatches".into(), json!(dispatch_audit.dispatches));
    obj.insert(
        "dispatch_429_retries".into(),
        json!(dispatch_audit.retries_429),
    );
    obj.insert(
        "max_dispatch_429_retries".into(),
        json!(dispatch_audit.max_retries_429),
    );
    obj.insert(
        "dispatch_slot_wait_cycles".into(),
        json!(dispatch_audit.slot_wait_cycles),
    );
    obj.insert(
        "dispatch_upstream_429_retries".into(),
        json!(dispatch_audit.upstream_429_retries),
    );
    obj.insert(
        "dispatch_gate_wait_sec".into(),
        json!(round_ties_even(
            dispatch_audit.gate_wait_ms as f64 / 1000.0,
            3
        )),
    );
    obj.insert(
        "persistent_bash_timeouts".into(),
        json!(dispatch_audit.persistent_bash_timeouts),
    );
    obj.insert(
        "maximum_assistant_tool_calls".into(),
        json!(dispatch_audit.maximum_assistant_tool_calls),
    );
    obj.insert(
        "agent_exit_reason".into(),
        get_opt(agent_metadata, "exit_reason"),
    );
    obj.insert("agent_rounds".into(), get_opt(agent_metadata, "rounds"));
    obj.insert(
        "agent_command_count".into(),
        get_opt(agent_metadata, "command_count"),
    );
    obj.insert(
        "agent_recovery_count".into(),
        get_opt(agent_metadata, "recovery_count"),
    );
    obj.insert(
        "agent_context_checkpoint_count".into(),
        get_opt(agent_metadata, "context_checkpoint_count"),
    );
    obj.insert(
        "agent_validation_reuse_count".into(),
        get_opt(agent_metadata, "validation_reuse_count"),
    );
    obj.insert(
        "agent_timeout_multiplier".into(),
        json!(agent_timeout_multiplier),
    );
    obj.insert(
        "verifier_timeout_multiplier".into(),
        json!(verifier_timeout_multiplier),
    );
    obj.insert("agent_name".into(), get_opt(agent_info, "name"));
    obj.insert("agent_version".into(), get_opt(agent_info, "version"));
    obj.insert("harness_profile".into(), json!(profile_id));
    obj.insert("credential_boundary".into(), json!(credential_boundary));
    obj.insert(
        "configured_model".into(),
        get_opt(agent_config, "model_name"),
    );
    obj.insert(
        "reasoning_effort".into(),
        get_opt(agent_kwargs, "reasoning_effort"),
    );
    obj.insert("temperature".into(), get_opt(agent_kwargs, "temperature"));
    obj.insert("top_p".into(), get_opt(agent_kwargs, "top_p"));
    obj.insert("max_rounds".into(), get_opt(agent_kwargs, "max_rounds"));
    obj.insert(
        "context_checkpoint_tokens".into(),
        get_opt(agent_kwargs, "context_checkpoint_tokens"),
    );
    obj.insert(
        "max_output_tokens".into(),
        get_opt(agent_kwargs, "max_output_tokens"),
    );
    obj.insert(
        "context_window_tokens".into(),
        get_opt(agent_kwargs, "context_window_tokens"),
    );
    obj.insert(
        "environment_import_path".into(),
        get_opt(environment_config, "import_path"),
    );
    obj.insert(
        "base_disk_sha256".into(),
        get_opt(environment_kwargs, "base_disk_sha256"),
    );
    obj.insert("task_checksum".into(), get_opt(trial_obj, "task_checksum"));
    obj.insert(
        "input_tokens".into(),
        get_opt(agent_result, "n_input_tokens"),
    );
    obj.insert(
        "output_tokens".into(),
        get_opt(agent_result, "n_output_tokens"),
    );
    obj.insert("failure_signatures".into(), json!(failure_signatures));
    obj.insert(
        "operator_control".into(),
        json!(operator_control.map(|ctrl| json!({
            "action": ctrl.get("action").cloned().unwrap_or(Value::Null),
            "cause": ctrl.get("cause").cloned().unwrap_or(Value::Null),
        }))),
    );
    let mut result = Value::Object(obj);
    let attr = root_cause_attribution(&result);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("attribution".to_string(), attr);
    }
    result
}

fn profile_provenance_defaults(profile: &Value) -> Value {
    let mut defaults = Map::new();
    defaults.insert(
        "expected_agent_name".to_string(),
        profile.get("agent_name").cloned().unwrap_or(Value::Null),
    );
    defaults.insert(
        "expected_agent_version".to_string(),
        profile.get("agent_version").cloned().unwrap_or(Value::Null),
    );
    defaults.insert("expected_reasoning_effort".to_string(), json!("max"));
    defaults.insert(
        "expected_environment_import_path".to_string(),
        json!("rootless_vm.harbor_environment:RootlessQemuEnvironment"),
    );
    if profile.get("host_dispatch").and_then(Value::as_bool) == Some(true) {
        defaults.insert("expected_temperature".to_string(), json!(1.0));
        defaults.insert("expected_top_p".to_string(), json!(0.95));
        defaults.insert(
            "expected_max_rounds".to_string(),
            profile
                .get("default_max_rounds")
                .cloned()
                .unwrap_or(Value::Null),
        );
        defaults.insert(
            "expected_max_output_tokens".to_string(),
            profile
                .get("default_max_output_tokens")
                .cloned()
                .unwrap_or(Value::Null),
        );
        defaults.insert(
            "expected_context_window_tokens".to_string(),
            profile
                .get("default_context_window_tokens")
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    if profile.get("profile_id").and_then(Value::as_str) == Some("tofu") {
        defaults.insert(
            "expected_context_checkpoint_tokens".to_string(),
            profile
                .get("default_context_checkpoint_tokens")
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    Value::Object(defaults)
}

fn agent_version_score_compatible(row: &Value, expected_version: &str) -> bool {
    let actual_version = row
        .get("agent_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if actual_version == expected_version {
        return true;
    }
    expected_version == "1.0.2"
        && actual_version == "1.0.1"
        && row.get("harness_profile").and_then(Value::as_str) == Some("deepseek-minimal")
        && value_as_int_or_zero(row.get("dispatches")) > 0
        && value_as_int_or_zero(row.get("persistent_bash_timeouts")) == 0
        && value_as_int_or_zero(row.get("maximum_assistant_tool_calls")) < 16
}

fn provenance_mismatches(
    row: &Value,
    expected_args: &Map<String, Value>,
    profile_defaults: &Map<String, Value>,
) -> Vec<String> {
    let mut mismatches = Vec::new();
    for &(argument, field) in PROVENANCE_REQUIREMENTS {
        let expected = expected_args
            .get(argument)
            .filter(|v| !v.is_null())
            .or_else(|| profile_defaults.get(argument).filter(|v| !v.is_null()));
        let Some(expected_val) = expected else {
            continue;
        };
        let actual_val = row.get(field).unwrap_or(&Value::Null);
        if field == "agent_version" {
            let expected_str = match expected_val {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if agent_version_score_compatible(row, &expected_str) {
                continue;
            }
        }
        if !py_eq(actual_val, expected_val) {
            mismatches.push(format!(
                "{field}: expected {}, found {}",
                py_repr_val(expected_val),
                py_repr_val(actual_val)
            ));
        }
    }
    mismatches
}

fn task_checksum_mismatch(row: &Value, expected_checksums: &Map<String, Value>) -> Option<String> {
    let task = row.get("task").and_then(Value::as_str)?;
    let expected = expected_checksums.get(task)?;
    let actual = row.get("task_checksum").unwrap_or(&Value::Null);
    if py_eq(actual, expected) {
        None
    } else {
        Some(format!(
            "task_checksum: expected {}, found {}",
            py_repr_val(expected),
            py_repr_val(actual)
        ))
    }
}

fn compatible_legacy_agent_trial_count(
    rows: &[&Value],
    expected_agent_version: Option<&str>,
) -> usize {
    let Some(expected) = expected_agent_version else {
        return 0;
    };
    rows.iter()
        .filter(|row| {
            let actual = row
                .get("agent_version")
                .and_then(Value::as_str)
                .unwrap_or("");
            actual != expected && agent_version_score_compatible(row, expected)
        })
        .count()
}

fn load_observations(
    job_paths: &[String],
    expected_model: &str,
    profiles: &[Value],
) -> RpcResult<Vec<Value>> {
    let mut observations = Vec::new();
    let mut resolved_jobs = HashSet::new();
    for job_value in job_paths {
        let job = fs::canonicalize(Path::new(job_value)).map_err(|e| {
            RpcError::file_not_found(format!("job directory not found ({job_value}): {e}"))
        })?;
        if !resolved_jobs.insert(job.clone()) {
            return Err(RpcError::value_error(format!(
                "duplicate job directory: {}",
                job.display()
            )));
        }
        let mut trial_dirs: Vec<PathBuf> = fs::read_dir(&job)
            .map_err(|e| RpcError::os_error(format!("failed to read job dir: {e}")))?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.join("result.json").is_file())
            .collect();
        trial_dirs.sort();
        for trial_dir in trial_dirs {
            let result_path = trial_dir.join("result.json");
            let Ok(raw) = fs::read_to_string(&result_path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Some(obj) = value.as_object() else {
                continue;
            };
            if !obj.contains_key("task_name") {
                continue;
            }
            let identifier = obj
                .get("config")
                .and_then(Value::as_object)
                .and_then(|c| c.get("agent"))
                .and_then(Value::as_object)
                .and_then(|a| a.get("name"))
                .and_then(Value::as_str)
                .or_else(|| {
                    obj.get("agent_info")
                        .and_then(Value::as_object)
                        .and_then(|a| a.get("name"))
                        .and_then(Value::as_str)
                });
            let configured_profile = find_profile_for_agent(profiles, identifier);
            observations.push(classify_trial(
                &value,
                &trial_dir,
                expected_model,
                configured_profile,
            ));
        }
    }
    Ok(observations)
}

fn analyze(observations: &[Value], expected_model: &str) -> Value {
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut root_causes: BTreeMap<String, i64> = BTreeMap::new();
    let mut harness_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut routed_count: usize = 0;
    let mut exact_route_count: usize = 0;
    let mut raw_reasoning_sum: i64 = 0;
    let mut dispatches_sum: i64 = 0;
    let mut retries_429_sum: i64 = 0;
    let mut slot_wait_sum: i64 = 0;
    let mut upstream_429_sum: i64 = 0;
    let mut max_429: i64 = 0;
    let mut gate_wait_sec_sum: f64 = 0.0;

    for row in observations {
        let label = row
            .get("classification")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        *counts.entry(label).or_insert(0) += 1;
        let layer = row
            .get("attribution")
            .and_then(Value::as_object)
            .and_then(|a| a.get("layer"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        *root_causes.entry(layer).or_insert(0) += 1;
        let harness = row
            .get("harness_profile")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        *harness_counts.entry(harness).or_insert(0) += 1;

        if let Some(models) = row.get("served_models").and_then(Value::as_array) {
            if !models.is_empty() {
                routed_count += 1;
                if models.len() == 1 && models[0].as_str() == Some(expected_model) {
                    exact_route_count += 1;
                }
            }
        }
        raw_reasoning_sum += value_as_int_or_zero(row.get("raw_reasoning_records"));
        dispatches_sum += value_as_int_or_zero(row.get("dispatches"));
        retries_429_sum += value_as_int_or_zero(row.get("dispatch_429_retries"));
        slot_wait_sum += value_as_int_or_zero(row.get("dispatch_slot_wait_cycles"));
        upstream_429_sum += value_as_int_or_zero(row.get("dispatch_upstream_429_retries"));
        max_429 = max_429.max(value_as_int_or_zero(row.get("max_dispatch_429_retries")));
        gate_wait_sec_sum += row
            .get("dispatch_gate_wait_sec")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
    }

    let mismatched_routes = routed_count - exact_route_count;
    let audited_routes_pure = routed_count > 0 && mismatched_routes == 0;
    let route_pure =
        !observations.is_empty() && routed_count == observations.len() && audited_routes_pure;

    json!({
        "trials": observations.len(),
        "classifications": counts,
        "root_cause_layers": root_causes,
        "harnesses": harness_counts,
        "audited_route_trials": routed_count,
        "exact_route_trials": exact_route_count,
        "unaudited_route_trials": observations.len() - routed_count,
        "mismatched_route_trials": mismatched_routes,
        "audited_routes_pure": audited_routes_pure,
        "route_pure": route_pure,
        "raw_reasoning_records": raw_reasoning_sum,
        "provider_dispatches": dispatches_sum,
        "provider_429_retries": retries_429_sum,
        "local_slot_wait_cycles": slot_wait_sum,
        "upstream_429_retries": upstream_429_sum,
        "max_dispatch_429_retries": max_429,
        "dispatch_gate_wait_sec": round_ties_even(gate_wait_sec_sum, 3),
        "details": observations,
    })
}

fn score(payload: &Value) -> RpcResult<Value> {
    let expected_tasks = payload
        .get("expected_tasks")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let expected_attempts = payload
        .get("expected_attempts")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let task_count = payload
        .get("task_count")
        .and_then(Value::as_i64)
        .unwrap_or(89);
    if expected_tasks < 1 || expected_attempts < 1 {
        return Err(RpcError::value_error(
            "expected task and attempt counts must be positive",
        ));
    }
    let expected_names: Option<HashSet<String>> = payload
        .get("expected_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        });
    if let Some(ref names) = expected_names {
        if names.len() as i64 != expected_tasks {
            return Err(RpcError::value_error(
                "expected task count does not match the pinned dataset checkout",
            ));
        }
    }
    let expected_checksums = payload
        .get("expected_checksums")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_args = payload
        .get("expected_args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let profile_defaults = payload
        .get("profile_defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_agent_version = payload
        .get("expected_agent_version")
        .and_then(Value::as_str);
    let observations = payload
        .get("observations")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("observations must be an array"))?;

    let mut tasks: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    let mut invalid_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut provenance_violations: BTreeMap<String, i64> = BTreeMap::new();
    let mut raw_reward = 0.0_f64;

    for row in observations {
        raw_reward += row.get("reward").and_then(Value::as_f64).unwrap_or(0.0);
        let cls = row
            .get("classification")
            .and_then(Value::as_str)
            .unwrap_or("");
        if VALID_SCORE_LABELS.contains(&cls) {
            let mismatches = provenance_mismatches(row, &expected_args, &profile_defaults);
            let task_mismatch = task_checksum_mismatch(row, &expected_checksums);
            if task_mismatch.is_some() || !mismatches.is_empty() {
                let label = if task_mismatch.is_some() {
                    "task_provenance_violation"
                } else {
                    "harness_provenance_violation"
                };
                *invalid_counts.entry(label.to_string()).or_insert(0) += 1;
                for m in mismatches {
                    *provenance_violations.entry(m).or_insert(0) += 1;
                }
                if let Some(tm) = task_mismatch {
                    *provenance_violations.entry(tm).or_insert(0) += 1;
                }
            } else {
                let task = row
                    .get("task")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                tasks.entry(task).or_default().push(row);
            }
        } else {
            *invalid_counts.entry(cls.to_string()).or_insert(0) += 1;
        }
    }

    let valid_rows: Vec<&Value> = tasks
        .values()
        .flat_map(|rows| rows.iter().copied())
        .collect();
    let valid_trials = valid_rows.len() as i64;
    let valid_reward: f64 = valid_rows
        .iter()
        .map(|row| row.get("reward").and_then(Value::as_f64).unwrap_or(0.0))
        .sum();
    let expected_trials = expected_tasks * expected_attempts;

    let mut surplus: BTreeMap<String, i64> = BTreeMap::new();
    for (name, rows) in &tasks {
        if rows.len() as i64 > expected_attempts {
            surplus.insert(name.clone(), rows.len() as i64 - expected_attempts);
        }
    }
    let unexpected_tasks: Vec<String> = match &expected_names {
        Some(exp) => tasks
            .keys()
            .filter(|k| !exp.contains(*k))
            .cloned()
            .collect(),
        None => Vec::new(),
    };

    let mut task_checksum_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (name, rows) in &tasks {
        for row in rows {
            if let Some(cs) = row.get("task_checksum").and_then(Value::as_str) {
                if !cs.is_empty() {
                    task_checksum_sets
                        .entry(name.clone())
                        .or_default()
                        .insert(cs.to_string());
                }
            }
        }
    }
    let mut task_checksum_conflicts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, set) in task_checksum_sets {
        if set.len() > 1 {
            task_checksum_conflicts.insert(name, set.into_iter().collect());
        }
    }

    let tasks_key_set: HashSet<String> = tasks.keys().cloned().collect();
    let coverage_complete = tasks.len() as i64 == expected_tasks
        && tasks.values().all(|r| r.len() as i64 == expected_attempts)
        && unexpected_tasks.is_empty()
        && task_checksum_conflicts.is_empty()
        && expected_names
            .as_ref()
            .is_none_or(|exp| tasks_key_set == *exp);

    let mut non_null_profiles: HashSet<String> = HashSet::new();
    let mut has_null_profile = false;
    let mut any_result_dependent_retry = false;
    for row in observations {
        match row.get("runtime_provenance").and_then(Value::as_str) {
            Some(s) => {
                non_null_profiles.insert(s.to_string());
            }
            None => {
                has_null_profile = true;
            }
        }
        if row
            .get("result_dependent_retry")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            any_result_dependent_retry = true;
        }
    }

    let mut diagnostic_reasons = vec!["legacy_attempt_history_not_attested".to_string()];
    let canonical_contract = expected_tasks == task_count
        && expected_attempts == LEADERBOARD_MINIMUM_ATTEMPTS
        && expected_checksums.len() as i64 == task_count;
    if !canonical_contract {
        diagnostic_reasons.push("canonical_89x5_task_lock_required".to_string());
    }
    let has_mixed_prov = non_null_profiles.len() > 1;
    if has_mixed_prov {
        diagnostic_reasons.push("mixed_runtime_provenance".to_string());
    }
    if has_null_profile {
        diagnostic_reasons.push("missing_runtime_provenance".to_string());
    }
    let has_excluded_or_retry = !invalid_counts.is_empty() || any_result_dependent_retry;
    if has_excluded_or_retry {
        diagnostic_reasons.push("excluded_or_result_dependent_retry_cohort".to_string());
    }
    if !coverage_complete {
        diagnostic_reasons.push("incomplete_exact_coverage".to_string());
    }

    let mut per_task = Map::new();
    for (name, rows) in &tasks {
        let mean = if rows.is_empty() {
            Value::Null
        } else {
            let sum: f64 = rows
                .iter()
                .map(|r| r.get("reward").and_then(Value::as_f64).unwrap_or(0.0))
                .sum();
            json!(sum / rows.len() as f64)
        };
        per_task.insert(
            name.clone(),
            json!({
                "valid_attempts": rows.len(),
                "mean": mean,
            }),
        );
    }

    let raw_score_pct = if observations.is_empty() {
        Value::Null
    } else {
        json!(100.0 * raw_reward / observations.len() as f64)
    };
    let provisional_pct = if valid_trials > 0 {
        json!(100.0 * valid_reward / valid_trials as f64)
    } else {
        Value::Null
    };
    let score_pct = if coverage_complete && !has_mixed_prov && !has_excluded_or_retry {
        json!(100.0 * valid_reward / expected_trials as f64)
    } else {
        Value::Null
    };

    Ok(json!({
        "evaluation_mode": if expected_attempts >= LEADERBOARD_MINIMUM_ATTEMPTS { "diagnostic" } else { "smoke" },
        "leaderboard_minimum_attempts": LEADERBOARD_MINIMUM_ATTEMPTS,
        "leaderboard_attempt_contract_met": expected_attempts == LEADERBOARD_MINIMUM_ATTEMPTS,
        "diagnostic_reasons": diagnostic_reasons,
        "formal_score_percent": Value::Null,
        "observed_trials": observations.len(),
        "raw_score_percent": raw_score_pct,
        "valid_trials": valid_trials,
        "expected_trials": expected_trials,
        "coverage_complete": coverage_complete,
        "surplus_valid_trials": surplus,
        "unexpected_tasks": unexpected_tasks,
        "task_checksum_conflicts": task_checksum_conflicts,
        "provenance_violations": provenance_violations,
        "compatible_legacy_agent_trials": compatible_legacy_agent_trial_count(&valid_rows, expected_agent_version),
        "provisional_valid_score_percent": provisional_pct,
        "score_percent": score_pct,
        "invalid_trials": invalid_counts,
        "per_task": Value::Object(per_task),
    }))
}

fn build_retry_plan(payload: &Value) -> RpcResult<Value> {
    let expected_attempts = payload
        .get("expected_attempts")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if expected_attempts < 1 {
        return Err(RpcError::value_error(
            "expected attempt count must be positive",
        ));
    }
    let expected_tasks = payload
        .get("expected_tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("expected_tasks must be an array"))?;
    let expected_checksums = payload
        .get("expected_checksums")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_args = payload
        .get("expected_args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let profile_defaults = payload
        .get("profile_defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_agent_version = payload
        .get("expected_agent_version")
        .and_then(Value::as_str);
    let observations = payload
        .get("observations")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("observations must be an array"))?;

    let mut tasks_by_name: BTreeMap<String, f64> = BTreeMap::new();
    for t in expected_tasks {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        let vt = t
            .get("verifier_timeout_sec")
            .and_then(Value::as_f64)
            .unwrap_or(900.0);
        tasks_by_name.insert(format!("terminal-bench/{name}"), vt);
    }

    let mut valid_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut invalid_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut provenance_violations: BTreeMap<String, i64> = BTreeMap::new();
    let mut invalid_by_task: HashMap<String, HashSet<String>> = HashMap::new();
    let mut unscored_agent_timeout_tasks: HashSet<String> = HashSet::new();
    let mut compatible_legacy_rows: Vec<&Value> = Vec::new();

    for row in observations {
        let cls = row
            .get("classification")
            .and_then(Value::as_str)
            .unwrap_or("");
        let task = row
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if VALID_SCORE_LABELS.contains(&cls) {
            let mismatches = provenance_mismatches(row, &expected_args, &profile_defaults);
            let task_mismatch = task_checksum_mismatch(row, &expected_checksums);
            if task_mismatch.is_some() || !mismatches.is_empty() {
                let label = if task_mismatch.is_some() {
                    "task_provenance_violation"
                } else {
                    "harness_provenance_violation"
                };
                *invalid_counts.entry(label.to_string()).or_insert(0) += 1;
                invalid_by_task
                    .entry(task)
                    .or_default()
                    .insert(label.to_string());
                for m in mismatches {
                    *provenance_violations.entry(m).or_insert(0) += 1;
                }
                if let Some(tm) = task_mismatch {
                    *provenance_violations.entry(tm).or_insert(0) += 1;
                }
            } else {
                *valid_counts.entry(task).or_insert(0) += 1;
                compatible_legacy_rows.push(row);
            }
        } else {
            *invalid_counts.entry(cls.to_string()).or_insert(0) += 1;
            let set = invalid_by_task.entry(task.clone()).or_default();
            set.insert(cls.to_string());
            if let Some(underlying) = row
                .get("underlying_classification")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                set.insert(underlying.to_string());
            }
            if cls == "infrastructure_timeout"
                && row
                    .get("exception_type")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case("agenttimeouterror"))
            {
                unscored_agent_timeout_tasks.insert(task);
            }
        }
    }

    let unexpected_tasks: Vec<String> = valid_counts
        .keys()
        .filter(|k| !tasks_by_name.contains_key(*k))
        .cloned()
        .collect();
    let mut surplus: BTreeMap<String, i64> = BTreeMap::new();
    for (name, &count) in &valid_counts {
        if tasks_by_name.contains_key(name) && count > expected_attempts {
            surplus.insert(name.clone(), count - expected_attempts);
        }
    }

    let mut grouped: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for name in tasks_by_name.keys() {
        let missing = (expected_attempts - valid_counts.get(name).copied().unwrap_or(0)).max(0);
        if missing > 0 {
            grouped.entry(missing).or_default().push(name.clone());
        }
    }

    let timeout_cleanup_nested: HashSet<&str> = [
        "terminal-bench/install-windows-3.11",
        "terminal-bench/qemu-alpine-ssh",
        "terminal-bench/qemu-startup",
    ]
    .into_iter()
    .collect();

    let mut profile_groups: BTreeMap<(String, i64), Vec<String>> = BTreeMap::new();
    for (&attempts, names) in &grouped {
        for name in names {
            let empty_set = HashSet::new();
            let labels = invalid_by_task.get(name).unwrap_or(&empty_set);
            let profile = if labels.contains("environment_nested_emulation")
                || (labels.contains("harness_timeout_process_leak")
                    && timeout_cleanup_nested.contains(name.as_str()))
            {
                "nested_emulation"
            } else if name == "terminal-bench/cancel-async-tasks"
                && labels.contains("environment_timing_sensitive")
            {
                "tcg_clock_calibrated"
            } else if labels.contains("environment_timing_sensitive")
                || labels.contains("environment_dispatch_contention")
                || unscored_agent_timeout_tasks.contains(name)
            {
                "tcg_low_load"
            } else if labels.contains("infrastructure_timeout")
                || labels.contains("infrastructure_verifier_stall")
            {
                "verifier_heavy"
            } else {
                "standard"
            };
            profile_groups
                .entry((profile.to_string(), attempts))
                .or_default()
                .push(name.clone());
        }
    }

    let mut retry_profiles: Vec<Value> = Vec::new();
    for ((profile, attempts), names) in profile_groups {
        let (agent_mult, base_ver_mult, max_trials, agent_conc, vts): (
            i64,
            i64,
            i64,
            i64,
            Option<i64>,
        ) = match profile.as_str() {
            "verifier_heavy" => (4, 8, 8, 8, None),
            "tcg_low_load" => (8, 8, 2, 2, None),
            "tcg_clock_calibrated" => (8, 8, 1, 1, Some(0)),
            "nested_emulation" => (16, 16, 1, 1, None),
            _ => (4, 4, 32, 16, None),
        };
        let max_verifier_timeout = names
            .iter()
            .filter_map(|n| tasks_by_name.get(n).copied())
            .fold(1.0_f64, f64::max);
        let safe_multiplier = ((86400.0 / max_verifier_timeout).floor() as i64).max(1);
        let ver_mult = base_ver_mult.min(safe_multiplier);
        let mut entry = json!({
            "profile": profile,
            "attempts": attempts,
            "tasks": names,
            "agent_timeout_multiplier": agent_mult,
            "verifier_timeout_multiplier": ver_mult,
            "max_concurrent_trials": max_trials,
            "agent_concurrency": agent_conc,
        });
        if let (Some(shift), Some(obj)) = (vts, entry.as_object_mut()) {
            obj.insert("virtual_time_shift".to_string(), json!(shift));
        }
        retry_profiles.push(entry);
    }

    let valid_total: i64 = valid_counts.values().sum();
    let missing_total: i64 = grouped
        .iter()
        .map(|(&attempts, names)| attempts * names.len() as i64)
        .sum();
    let retry_groups: Vec<Value> = grouped
        .iter()
        .map(|(&attempts, names)| json!({"attempts": attempts, "tasks": names}))
        .collect();

    Ok(json!({
        "complete": grouped.is_empty() && surplus.is_empty() && unexpected_tasks.is_empty(),
        "evaluation_mode": "diagnostic",
        "diagnostic_reasons": ["result_dependent_retry_plan"],
        "expected_attempts": expected_attempts,
        "valid_trials": valid_total,
        "missing_valid_trials": missing_total,
        "retry_groups": retry_groups,
        "retry_profiles": retry_profiles,
        "surplus_valid_trials": surplus,
        "unexpected_tasks": unexpected_tasks,
        "invalid_trials": invalid_counts,
        "provenance_violations": provenance_violations,
        "compatible_legacy_agent_trials": compatible_legacy_agent_trial_count(&compatible_legacy_rows, expected_agent_version),
    }))
}

fn load_retry_template(template_path_str: &str, expected_model: &str) -> RpcResult<Value> {
    let template_path = fs::canonicalize(Path::new(template_path_str)).map_err(|e| {
        RpcError::file_not_found(format!("template not found ({template_path_str}): {e}"))
    })?;
    let raw = fs::read_to_string(&template_path).map_err(|e| {
        RpcError::os_error(format!("failed to read {}: {e}", template_path.display()))
    })?;
    let template: Value = serde_json::from_str(&raw).map_err(|_| {
        RpcError::value_error(format!(
            "invalid Harbor template JSON: {}",
            template_path.display()
        ))
    })?;
    let Some(obj) = template.as_object() else {
        return Err(RpcError::value_error(
            "Harbor retry template must be a JSON object",
        ));
    };
    let agents = obj.get("agents").and_then(Value::as_array);
    let Some(agents) = agents else {
        return Err(RpcError::value_error(
            "Harbor retry template must configure exactly one agent",
        ));
    };
    if agents.len() != 1 {
        return Err(RpcError::value_error(
            "Harbor retry template must configure exactly one agent",
        ));
    }
    let Some(agent) = agents[0].as_object() else {
        return Err(RpcError::value_error(
            "Harbor retry template model differs from the score contract",
        ));
    };
    if agent.get("model_name").and_then(Value::as_str) != Some(expected_model) {
        return Err(RpcError::value_error(
            "Harbor retry template model differs from the score contract",
        ));
    }
    let trial_conc =
        obj.get("n_concurrent_trials")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    let Some(trial_conc) = trial_conc.filter(|&c| c >= 1) else {
        return Err(RpcError::value_error(
            "Harbor retry template has invalid trial concurrency",
        ));
    };
    let agent_conc =
        agent
            .get("n_concurrent")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    if !agent_conc.is_some_and(|c| (1..=trial_conc).contains(&c)) {
        return Err(RpcError::value_error(
            "Harbor retry template has invalid agent concurrency",
        ));
    }
    let has_env_kwargs = obj
        .get("environment")
        .and_then(Value::as_object)
        .and_then(|e| e.get("kwargs"))
        .is_some_and(Value::is_object);
    if !has_env_kwargs {
        return Err(RpcError::value_error(
            "Harbor retry template is missing environment kwargs",
        ));
    }
    if obj.get("jobs_dir").and_then(Value::as_str).is_none() {
        return Err(RpcError::value_error(
            "Harbor retry template is missing jobs_dir",
        ));
    }
    Ok(template)
}

fn validate_job_prefix(job_prefix: &str) -> RpcResult<()> {
    if !JOB_PREFIX_RE.is_match(job_prefix) {
        return Err(RpcError::value_error(
            "job prefix must be 1-101 safe filename characters and contain no path",
        ));
    }
    Ok(())
}

fn plan_retry_configs(payload: &Value) -> RpcResult<Value> {
    let job_prefix = payload
        .get("job_prefix")
        .and_then(Value::as_str)
        .unwrap_or("");
    validate_job_prefix(job_prefix)?;
    let plan = payload
        .get("plan")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing plan"))?;
    let template = payload
        .get("template")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing template"))?;
    let output_root = Path::new(
        payload
            .get("output_root")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("missing output_root"))?,
    );
    let jobs_dir = Path::new(
        payload
            .get("jobs_dir")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("missing jobs_dir"))?,
    );
    let tasks_arr = payload
        .get("tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("missing tasks"))?;
    let profiles = payload
        .get("profiles")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source_jobs = payload
        .get("source_jobs")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let manifest = output_root.join(format!("{job_prefix}-manifest.json"));
    if manifest.exists()
        || fs::symlink_metadata(&manifest).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(RpcError::value_error(format!(
            "refusing to overwrite retry manifest: {}",
            manifest.display()
        )));
    }

    let mut tasks_map: HashMap<String, &Value> = HashMap::new();
    for t in tasks_arr {
        if let Some(name) = t.get("name").and_then(Value::as_str) {
            tasks_map.insert(format!("terminal-bench/{name}"), t);
        }
    }

    let retry_profiles = plan
        .get("retry_profiles")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut configs: Vec<String> = Vec::new();
    let mut job_names: Vec<String> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();

    for (idx, prof_val) in retry_profiles.iter().enumerate() {
        let index = idx + 1;
        let prof = prof_val
            .as_object()
            .ok_or_else(|| RpcError::value_error("invalid retry profile"))?;
        let profile_name = prof.get("profile").and_then(Value::as_str).unwrap_or("");
        let attempts = prof.get("attempts").and_then(Value::as_i64).unwrap_or(1);
        let job_name =
            format!("{job_prefix}-diagnostic-retry-{index:02}-{profile_name}-a{attempts}");
        let output = output_root.join(format!("{job_name}.json"));
        if output.exists()
            || fs::symlink_metadata(&output).is_ok_and(|m| m.file_type().is_symlink())
            || jobs_dir.join(&job_name).exists()
        {
            return Err(RpcError::value_error(format!(
                "refusing to overwrite retry job: {job_name}"
            )));
        }

        let task_names = prof
            .get("tasks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut selected = Vec::with_capacity(task_names.len());
        for tn in task_names {
            let name = tn.as_str().unwrap_or("");
            let t = tasks_map
                .get(name)
                .ok_or_else(|| RpcError::key_error(format!("unknown task: {name}")))?;
            selected.push(*t);
        }

        let tpl_trials = template
            .get("n_concurrent_trials")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let prof_max_trials = prof
            .get("max_concurrent_trials")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let trial_concurrency = prof_max_trials
            .min(tpl_trials)
            .min(attempts * selected.len() as i64);

        let tpl_agent_conc = template
            .get("agents")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_object)
            .and_then(|a| a.get("n_concurrent"))
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let prof_agent_conc = prof
            .get("agent_concurrency")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let agent_concurrency = prof_agent_conc.min(tpl_agent_conc).min(trial_concurrency);

        let agent_multiplier = prof
            .get("agent_timeout_multiplier")
            .and_then(Value::as_f64)
            .unwrap_or(4.0);
        let verifier_multiplier = prof
            .get("verifier_timeout_multiplier")
            .and_then(Value::as_f64)
            .unwrap_or(4.0);
        let max_vt = selected
            .iter()
            .filter_map(|t| t.get("verifier_timeout_sec").and_then(Value::as_f64))
            .fold(0.0_f64, f64::max);
        let default_exec_timeout_sec = 900.0_f64.max(max_vt * verifier_multiplier);
        if default_exec_timeout_sec > 86400.0 {
            return Err(RpcError::value_error(
                "scaled verifier timeout exceeds the 24 hour safety cap",
            ));
        }

        let mut config = template.clone();
        config.insert("job_name".to_string(), json!(job_name));
        config.insert("n_attempts".to_string(), json!(attempts));
        config.insert("n_concurrent_trials".to_string(), json!(trial_concurrency));
        config.insert(
            "agent_timeout_multiplier".to_string(),
            json!(agent_multiplier),
        );
        config.insert(
            "verifier_timeout_multiplier".to_string(),
            json!(verifier_multiplier),
        );
        config.insert("retry".to_string(), json!({"max_retries": 0}));
        let task_rows: Vec<Value> = selected
            .iter()
            .map(|t| json!({"path": t.get("path").cloned().unwrap_or(Value::Null)}))
            .collect();
        config.insert("tasks".to_string(), Value::Array(task_rows));

        let agents_arr = config
            .get_mut("agents")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| RpcError::value_error("template missing agents"))?;
        let agent0 = agents_arr
            .first_mut()
            .and_then(Value::as_object_mut)
            .ok_or_else(|| RpcError::value_error("template missing agent 0"))?;
        agent0.insert("n_concurrent".to_string(), json!(agent_concurrency));
        let agent_identifier = agent0
            .get("name")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let selected_harness = match agent_identifier.as_deref() {
            None => find_profile_by_id(profiles, "tofu"),
            Some(id) => find_profile_for_agent(profiles, Some(id)),
        };
        let Some(selected_harness) = selected_harness else {
            return Err(RpcError::value_error(
                "Harbor retry template uses an unregistered harness",
            ));
        };
        let sel_pid = selected_harness
            .get("profile_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let agent_kwargs = agent0
            .entry("kwargs".to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| RpcError::value_error("agent kwargs must be an object"))?;
        if sel_pid == "tofu" {
            agent_kwargs.insert(
                "command_timeout_multiplier".to_string(),
                json!(agent_multiplier),
            );
            let cmd_sec = 1800_i64.min((120.0 * agent_multiplier).round_ties_even() as i64);
            agent_kwargs.insert("command_timeout_sec".to_string(), json!(cmd_sec));
        } else if sel_pid == "deepseek-minimal" {
            let bash_sec = 1800_i64.min((300.0 * agent_multiplier).round_ties_even() as i64);
            agent_kwargs.insert("bash_timeout_sec".to_string(), json!(bash_sec));
        }

        let env_kwargs = config
            .get_mut("environment")
            .and_then(Value::as_object_mut)
            .and_then(|e| e.get_mut("kwargs"))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| RpcError::value_error("environment kwargs must be an object"))?;
        env_kwargs.insert(
            "default_exec_timeout_sec".to_string(),
            json!(default_exec_timeout_sec),
        );
        env_kwargs.insert(
            "verifier_timeout_multiplier".to_string(),
            json!(verifier_multiplier),
        );
        env_kwargs.insert(
            "virtual_time_shift".to_string(),
            prof.get("virtual_time_shift")
                .cloned()
                .unwrap_or(Value::Null),
        );

        let output_str = output.to_string_lossy().to_string();
        configs.push(output_str.clone());
        job_names.push(job_name);
        pending.push(json!([output_str, Value::Object(config)]));
    }

    let manifest_payload = json!({
        "schema": 1,
        "expected_attempts": plan.get("expected_attempts").cloned().unwrap_or(Value::Null),
        "valid_trials": plan.get("valid_trials").cloned().unwrap_or(Value::Null),
        "missing_valid_trials": plan.get("missing_valid_trials").cloned().unwrap_or(Value::Null),
        "invalid_trials": plan.get("invalid_trials").cloned().unwrap_or_else(|| json!({})),
        "provenance_violations": plan.get("provenance_violations").cloned().unwrap_or_else(|| json!({})),
        "compatible_legacy_agent_trials": plan.get("compatible_legacy_agent_trials").cloned().unwrap_or_else(|| json!(0)),
        "evaluation_mode": "diagnostic",
        "diagnostic_reasons": ["result_dependent_retry_plan"],
        "source_jobs": source_jobs,
        "job_names": job_names,
        "configs": configs,
    });

    Ok(json!({
        "pending": pending,
        "manifest_path": manifest.to_string_lossy(),
        "manifest_payload": manifest_payload,
        "configs": configs,
    }))
}

fn artifact_id(observation: &Value) -> String {
    let task_raw = observation
        .get("task")
        .and_then(Value::as_str)
        .unwrap_or("");
    let trial_raw = observation
        .get("trial")
        .and_then(Value::as_str)
        .unwrap_or("");
    let source_raw = observation
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("");

    let tail80 = |s: &str| -> String {
        let san = ARTIFACT_SAN_RE.replace_all(s, "-");
        let count = san.chars().count();
        if count > 80 {
            san.chars().skip(count - 80).collect()
        } else {
            san.into_owned()
        }
    };
    let mut hasher = Sha256::new();
    hasher.update(source_raw.as_bytes());
    let digest = &hex::encode(hasher.finalize())[..12];
    format!("{}__{}__{digest}", tail80(task_raw), tail80(trial_raw))
}

fn fallback_host_trajectory_params(
    trial_dir: &Path,
    trial: &Value,
    observation: &Value,
    profile: Option<&Value>,
) -> Value {
    let transcript_path = host_transcript_path(trial_dir);
    let Ok(raw) = fs::read_to_string(&transcript_path) else {
        return Value::Null;
    };
    let Ok(transcript @ Value::Array(_)) = serde_json::from_str::<Value>(&raw) else {
        return Value::Null;
    };
    let profile_id = profile
        .and_then(|p| p.get("profile_id"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let system_prompt = if profile_id == "deepseek-minimal" {
        "You are a helpful software engineer assistant."
    } else {
        "[system prompt unavailable in legacy host audit]"
    };
    let dir_name = trial_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let instruction = trial
        .get("instruction")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            trial
                .get("task_description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            let tn = trial
                .get("task_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(dir_name);
            format!("[instruction unavailable in legacy host audit for {tn}]")
        });
    let agent_name = observation
        .get("agent_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            profile
                .and_then(|p| p.get("agent_name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown");
    let agent_version = observation
        .get("agent_version")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            profile
                .and_then(|p| p.get("agent_version"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown");
    let model_name = observation
        .get("configured_model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let session_id = trial
        .get("trial_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(dir_name);
    let credential_boundary = profile
        .and_then(|p| p.get("credential_boundary"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    json!({
        "transcript": transcript,
        "instruction": instruction,
        "system_prompt": system_prompt,
        "agent_name": agent_name,
        "agent_version": agent_version,
        "model_name": model_name,
        "session_id": session_id,
        "credential_boundary": credential_boundary,
        "harness_profile": profile_id,
    })
}

fn build_trajectory_records(payload: &Value) -> RpcResult<Value> {
    let observation = payload
        .get("observation")
        .ok_or_else(|| RpcError::value_error("missing observation"))?;
    let artifact_id_str = payload
        .get("artifact_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let trajectory_status = payload
        .get("trajectory_status")
        .and_then(Value::as_str)
        .unwrap_or("missing");
    let trajectory_error = payload
        .get("trajectory_error")
        .cloned()
        .unwrap_or(Value::Null);
    let collected_path = payload
        .get("collected_path")
        .cloned()
        .unwrap_or(Value::Null);
    let attribution_rel = payload
        .get("attribution_rel")
        .and_then(Value::as_str)
        .unwrap_or("");

    let attribution_payload = json!({
        "schema": 1,
        "trial": observation.get("trial").cloned().unwrap_or(Value::Null),
        "task": observation.get("task").cloned().unwrap_or(Value::Null),
        "reward": observation.get("reward").cloned().unwrap_or(Value::Null),
        "harness_profile": observation.get("harness_profile").cloned().unwrap_or(Value::Null),
        "credential_boundary": observation.get("credential_boundary").cloned().unwrap_or(Value::Null),
        "attribution": observation.get("attribution").cloned().unwrap_or(Value::Null),
        "failure_signatures": observation.get("failure_signatures").cloned().unwrap_or_else(|| json!([])),
        "exception_type": observation.get("exception_type").cloned().unwrap_or(Value::Null),
    });
    let manifest_row = json!({
        "schema": 1,
        "artifact_id": artifact_id_str,
        "trial": observation.get("trial").cloned().unwrap_or(Value::Null),
        "task": observation.get("task").cloned().unwrap_or(Value::Null),
        "source_trial": observation.get("source").cloned().unwrap_or(Value::Null),
        "harness_profile": observation.get("harness_profile").cloned().unwrap_or(Value::Null),
        "model": observation.get("configured_model").cloned().unwrap_or(Value::Null),
        "reward": observation.get("reward").cloned().unwrap_or(Value::Null),
        "classification": observation.get("classification").cloned().unwrap_or(Value::Null),
        "root_cause_layer": observation.get("attribution").and_then(|a| a.get("layer")).cloned().unwrap_or(Value::Null),
        "trajectory_status": trajectory_status,
        "trajectory_error": trajectory_error,
        "trajectory_path": collected_path,
        "attribution_path": attribution_rel,
    });
    Ok(json!({
        "attribution_payload": attribution_payload,
        "manifest_row": manifest_row,
    }))
}

fn build_trajectory_summary(manifest_rows: &[Value], manifest_name: &str) -> Value {
    let mut status_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut classifications: BTreeMap<String, i64> = BTreeMap::new();
    let mut root_causes: BTreeMap<String, i64> = BTreeMap::new();
    for row in manifest_rows {
        if let Some(st) = row.get("trajectory_status").and_then(Value::as_str) {
            *status_counts.entry(st.to_string()).or_insert(0) += 1;
        }
        if let Some(cls) = row.get("classification").and_then(Value::as_str) {
            *classifications.entry(cls.to_string()).or_insert(0) += 1;
        }
        if let Some(layer) = row.get("root_cause_layer").and_then(Value::as_str) {
            *root_causes.entry(layer.to_string()).or_insert(0) += 1;
        }
    }
    json!({
        "schema": 1,
        "trials": manifest_rows.len(),
        "trajectory_status": status_counts,
        "classifications": classifications,
        "root_cause_layers": root_causes,
        "manifest": manifest_name,
        "reasoning_policy": "explicit reasoning removed from collected copies",
    })
}

fn validate_and_annotate_oci_index(
    index_val: &Value,
    manifest_digest: &str,
    task_image: &str,
) -> RpcResult<Value> {
    let mut index = index_val.as_object().cloned().ok_or_else(|| {
        RpcError::runtime_error(format!("OCI index has an unexpected shape: {task_image}"))
    })?;
    let descriptors = index
        .get_mut("manifests")
        .and_then(Value::as_array_mut)
        .filter(|arr| arr.len() == 1)
        .ok_or_else(|| {
            RpcError::runtime_error(format!("OCI index has an unexpected shape: {task_image}"))
        })?;
    let descriptor = descriptors[0]
        .as_object_mut()
        .filter(|d| d.get("digest").and_then(Value::as_str) == Some(manifest_digest))
        .ok_or_else(|| {
            RpcError::runtime_error(format!("OCI index digest mismatch: {task_image}"))
        })?;
    descriptor.insert(
        "annotations".to_string(),
        json!({"org.opencontainers.image.ref.name": task_image}),
    );
    Ok(Value::Object(index))
}

fn build_asset_metadata(payload: &Value) -> Value {
    json!({
        "schema": payload.get("asset_schema").cloned().unwrap_or_else(|| json!(2)),
        "task": payload.get("task_name").cloned().unwrap_or(Value::Null),
        "task_path": payload.get("task_path").cloned().unwrap_or(Value::Null),
        "image": payload.get("task_image").cloned().unwrap_or(Value::Null),
        "registry_source": payload.get("registry_source").cloned().unwrap_or(Value::Null),
        "registry_digest": payload.get("manifest_digest").cloned().unwrap_or(Value::Null),
        "image_config_digest": payload.get("config_digest").cloned().unwrap_or(Value::Null),
        "loaded_image_reference": payload.get("manifest_digest").cloned().unwrap_or(Value::Null),
        "archive_format": "oci",
        "tar_sha256": payload.get("tar_digest").cloned().unwrap_or(Value::Null),
        "iso_sha256": payload.get("iso_digest").cloned().unwrap_or(Value::Null),
        "iso_bytes": payload.get("iso_bytes").cloned().unwrap_or(Value::Null),
    })
}

fn build_assets_index(
    all_tasks: &[Value],
    completed: &Map<String, Value>,
    assets_root: &Path,
    asset_schema: i64,
    index_schema: i64,
) -> Value {
    let mut prepared = completed.clone();
    for task in all_tasks {
        let img = task.get("image").and_then(Value::as_str).unwrap_or("");
        if prepared.contains_key(img) {
            continue;
        }
        let name = task.get("name").and_then(Value::as_str).unwrap_or("");
        let meta = valid_asset(name, img, &assets_root.join(name), asset_schema);
        if !meta.is_null() {
            prepared.insert(img.to_string(), meta);
        }
    }
    let mut images = Map::new();
    for task in all_tasks {
        let img = task.get("image").and_then(Value::as_str).unwrap_or("");
        let Some(meta) = prepared.get(img) else {
            continue;
        };
        let name = task.get("name").and_then(Value::as_str).unwrap_or("");
        images.insert(
            img.to_string(),
            json!({
                "iso": format!("{name}/task-image.iso"),
                "sha256": meta.get("iso_sha256").cloned().unwrap_or(Value::Null),
                "loaded_image_reference": meta.get("loaded_image_reference").cloned().unwrap_or(Value::Null),
                "registry_digest": meta.get("registry_digest").cloned().unwrap_or(Value::Null),
                "task": name,
                "agent_timeout_sec": task.get("agent_timeout_sec").cloned().unwrap_or(Value::Null),
                "verifier_timeout_sec": task.get("verifier_timeout_sec").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    json!({
        "schema": index_schema,
        "images": Value::Object(images),
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "repository_without_tag" => {
            let reference = payload
                .get("reference")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("reference must be a string"))?;
            Ok(Value::String(repository_without_tag(reference)))
        }
        "registry_candidates" => {
            let image = payload
                .get("image")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("image must be a string"))?;
            let mirrors: Vec<String> = payload
                .get("mirrors")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(registry_candidates(image, &mirrors)?))
        }
        "load_tasks" => {
            let tasks_root = payload
                .get("tasks_root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("tasks_root must be a string"))?;
            let dataset_commit = payload
                .get("dataset_commit")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("dataset_commit must be a string"))?;
            let task_count = payload
                .get("task_count")
                .and_then(Value::as_u64)
                .unwrap_or(89) as usize;
            Ok(Value::Array(load_tasks(
                tasks_root,
                dataset_commit,
                task_count,
            )?))
        }
        "load_frozen_task_checksums" => {
            let checksums_path = payload
                .get("checksums_path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("checksums_path must be a string"))?;
            let dataset_commit = payload
                .get("dataset_commit")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("dataset_commit must be a string"))?;
            let expected_names: HashSet<String> = payload
                .get("expected_names")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("expected_names must be an array"))?
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect();
            load_frozen_task_checksums(Path::new(checksums_path), dataset_commit, &expected_names)
        }
        "valid_asset" => {
            let task_name = payload
                .get("task_name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("task_name must be a string"))?;
            let task_image = payload
                .get("task_image")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("task_image must be a string"))?;
            let task_dir = payload
                .get("task_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("task_dir must be a string"))?;
            let asset_schema = payload
                .get("asset_schema")
                .and_then(Value::as_i64)
                .unwrap_or(2);
            Ok(valid_asset(
                task_name,
                task_image,
                Path::new(task_dir),
                asset_schema,
            ))
        }
        "resolve_concurrency" => {
            let trials = payload
                .get("trials")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("trials must be an integer"))?;
            let agents = payload.get("agents").and_then(Value::as_i64);
            let (t, a) = resolve_concurrency(trials, agents)?;
            Ok(json!([t, a]))
        }
        "select_tasks" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("tasks must be an array"))?;
            let req: Option<Vec<String>> =
                payload
                    .get("requested")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToString::to_string))
                            .collect()
                    });
            Ok(Value::Array(select_tasks(tasks, req.as_deref())?))
        }
        "adaptive_trial_concurrency" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("tasks must be an array"))?;
            let snapshot = payload.get("snapshot").filter(|v| !v.is_null());
            let probe_err = payload.get("probe_error_type").and_then(Value::as_str);
            adaptive_trial_concurrency(tasks, snapshot, probe_err)
        }
        "validate_write_config" => validate_write_config(payload),
        "build_write_config" => build_write_config(payload),
        "validate_config_tasks_parse" => {
            let config = payload
                .get("config")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("config must be a string"))?;
            validate_config_tasks_parse(Path::new(config))
        }
        "verifier_failure_signatures" => {
            let text = payload
                .get("verifier_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!(verifier_failure_signatures(text)))
        }
        "transcript_audit" => {
            let trial_dir = payload
                .get("trial_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("trial_dir must be a string"))?;
            let (models, raw_reasoning, audit) = transcript_audit(Path::new(trial_dir));
            Ok(json!({
                "models": models,
                "raw_reasoning": raw_reasoning,
                "metrics": audit.to_json(),
            }))
        }
        "root_cause_attribution" => {
            let row = payload
                .get("row")
                .ok_or_else(|| RpcError::value_error("missing row"))?;
            Ok(root_cause_attribution(row))
        }
        "classify_trial" => {
            let trial = payload
                .get("trial")
                .ok_or_else(|| RpcError::value_error("missing trial"))?;
            let trial_dir = payload
                .get("trial_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("trial_dir must be a string"))?;
            let expected_model = payload
                .get("expected_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let configured_profile = payload.get("configured_profile").filter(|v| !v.is_null());
            Ok(classify_trial(
                trial,
                Path::new(trial_dir),
                expected_model,
                configured_profile,
            ))
        }
        "profile_provenance_defaults" => {
            let profile = payload
                .get("profile")
                .ok_or_else(|| RpcError::value_error("missing profile"))?;
            Ok(profile_provenance_defaults(profile))
        }
        "agent_version_score_compatible" => {
            let row = payload
                .get("row")
                .ok_or_else(|| RpcError::value_error("missing row"))?;
            let expected_version = payload
                .get("expected_version")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Bool(agent_version_score_compatible(
                row,
                expected_version,
            )))
        }
        "provenance_mismatches" => {
            let row = payload
                .get("row")
                .ok_or_else(|| RpcError::value_error("missing row"))?;
            let expected_args = payload
                .get("expected_args")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let profile_defaults = payload
                .get("profile_defaults")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(json!(provenance_mismatches(
                row,
                &expected_args,
                &profile_defaults
            )))
        }
        "load_observations" => {
            let jobs: Vec<String> = payload
                .get("jobs")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("jobs must be an array"))?
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect();
            let expected_model = payload
                .get("expected_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let profiles = payload
                .get("profiles")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(load_observations(
                &jobs,
                expected_model,
                profiles,
            )?))
        }
        "analyze" => {
            let observations = payload
                .get("observations")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("observations must be an array"))?;
            let expected_model = payload
                .get("expected_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(analyze(observations, expected_model))
        }
        "score" => score(payload),
        "build_retry_plan" => build_retry_plan(payload),
        "load_retry_template" => {
            let template = payload
                .get("template")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("template must be a string"))?;
            let expected_model = payload
                .get("expected_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            load_retry_template(template, expected_model)
        }
        "validate_job_prefix" => {
            let job_prefix = payload
                .get("job_prefix")
                .and_then(Value::as_str)
                .unwrap_or("");
            validate_job_prefix(job_prefix)?;
            Ok(Value::Bool(true))
        }
        "plan_retry_configs" => plan_retry_configs(payload),
        "artifact_id" => {
            let obs = payload
                .get("observation")
                .ok_or_else(|| RpcError::value_error("missing observation"))?;
            Ok(Value::String(artifact_id(obs)))
        }
        "fallback_host_trajectory_params" => {
            let trial_dir = payload
                .get("trial_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("trial_dir must be a string"))?;
            let trial = payload
                .get("trial")
                .ok_or_else(|| RpcError::value_error("missing trial"))?;
            let observation = payload
                .get("observation")
                .ok_or_else(|| RpcError::value_error("missing observation"))?;
            let profile = payload.get("profile").filter(|v| !v.is_null());
            Ok(fallback_host_trajectory_params(
                Path::new(trial_dir),
                trial,
                observation,
                profile,
            ))
        }
        "build_trajectory_records" => build_trajectory_records(payload),
        "build_trajectory_summary" => {
            let rows = payload
                .get("manifest_rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("manifest_rows must be an array"))?;
            let manifest_name = payload
                .get("manifest_name")
                .and_then(Value::as_str)
                .unwrap_or("manifest.jsonl");
            Ok(build_trajectory_summary(rows, manifest_name))
        }
        "validate_and_annotate_oci_index" => {
            let index = payload
                .get("index")
                .ok_or_else(|| RpcError::value_error("missing index"))?;
            let manifest_digest = payload
                .get("manifest_digest")
                .and_then(Value::as_str)
                .unwrap_or("");
            let task_image = payload
                .get("task_image")
                .and_then(Value::as_str)
                .unwrap_or("");
            validate_and_annotate_oci_index(index, manifest_digest, task_image)
        }
        "build_asset_metadata" => Ok(build_asset_metadata(payload)),
        "build_assets_index" => {
            let all_tasks = payload
                .get("all_tasks")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("all_tasks must be an array"))?;
            let completed = payload
                .get("completed")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let assets_root = payload
                .get("assets_root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("assets_root must be a string"))?;
            let asset_schema = payload
                .get("asset_schema")
                .and_then(Value::as_i64)
                .unwrap_or(2);
            let index_schema = payload
                .get("index_schema")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            Ok(build_assets_index(
                all_tasks,
                &completed,
                Path::new(assets_root),
                asset_schema,
                index_schema,
            ))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.rootless_terminal_bench_21 op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_candidates_handles_docker_hub_and_rejects_schemes() {
        let out = registry_candidates(
            "alexgshaw/example:20260403",
            &[
                "docker.m.daocloud.io".to_string(),
                "docker.1ms.run/".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                "docker.m.daocloud.io/alexgshaw/example:20260403",
                "docker.1ms.run/alexgshaw/example:20260403",
                "alexgshaw/example:20260403",
            ]
        );
        assert_eq!(
            registry_candidates(
                "ghcr.io/example/image:tag",
                &["docker.m.daocloud.io".to_string()]
            )
            .unwrap(),
            vec!["ghcr.io/example/image:tag"]
        );
        assert!(
            registry_candidates("example/image:tag", &["https://mirror.invalid".to_string()])
                .is_err()
        );
    }

    #[test]
    fn verifier_signatures_exclude_zero_failure_summary() {
        let sigs = verifier_failure_signatures(
            "PASSED (5/5): alpha, beta\nFAILED (0/5): None\nFAILED test_outputs.py::test_real - AssertionError\n",
        );
        assert_eq!(
            sigs,
            vec!["FAILED test_outputs.py::test_real - AssertionError"]
        );
    }

    #[test]
    fn seconds_between_rejects_mixed_timezone_awareness() {
        assert_eq!(
            seconds_between(Some("2026-08-24T00:00:00Z"), Some("2026-08-24T00:00:01Z")),
            Some(1.0)
        );
        assert_eq!(
            seconds_between(Some("2026-08-24T00:00:00Z"), Some("2026-08-24T00:00:01")),
            None
        );
    }

    #[test]
    fn classify_trial_handles_passed_and_nonbinary_reward() {
        let dir = std::env::temp_dir().join(format!("tofu-rtb21-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("agent")).unwrap();
        fs::create_dir_all(dir.join("verifier")).unwrap();
        fs::write(
            dir.join("agent/tofu-host-transcript.json"),
            r#"[{"usage":{"_dispatch":{"model":"m1"}}}]"#,
        )
        .unwrap();

        let trial = json!({
            "task_name": "terminal-bench/example",
            "trial_name": "example__1",
            "verifier": {
                "started_at": "2026-08-24T00:00:00Z",
                "finished_at": "2026-08-24T00:00:01Z"
            },
            "verifier_result": { "rewards": { "reward": 1 } }
        });
        let row = classify_trial(&trial, &dir, "m1", None);
        assert_eq!(row["classification"], "passed");
        assert_eq!(row["reward"], 1.0);

        let bad_trial = json!({
            "task_name": "terminal-bench/example",
            "trial_name": "example__bad",
            "verifier": {
                "started_at": "2026-08-24T00:00:00Z",
                "finished_at": "2026-08-24T00:00:01Z"
            },
            "verifier_result": { "rewards": { "reward": true } }
        });
        let bad_row = classify_trial(&bad_trial, &dir, "m1", None);
        assert!(bad_row["reward"].is_null());
        assert_eq!(bad_row["classification"], "harness_error");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adaptive_concurrency_preserves_8gib_headroom() {
        let res = adaptive_trial_concurrency(
            &[json!({"cpus": 2, "memory_mib": 4096, "storage_mib": 10240})],
            Some(&json!({
                "effective_cpu_count": 8,
                "effective_memory_capacity_mb": 8 * 1024,
                "effective_memory_available_mb": 6 * 1024,
                "disk_total_mb": 500 * 1024,
                "disk_free_mb": 300 * 1024,
            })),
            None,
        )
        .unwrap();
        assert_eq!(res["concurrency"], 1);
        assert_eq!(res["evidence"]["slot_limits"]["memory"], 1);
        assert_eq!(res["evidence"]["reservations"]["memory_mib"], 2 * 1024);
    }
}
