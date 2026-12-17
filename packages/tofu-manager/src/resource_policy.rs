//! Launch resource policy and worker environment composition.
//!
//! Ports the manager-owned surface of `runtime_guards`,
//! `tofu_workers/resources`, `server_manager.managed_worker_environment`,
//! `packages/tofu-manager/src`, and
//! `packages/tofu-manager/src`.
//!
//! Single source of truth: `contracts/resource_policy_v1.json` is embedded at
//! compile time, so launch setting names, classes (`unlimited`, `fixed`,
//! `retention`) and per-mode fallbacks cannot drift from the contract.
//!
//! Standing constraint ("Hardware never limits work", AGENTS.md principle 3):
//! CPU count is never read here. `unlimited` and `fixed` settings never consult
//! any hardware observation. Only evict-only `retention` settings in `personal`
//! mode consult the launch-time memory and disk observations.

use crate::datapaths;
use crate::envpolicy::{self, Env};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const RESOURCE_BUDGET_POLICY_VERSION: &str = "2026-10-24.1";
pub const RESOURCE_BUDGET_POLICY_ENV: &str = "TOFU_RESOURCE_BUDGET_POLICY_VERSION";
pub const RESOURCE_BUDGET_AUTOMATIC_ENV: &str = "TOFU_RESOURCE_BUDGET_AUTOMATIC_DEFAULTS";

const MIB: u64 = 1024 * 1024;
const FINITE_MEMORY_SENTINEL: u64 = 1u64 << 60;
const PERSONAL_STORAGE_DEFAULT_BACKEND: &str = "tofudb";

/// `contracts/resource_policy_v1.json`, embedded at compile time as the single
/// source of truth shared with `packages/tofu-xtask/src`.
const RESOURCE_POLICY_CONTRACT_JSON: &str =
    include_str!("../../../contracts/resource_policy_v1.json");

/// `server_manager.SERVER_ENV_KEYS` base keys (unioned with
/// `RESOURCE_BUDGET_ENV_KEYS` to match `server_manager.SERVER_ENV_KEYS`).
pub const SERVER_ENV_BASE_KEYS: [&str; 22] = [
    "PORT",
    "BIND_HOST",
    "TOFU_TLS",
    "TLS_CERTFILE",
    "TLS_KEYFILE",
    "TOFU_DEPLOYMENT_MODE",
    "TOFU_DATA_DIR",
    "TOFU_DATA_LAYOUT",
    "XDG_DATA_HOME",
    "LOCALAPPDATA",
    "TOFU_LOCAL_DIR",
    "TOFU_CORS_ORIGINS",
    "TOFU_AGENT_QUEUE_CAPACITY",
    "TOFU_AGENT_STUCK_REPLACEMENTS",
    "TOFU_SHUTDOWN_HARD_SECS",
    "TOFU_HTTP_WRITE_STALL_SECS",
    "TOFU_MALLOC_ARENA_MAX",
    "TOFU_NUMERIC_THREADS",
    "OPENBLAS_NUM_THREADS",
    "OMP_NUM_THREADS",
    "MKL_NUM_THREADS",
    "NUMEXPR_NUM_THREADS",
];

/// `_DOTENV_EXEC_EXCLUDED_KEYS`: interpreter and dynamic loader bootstrap names.
const DOTENV_EXEC_EXCLUDED_KEYS: [&str; 5] = [
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
];

const DOTENV_EXEC_EXCLUDED_PREFIXES: [&str; 1] = ["DYLD_"];
const DOTENV_WARNING_MEMORY: usize = 32;

const REMOVED_DEPLOYMENT_ENV: [&str; 3] =
    ["TOFU_REQUIRE_PG", "TOFU_REPLICA_RING", "TOFU_STORAGE_MODE"];

const DAEMON_ENV_PASSTHROUGH: [&str; 10] = [
    "TOFU_DB_FSYNC_STATS",
    "TOFU_DB_REQUEST_PROFILE_EVERY",
    "TOFU_DB_WRITE_OVERLAY",
    "TOFU_DB_OVERLAY_BUDGET_BYTES",
    "TOFU_DB_OVERLAY_WAL_WATERMARK_BYTES",
    "TOFU_DB_DURABILITY",
    "TOFU_DB_WAL_FLUSH_INTERVAL_MS",
    "TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES",
    "TOFU_DB_SEGMENT_RETIREMENT_DELAY_MS",
    "TOFU_DB_TOMBSTONE_RECLAIM",
];

const VALID_PROCESS_ROLES: [&str; 6] = [
    "all",
    "api",
    "execution",
    "execution_shard",
    "scheduler",
    "worker",
];

const PERSONAL_PROCESS_ROLES: [&str; 4] = ["all", "api", "execution", "execution_shard"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceClass {
    Unlimited,
    Fixed,
    Retention,
}

#[derive(Clone, Debug)]
pub struct ResourcePolicy {
    pub classes: BTreeMap<String, ResourceClass>,
    pub personal_fallbacks: BTreeMap<String, i64>,
    pub distributed_fallbacks: BTreeMap<String, i64>,
    pub unlimited: BTreeSet<String>,
}

static RESOURCE_POLICY: OnceLock<ResourcePolicy> = OnceLock::new();
static DOTENV_WARNED: OnceLock<Mutex<VecDeque<(String, String)>>> = OnceLock::new();

pub fn resource_policy() -> &'static ResourcePolicy {
    RESOURCE_POLICY.get_or_init(|| {
        let document: Value = serde_json::from_str(RESOURCE_POLICY_CONTRACT_JSON)
            .expect("contracts/resource_policy_v1.json must be valid JSON");
        let settings = document
            .get("launch_settings")
            .and_then(Value::as_object)
            .expect("contracts/resource_policy_v1.json must define launch_settings");
        let mut classes = BTreeMap::new();
        let mut personal_fallbacks = BTreeMap::new();
        let mut distributed_fallbacks = BTreeMap::new();
        let mut unlimited = BTreeSet::new();
        for (name, spec) in settings {
            let class_str = spec
                .get("class")
                .and_then(Value::as_str)
                .expect("launch setting must declare class");
            let class = match class_str {
                "unlimited" => ResourceClass::Unlimited,
                "fixed" => ResourceClass::Fixed,
                "retention" => ResourceClass::Retention,
                other => panic!("unexpected launch setting class {other:?} for {name}"),
            };
            classes.insert(name.clone(), class);
            if class == ResourceClass::Unlimited {
                unlimited.insert(name.clone());
            } else {
                let defaults = spec
                    .get("defaults")
                    .and_then(Value::as_object)
                    .expect("non-unlimited setting must declare defaults");
                let personal = defaults
                    .get("personal")
                    .and_then(Value::as_i64)
                    .expect("personal default must be an integer");
                let distributed = defaults
                    .get("distributed")
                    .and_then(Value::as_i64)
                    .expect("distributed default must be an integer");
                personal_fallbacks.insert(name.clone(), personal);
                distributed_fallbacks.insert(name.clone(), distributed);
            }
        }
        ResourcePolicy {
            classes,
            personal_fallbacks,
            distributed_fallbacks,
            unlimited,
        }
    })
}

/// `runtime_guards.RESOURCE_BUDGET_ENV_KEYS`.
pub fn resource_budget_keys() -> BTreeSet<String> {
    resource_policy().classes.keys().cloned().collect()
}

/// `server_manager.SERVER_ENV_KEYS`.
pub fn server_env_keys() -> BTreeSet<String> {
    let mut keys = resource_budget_keys();
    for key in SERVER_ENV_BASE_KEYS {
        keys.insert(key.to_owned());
    }
    keys
}

/// Read project `.env` with the Python manager's deduplicated warning behavior
/// (`server_manager._read_project_dotenv`).
pub fn read_project_dotenv(project: &Path) -> Env {
    let dotenv = project.join(".env");
    let dotenv_key = dotenv.to_string_lossy().into_owned();
    let warned = DOTENV_WARNED.get_or_init(|| Mutex::new(VecDeque::new()));
    match envpolicy::read_dotenv(&dotenv) {
        Ok(values) => {
            let mut guard = warned.lock().unwrap_or_else(|p| p.into_inner());
            guard.retain(|(path, _)| path != &dotenv_key);
            values
        }
        Err(error) => {
            let pair = (dotenv_key, error.clone());
            let first = {
                let mut guard = warned.lock().unwrap_or_else(|p| p.into_inner());
                if guard.contains(&pair) {
                    false
                } else {
                    guard.push_back(pair);
                    while guard.len() > DOTENV_WARNING_MEMORY {
                        guard.pop_front();
                    }
                    true
                }
            };
            if first {
                crate::mlog!(
                    Warning,
                    "project .env not applied; inherited Supervisor values remain in effect: {error}"
                );
            }
            Env::new()
        }
    }
}

/// Memory and disk observations used solely to size evict-only `retention`
/// settings in `personal` mode. CPU count is deliberately never observed here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryDiskSnapshot {
    pub effective_memory_capacity_mb: Option<i64>,
    pub effective_memory_available_mb: Option<i64>,
    pub disk_total_mb: Option<i64>,
    pub disk_free_mb: Option<i64>,
}

fn read_first_text(paths: &[String]) -> Option<String> {
    for raw in paths {
        if let Ok(text) = fs::read_to_string(raw) {
            return Some(text.trim().to_owned());
        }
    }
    None
}

fn finite_positive_bytes(raw: Option<&str>) -> Option<u64> {
    let value: u64 = raw?.trim().parse().ok()?;
    (value > 0 && value < FINITE_MEMORY_SENTINEL).then_some(value)
}

fn decode_mount_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn cgroup_file_paths(controller: &str, filename: &str, fallbacks: &[&str]) -> Vec<String> {
    let mut memberships: Vec<(bool, String)> = Vec::new();
    if let Ok(membership_text) = fs::read_to_string("/proc/self/cgroup") {
        for line in membership_text.lines() {
            let mut parts = line.splitn(3, ':');
            let Some(_) = parts.next() else { continue };
            let Some(ctrl_field) = parts.next() else {
                continue;
            };
            let Some(path_field) = parts.next() else {
                continue;
            };
            let controllers: Vec<&str> = ctrl_field
                .split(',')
                .filter(|item| !item.is_empty())
                .collect();
            if controllers.is_empty() || controllers.contains(&controller) {
                let member = if path_field.is_empty() {
                    "/".to_owned()
                } else {
                    path_field.to_owned()
                };
                memberships.push((controllers.is_empty(), member));
            }
        }
    }

    let mut resolved = Vec::new();
    if let Ok(mount_text) = fs::read_to_string("/proc/self/mountinfo") {
        for line in mount_text.lines() {
            let Some((before, after)) = line.split_once(" - ") else {
                continue;
            };
            let mount_fields: Vec<&str> = before.split_whitespace().collect();
            let fs_fields: Vec<&str> = after.split_whitespace().collect();
            if mount_fields.len() < 5 || fs_fields.len() < 3 {
                continue;
            }
            let filesystem = fs_fields[0];
            let mount_controllers: Vec<&str> = fs_fields[2].split(',').collect();
            for (unified, membership) in &memberships {
                if *unified != (filesystem == "cgroup2") {
                    continue;
                }
                if !*unified && (filesystem != "cgroup" || !mount_controllers.contains(&controller))
                {
                    continue;
                }
                let root = PathBuf::from(decode_mount_path(mount_fields[3]));
                let member = PathBuf::from(membership);
                let Ok(relative) = member.strip_prefix(&root) else {
                    continue;
                };
                let mountpoint = PathBuf::from(decode_mount_path(mount_fields[4]));
                let candidate = mountpoint
                    .join(relative)
                    .join(filename)
                    .to_string_lossy()
                    .into_owned();
                if !resolved.contains(&candidate) {
                    resolved.push(candidate);
                }
            }
        }
    }
    for fallback in fallbacks {
        let item = (*fallback).to_owned();
        if !resolved.contains(&item) {
            resolved.push(item);
        }
    }
    resolved
}

#[cfg(unix)]
fn sysconf_bytes(page_name: libc::c_int) -> Option<u64> {
    // SAFETY: sysconf takes integer constants and has no pointer preconditions.
    let pages = unsafe { libc::sysconf(page_name) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages <= 0 || page_size <= 0 {
        return None;
    }
    (pages as u64).checked_mul(page_size as u64)
}

fn host_memory_bytes() -> (Option<u64>, Option<u64>) {
    #[cfg(unix)]
    {
        let mut total: Option<u64> = None;
        let mut available: Option<u64> = None;
        if let Ok(text) = fs::read_to_string("/proc/meminfo") {
            for line in text.lines() {
                let Some((name, raw_value)) = line.split_once(':') else {
                    continue;
                };
                if name != "MemTotal" && name != "MemAvailable" {
                    continue;
                }
                if let Some(kb) = raw_value
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    if let Some(bytes) = kb.checked_mul(1024) {
                        if name == "MemTotal" {
                            total = Some(bytes);
                        } else {
                            available = Some(bytes);
                        }
                    }
                }
            }
        }
        total = total.or_else(|| sysconf_bytes(libc::_SC_PHYS_PAGES));
        available = available.or_else(|| sysconf_bytes(libc::_SC_AVPHYS_PAGES));
        (total, available)
    }
    #[cfg(windows)]
    {
        crate::win32::host_memory_bytes()
    }
}

fn cgroup_memory_bytes() -> (Option<u64>, Option<u64>) {
    let v2_limit = read_first_text(&cgroup_file_paths(
        "memory",
        "memory.max",
        &["/sys/fs/cgroup/memory.max"],
    ));
    let v1_limit = read_first_text(&cgroup_file_paths(
        "memory",
        "memory.limit_in_bytes",
        &["/sys/fs/cgroup/memory/memory.limit_in_bytes"],
    ));
    let limit = finite_positive_bytes(v2_limit.as_deref().or(v1_limit.as_deref()));

    let v2_current = read_first_text(&cgroup_file_paths(
        "memory",
        "memory.current",
        &["/sys/fs/cgroup/memory.current"],
    ));
    let v1_current = read_first_text(&cgroup_file_paths(
        "memory",
        "memory.usage_in_bytes",
        &["/sys/fs/cgroup/memory/memory.usage_in_bytes"],
    ));
    let current = finite_positive_bytes(v2_current.as_deref().or(v1_current.as_deref()));
    (limit, current)
}

pub fn disk_capacity_bytes(volume_path: &Path) -> (Option<u64>, Option<u64>) {
    #[cfg(unix)]
    {
        let mut current = volume_path.to_path_buf();
        loop {
            if let Ok(raw) = CString::new(current.as_os_str().as_bytes()) {
                // SAFETY: zeroed statvfs is valid out-parameter for libc::statvfs.
                let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
                // SAFETY: raw is a valid NUL-terminated path, info is valid pointer.
                if unsafe { libc::statvfs(raw.as_ptr(), &mut info) } == 0 {
                    let frsize = if info.f_frsize > 0 {
                        info.f_frsize as u128
                    } else {
                        info.f_bsize as u128
                    };
                    let total = (info.f_blocks as u128).saturating_mul(frsize);
                    let free = (info.f_bavail as u128).saturating_mul(frsize);
                    return (u64::try_from(total).ok(), u64::try_from(free).ok());
                }
                let err = std::io::Error::last_os_error().raw_os_error();
                if err != Some(libc::ENOENT) && err != Some(libc::ENOTDIR) {
                    return (None, None);
                }
            } else {
                return (None, None);
            }
            let Some(parent) = current.parent() else {
                break;
            };
            if parent == current {
                break;
            }
            current = parent.to_path_buf();
        }
        (None, None)
    }
    #[cfg(windows)]
    {
        crate::win32::disk_capacity_bytes(volume_path)
    }
}

fn combine_memory_and_disk(
    host_memory: (Option<u64>, Option<u64>),
    cgroup_memory: (Option<u64>, Option<u64>),
    disk_bytes: (Option<u64>, Option<u64>),
) -> MemoryDiskSnapshot {
    let (host_total, host_available) = host_memory;
    let (cgroup_limit, cgroup_current) = cgroup_memory;

    let effective_capacity = match (host_total, cgroup_limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };

    let cgroup_is_explicit_budget = cgroup_limit
        .is_some_and(|limit| host_total.is_none_or(|total| (limit as f64) < (total as f64) * 0.90));
    let cgroup_available = if cgroup_is_explicit_budget {
        match (cgroup_limit, cgroup_current) {
            (Some(limit), Some(current)) => Some(limit.saturating_sub(current)),
            (Some(limit), None) => Some(limit),
            _ => None,
        }
    } else {
        None
    };

    let mut effective_available = match (host_available, cgroup_available) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    if let (Some(cap), Some(avail)) = (effective_capacity, effective_available) {
        effective_available = Some(avail.min(cap));
    }

    let to_mb = |value: Option<u64>| value.map(|bytes| (bytes / MIB) as i64);
    MemoryDiskSnapshot {
        effective_memory_capacity_mb: to_mb(effective_capacity),
        effective_memory_available_mb: to_mb(effective_available),
        disk_total_mb: to_mb(disk_bytes.0),
        disk_free_mb: to_mb(disk_bytes.1),
    }
}

/// `runtime_guards._persistent_data_path`.
pub fn persistent_data_path(project: &Path, environment: &Env) -> PathBuf {
    let root = environment
        .get("TOFU_PROJECT_PATH")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project.to_path_buf());
    if let Some(explicit) = environment
        .get("TOFU_DATA_DIR")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(explicit);
        let abs = if path.is_absolute() {
            path
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        };
        let mut normalized = PathBuf::new();
        for comp in abs.components() {
            match comp {
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                std::path::Component::CurDir => {}
                other => normalized.push(other),
            }
        }
        return if normalized.file_name().is_some_and(|n| n == "data") {
            normalized
        } else {
            normalized.join("data")
        };
    }
    let layout = environment
        .get("TOFU_DATA_LAYOUT")
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "auto".to_owned());
    let intree_data = root.join("data");
    if layout == "intree" {
        return intree_data;
    }
    let xdg_base = environment
        .get("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default())
                .join(".local")
                .join("share")
        });
    let per_user_data = xdg_base.join("Tofu").join("data");
    if layout == "xdg" {
        return per_user_data;
    }
    if fs::read_dir(&intree_data)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
    {
        intree_data
    } else {
        per_user_data
    }
}

pub fn probe_memory_and_disk(project: &Path, environment: &Env) -> MemoryDiskSnapshot {
    combine_memory_and_disk(
        host_memory_bytes(),
        cgroup_memory_bytes(),
        disk_capacity_bytes(&persistent_data_path(project, environment)),
    )
}

/// Exact port of `runtime_guards._personal_resource_defaults`.
/// Every returned key is a `retention` setting; CPU count never contributes.
pub fn personal_retention_defaults(
    snapshot: &MemoryDiskSnapshot,
    fallbacks: &BTreeMap<String, i64>,
) -> BTreeMap<String, i64> {
    let fb = |name: &str| *fallbacks.get(name).expect("missing personal fallback");

    // Python: `capacity_known = snapshot.effective_memory_capacity_mb is not None`
    // Python: `capacity_mb = snapshot.effective_memory_capacity_mb or 4096`
    let capacity_known = snapshot.effective_memory_capacity_mb.is_some();
    let capacity_mb = match snapshot.effective_memory_capacity_mb {
        Some(v) if v != 0 => v,
        _ => 4096,
    };
    let available_mb = snapshot.effective_memory_available_mb;

    let mut memory_units = if capacity_known {
        ((capacity_mb + 1023) / 2048).max(1)
    } else {
        1
    };
    if let Some(avail) = available_mb {
        memory_units = memory_units.min(((avail + 511) / 1024).max(1));
    }

    let retention_scale = memory_units;
    let io_retention_scale = (memory_units * 2).clamp(2, 12);

    let rpc_inflight_max_mib = if !capacity_known {
        fb("TOFU_STORAGE_RPC_INFLIGHT_MAX_MIB")
    } else {
        (memory_units * 32).clamp(128, 512)
    };

    let browser_client_registry_capacity = (memory_units * 32).clamp(64, 128);

    let mcp_stdio_idle_seconds = if !capacity_known {
        fb("TOFU_MCP_STDIO_IDLE_SECONDS")
    } else if capacity_mb <= 8 * 1024 || available_mb.is_some_and(|a| a <= 4 * 1024) {
        180
    } else if capacity_mb <= 16 * 1024 {
        300
    } else {
        600
    };

    let executor_idle_seconds = if !capacity_known {
        fb("TOFU_EXECUTOR_IDLE_SECONDS")
    } else if capacity_mb <= 8 * 1024 || available_mb.is_some_and(|a| a <= 4 * 1024) {
        300
    } else if capacity_mb <= 16 * 1024 {
        600
    } else {
        1800
    };

    let project_refresh_idle_seconds = if !capacity_known {
        fb("TOFU_PROJECT_REFRESH_IDLE_SECONDS")
    } else if capacity_mb <= 8 * 1024 || available_mb.is_some_and(|a| a <= 4 * 1024) {
        30
    } else if capacity_mb <= 16 * 1024 {
        60
    } else {
        300
    };

    let swarm_session_capacity = (retention_scale * 2).clamp(2, 128);

    let mut sqlite_writer_cache_mib = (capacity_mb / 128).clamp(8, 64);
    if let Some(avail) = available_mb {
        sqlite_writer_cache_mib = sqlite_writer_cache_mib.min((avail / 64).max(8));
    }

    let turn_projection_cache_mib = if !capacity_known {
        fb("TOFU_STORAGE_TURN_PROJECTION_CACHE_MIB")
    } else {
        let mut val = (capacity_mb / 256).clamp(8, 128);
        if let Some(avail) = available_mb {
            val = val.min((avail / 128).max(8));
        }
        val
    };

    let disk_free_mb = snapshot.disk_free_mb;
    let disk_total_mb = snapshot.disk_total_mb;

    let log_budget_mb = match disk_free_mb {
        Some(free) if free < 4096 => 64,
        Some(free) if free < 16 * 1024 => 128,
        Some(_) => 256,
        None => fb("TOFU_LOG_TOTAL_BUDGET_MB"),
    };

    let storage_reserve_mb = match disk_total_mb {
        Some(total) => ((total as f64 * 0.01) as i64).clamp(256, 2048),
        None => 256,
    };

    let recovery_copy_budget_mib = match disk_total_mb {
        Some(total) => ((total as f64 * 0.50) as i64).clamp(4096, 512 * 1024),
        None => fb("TOFU_STORAGE_RECOVERY_COPY_BUDGET_MIB"),
    };

    let storage_backup_timeout_seconds = (1800 + recovery_copy_budget_mib / 16).clamp(1800, 21600);

    let fastpath_wal_rebase_max_mib = match disk_free_mb {
        Some(free) => ((free as f64 * 0.02) as i64).clamp(64, 16_384),
        None => fb("TOFU_STORAGE_FASTPATH_WAL_REBASE_MAX_MIB"),
    };

    let browser_staging_max_mib = match disk_free_mb {
        Some(free) => ((free as f64 * 0.01) as i64).clamp(64, 2048),
        None => fb("TOFU_BROWSER_STAGING_MAX_MIB"),
    };

    let raw_archive_budget_mib = match disk_free_mb {
        Some(free) => ((free as f64 * 0.01) as i64).clamp(1, 4096),
        None => fb("TOFU_RAW_ARCHIVE_BUDGET_MIB"),
    };

    let translate_cache_max_mib = match disk_free_mb {
        Some(free) => (free / 400).clamp(32, 512),
        None => fb("TOFU_TRANSLATE_CACHE_MAX_MIB"),
    };

    let (memory_metadata_cache_capacity, memory_metadata_cache_max_mib) = if !capacity_known {
        (
            fb("TOFU_MEMORY_METADATA_CACHE_CAPACITY"),
            fb("TOFU_MEMORY_METADATA_CACHE_MAX_MIB"),
        )
    } else {
        let mut cap = (capacity_mb / 4).clamp(512, 4096);
        let mut mib = (capacity_mb / 512).clamp(4, 32);
        if let Some(avail) = available_mb {
            cap = cap.min((avail / 2).max(512));
            mib = mib.min((avail / 256).max(4));
        }
        (cap, mib)
    };

    let (tree_index_max_entries, tree_index_mem_roots) = if !capacity_known {
        (
            fb("TOFU_TREE_INDEX_MAX_ENTRIES"),
            fb("TOFU_TREE_INDEX_MEM_ROOTS"),
        )
    } else {
        let mut entries = (capacity_mb * 50).clamp(50_000, 600_000);
        if let Some(avail) = available_mb {
            entries = entries.min((avail * 100).max(50_000));
        }
        let roots = if capacity_mb <= 8 * 1024 || available_mb.is_some_and(|a| a <= 4 * 1024) {
            2
        } else if capacity_mb <= 16 * 1024 {
            3
        } else {
            4
        };
        (entries, roots)
    };

    let task_inspector_cache_max_mib = match available_mb {
        Some(avail) if capacity_known => 65536i64.min(capacity_mb / 256).min(avail / 64).max(4),
        _ => 16,
    };

    let paper_build_cache_max_mib = match disk_free_mb {
        Some(free) => ((free as f64 * 0.005) as i64).clamp(64, 512),
        None => 256,
    };

    let entries: [(&str, i64); 45] = [
        ("TOFU_STORAGE_RPC_INFLIGHT_MAX_MIB", rpc_inflight_max_mib),
        (
            "TOFU_STORAGE_SQLITE_WRITER_CACHE_MIB",
            sqlite_writer_cache_mib,
        ),
        (
            "TOFU_STORAGE_TURN_PROJECTION_CACHE_MIB",
            turn_projection_cache_mib,
        ),
        (
            "TOFU_MODEL_REPLAY_CACHE_MAX_MIB",
            64.min(turn_projection_cache_mib * 2),
        ),
        ("TOFU_BROWSER_STAGING_MAX_MIB", browser_staging_max_mib),
        ("TOFU_RAW_ARCHIVE_BUDGET_MIB", raw_archive_budget_mib),
        (
            "TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY",
            browser_client_registry_capacity,
        ),
        (
            "TOFU_TOKEN_COUNT_CACHE_CAPACITY",
            (retention_scale * 64).clamp(64, 1024),
        ),
        (
            "TOFU_USAGE_CACHE_CAPACITY",
            (retention_scale * 64).clamp(128, 2048),
        ),
        (
            "TOFU_RATE_LIMIT_MEMORY_BUCKET_CAPACITY",
            (retention_scale * 256).clamp(512, 4096),
        ),
        (
            "TOFU_TOOL_SEARCH_TERM_CACHE_CAPACITY",
            (retention_scale * 256).clamp(512, 4096),
        ),
        (
            "TOFU_TOOL_RESULT_CACHE_CAPACITY",
            (retention_scale * 32).clamp(64, 256),
        ),
        (
            "TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS",
            (retention_scale * 150).clamp(600, 1800),
        ),
        (
            "TOFU_TASK_INSPECTOR_CACHE_MAX_MIB",
            task_inspector_cache_max_mib,
        ),
        (
            "TOFU_MEMORY_METADATA_CACHE_CAPACITY",
            memory_metadata_cache_capacity,
        ),
        (
            "TOFU_MEMORY_METADATA_CACHE_MAX_MIB",
            memory_metadata_cache_max_mib,
        ),
        (
            "TOFU_PAPER_QA_SOURCE_CACHE_CAPACITY",
            ((retention_scale + 1) / 2).clamp(1, 8),
        ),
        ("TOFU_PAPER_BUILD_CACHE_MAX_MIB", paper_build_cache_max_mib),
        (
            "TOFU_PAPER_BUILD_CACHE_RECORDS",
            (retention_scale * 4).clamp(16, 32),
        ),
        ("TOFU_TRANSLATE_CACHE_MAX_MIB", translate_cache_max_mib),
        ("TOFU_TRANSLATE_WORKER_IDLE_SECONDS", 60),
        ("TOFU_PDF_WORKER_IDLE_SECONDS", 60),
        ("TOFU_PDF_VLM_WORKER_IDLE_SECONDS", 60),
        (
            "TOFU_MCP_DISPLAY_CACHE_ENTRIES",
            (io_retention_scale * 128).clamp(256, 2000),
        ),
        ("TOFU_KNOWLEDGE_ENRICH_WORKER_IDLE_SECONDS", 60),
        ("TOFU_SWARM_SESSION_CAPACITY", swarm_session_capacity),
        (
            "TOFU_PROJECT_REFRESH_IDLE_SECONDS",
            project_refresh_idle_seconds,
        ),
        (
            "TOFU_PROJECT_UNDO_CACHE_CAPACITY",
            (io_retention_scale * 16).clamp(32, 256),
        ),
        (
            "TOFU_COMMAND_SNAPSHOT_MAX_ENTRIES",
            (io_retention_scale * 2500).clamp(5000, 20000),
        ),
        (
            "TOFU_COMMAND_SNAPSHOT_MAX_SECONDS",
            io_retention_scale.clamp(1, 5),
        ),
        ("TOFU_TREE_INDEX_MAX_ENTRIES", tree_index_max_entries),
        ("TOFU_TREE_INDEX_MEM_ROOTS", tree_index_mem_roots),
        (
            "TOFU_TREE_INDEX_DISK_MAX_MIB",
            fb("TOFU_TREE_INDEX_DISK_MAX_MIB"),
        ),
        (
            "TOFU_CONTENT_SHADOW_MAX_FILE_BYTES",
            fb("TOFU_CONTENT_SHADOW_MAX_FILE_BYTES"),
        ),
        (
            "TOFU_CONTENT_SHADOW_ROOT_MAX_FILES",
            fb("TOFU_CONTENT_SHADOW_ROOT_MAX_FILES"),
        ),
        (
            "TOFU_CONTENT_SHADOW_ROOT_MAX_BYTES",
            fb("TOFU_CONTENT_SHADOW_ROOT_MAX_BYTES"),
        ),
        (
            "TOFU_CONTENT_SHADOW_GLOBAL_MAX_BYTES",
            fb("TOFU_CONTENT_SHADOW_GLOBAL_MAX_BYTES"),
        ),
        ("TOFU_MCP_STDIO_IDLE_SECONDS", mcp_stdio_idle_seconds),
        ("TOFU_EXECUTOR_IDLE_SECONDS", executor_idle_seconds),
        ("TOFU_LOG_TOTAL_BUDGET_MB", log_budget_mb),
        (
            "TOFU_STORAGE_MIN_FREE_BYTES",
            storage_reserve_mb * (MIB as i64),
        ),
        (
            "TOFU_STORAGE_RECOVERY_COPY_BUDGET_MIB",
            recovery_copy_budget_mib,
        ),
        (
            "TOFU_STORAGE_SQLITE_BACKUP_TIMEOUT_SECONDS",
            storage_backup_timeout_seconds,
        ),
        (
            "TOFU_STORAGE_FASTPATH_WAL_REBASE_MAX_MIB",
            fastpath_wal_rebase_max_mib,
        ),
        ("TOFU_ATTEMPT_EVENT_TTL_DAYS", 1),
    ];
    entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

fn recorded_automatic_names(environment: &Env) -> BTreeSet<String> {
    environment
        .get(RESOURCE_BUDGET_AUTOMATIC_ENV)
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .filter(|name| name.starts_with("TOFU_") || name.starts_with("TOOL_"))
        .map(str::to_owned)
        .collect()
}

fn automatic_resource_names(environment: &Env, policy: &ResourcePolicy) -> BTreeSet<String> {
    recorded_automatic_names(environment)
        .into_iter()
        .filter(|name| policy.classes.contains_key(name))
        .collect()
}

fn prepare_resource_budget_environment(
    environment: &mut Env,
    policy: &ResourcePolicy,
) -> BTreeSet<String> {
    let previous_policy = environment
        .get(RESOURCE_BUDGET_POLICY_ENV)
        .map(|v| v.trim().to_owned())
        .unwrap_or_default();
    if previous_policy.is_empty() {
        return BTreeSet::new();
    }
    if previous_policy == RESOURCE_BUDGET_POLICY_VERSION {
        return automatic_resource_names(environment, policy);
    }
    let recorded = recorded_automatic_names(environment);
    let previous_allocator = environment.get("TOFU_MALLOC_ARENA_MAX").cloned();
    for name in &recorded {
        environment.remove(name);
    }
    if recorded.contains("TOFU_MALLOC_ARENA_MAX")
        && environment.get("MALLOC_ARENA_MAX") == previous_allocator.as_ref()
    {
        environment.remove("MALLOC_ARENA_MAX");
    }
    environment.remove(RESOURCE_BUDGET_AUTOMATIC_ENV);
    BTreeSet::new()
}

fn write_resource_budget_provenance(environment: &mut Env, automatic: &BTreeSet<String>) {
    environment.insert(
        RESOURCE_BUDGET_POLICY_ENV.to_owned(),
        RESOURCE_BUDGET_POLICY_VERSION.to_owned(),
    );
    let joined: String = automatic.iter().cloned().collect::<Vec<_>>().join(",");
    environment.insert(RESOURCE_BUDGET_AUTOMATIC_ENV.to_owned(), joined);
}

/// `runtime_guards.install_process_resource_defaults`.
pub fn install_process_resource_defaults(
    project: &Path,
    environment: &mut Env,
    snapshot: Option<&MemoryDiskSnapshot>,
) {
    let policy = resource_policy();
    let mut automatic = prepare_resource_budget_environment(environment, policy);
    let mode = environment
        .get("TOFU_DEPLOYMENT_MODE")
        .filter(|v| !v.is_empty())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "personal".to_owned());
    let distributed = mode == "distributed";

    let personal_retention = if distributed {
        None
    } else {
        let probed = snapshot
            .copied()
            .unwrap_or_else(|| probe_memory_and_disk(project, environment));
        Some(personal_retention_defaults(
            &probed,
            &policy.personal_fallbacks,
        ))
    };

    for (name, class) in &policy.classes {
        if *class == ResourceClass::Unlimited || name == "TOFU_MALLOC_ARENA_MAX" {
            continue;
        }
        let default_value = if distributed {
            policy.distributed_fallbacks[name]
        } else if *class == ResourceClass::Fixed {
            policy.personal_fallbacks[name]
        } else {
            personal_retention
                .as_ref()
                .and_then(|map| map.get(name).copied())
                .unwrap_or_else(|| policy.personal_fallbacks[name])
        };
        let is_empty = environment
            .get(name)
            .map(|v| v.trim().is_empty())
            .unwrap_or(true);
        if is_empty {
            environment.insert(name.clone(), default_value.to_string());
            automatic.insert(name.clone());
        }
    }

    let default_arenas = if distributed {
        policy.distributed_fallbacks["TOFU_MALLOC_ARENA_MAX"]
    } else {
        policy.personal_fallbacks["TOFU_MALLOC_ARENA_MAX"]
    };
    let configured_allocator = environment
        .get("TOFU_MALLOC_ARENA_MAX")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            environment
                .get("MALLOC_ARENA_MAX")
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
        })
        .map(str::to_owned);
    let arenas = configured_allocator
        .as_deref()
        .and_then(|raw| raw.parse::<i64>().ok())
        .unwrap_or(default_arenas)
        .clamp(1, 64);
    environment.insert("TOFU_MALLOC_ARENA_MAX".to_owned(), arenas.to_string());
    environment.insert("MALLOC_ARENA_MAX".to_owned(), arenas.to_string());
    if configured_allocator.is_none() {
        automatic.insert("TOFU_MALLOC_ARENA_MAX".to_owned());
    }
    write_resource_budget_provenance(environment, &automatic);
}

/// `ExecutionService.enabled`.
pub fn execution_enabled(project: &Path, environment: &Env) -> bool {
    if !cfg!(target_os = "linux")
        || !project
            .join("contracts/worker_job_lifecycle_v1.json")
            .is_file()
    {
        return false;
    }
    let deployment_mode = environment
        .get("TOFU_DEPLOYMENT_MODE")
        .filter(|v| !v.is_empty())
        .map(String::as_str)
        .unwrap_or("personal")
        .trim()
        .to_ascii_lowercase();
    let process_role = environment
        .get("TOFU_PROCESS_ROLE")
        .filter(|v| !v.is_empty())
        .map(String::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    let transport = environment
        .get("TOFUDB_TRANSPORT")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    deployment_mode == "personal" && process_role == "all" && transport != "embedded"
}

/// `NativeStorageService.shared_environment`.
pub fn apply_shared_storage_environment(environment: &mut Env) {
    let transport = environment
        .get("TOFUDB_TRANSPORT")
        .filter(|v| !v.is_empty())
        .map(String::as_str)
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    if transport == "auto" {
        environment.insert("TOFUDB_TRANSPORT".to_owned(), "daemon".to_owned());
    }
}

#[derive(Clone, Debug, Default)]
pub struct Composition {
    pub environment: Env,
    pub execution_enabled: bool,
}

/// Exact port of `manager_bridge._compose` (`server_manager.managed_worker_environment`
/// + `ExecutionService.enabled` + `NativeStorageService.shared_environment`).
pub fn compose(project: &Path, server_env: &Env, manager_values: &Env) -> Composition {
    let project = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut env = envpolicy::process_environment();
    for (key, value) in read_project_dotenv(&project) {
        if DOTENV_EXEC_EXCLUDED_KEYS.contains(&key.as_str())
            || DOTENV_EXEC_EXCLUDED_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
        {
            continue;
        }
        env.insert(key, value);
    }
    for (key, value) in manager_values {
        env.insert(key.clone(), value.clone());
    }
    for (key, value) in server_env {
        env.insert(key.clone(), value.clone());
    }
    install_process_resource_defaults(&project, &mut env, None);
    let exec_enabled = execution_enabled(&project, &env);
    if exec_enabled {
        apply_shared_storage_environment(&mut env);
    }
    Composition {
        environment: env,
        execution_enabled: exec_enabled,
    }
}

fn content_store_has_files(store_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(store_dir) else {
        return match fs::metadata(store_dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Ok(meta) if !meta.is_dir() => false,
            _ => true,
        };
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let path = entry.path();
        if path.is_file() {
            return true;
        }
        if path.is_dir() {
            let Ok(shard) = fs::read_dir(&path) else {
                return true;
            };
            for child in shard {
                let Ok(child) = child else {
                    return true;
                };
                if child.path().is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// `runtime_guards.tofudb_authority_has_data`.
pub fn tofudb_authority_has_data(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    }
    let wal = path.join("active.wal");
    match fs::metadata(&wal) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => return true,
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return true,
    }
    content_store_has_files(&path.join("blocks"))
        || content_store_has_files(&path.join("payload-segments"))
}

/// `runtime_guards.sqlite_authority_bytes`.
pub fn sqlite_authority_bytes(data_dir: &Path) -> Option<i64> {
    let mut total: u64 = 0;
    for name in ["tofu.db", "tofu.db-wal"] {
        let path = data_dir.join(name);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => total = total.saturating_add(meta.len()),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Some(-1),
        }
    }
    (total > 0).then_some(total as i64)
}

/// The selected connection document, when a launch is given an existing authority.
pub fn configured_storage_connection(environment: &Env) -> Option<&str> {
    environment
        .get("TOFU_STORAGE_CONNECTION_FILE")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// `runtime_guards.load_deployment_configuration(environment).storage_backend`
/// for storage preparation checks.
pub fn deployment_storage_backend(project: &Path, environment: &Env) -> Result<String, String> {
    let mode = environment
        .get("TOFU_DEPLOYMENT_MODE")
        .filter(|v| !v.is_empty())
        .map(String::as_str)
        .unwrap_or("personal")
        .trim()
        .to_ascii_lowercase();
    if mode != "personal" && mode != "distributed" {
        return Err("TOFU_DEPLOYMENT_MODE must be exactly personal or distributed".into());
    }
    let role = environment
        .get("TOFU_PROCESS_ROLE")
        .filter(|v| !v.is_empty())
        .map(String::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    if !VALID_PROCESS_ROLES.contains(&role.as_str()) {
        return Err(format!(
            "TOFU_PROCESS_ROLE must be one of: {}",
            VALID_PROCESS_ROLES.join(", ")
        ));
    }

    let mut removed: Vec<&str> = environment
        .iter()
        .filter(|(name, value)| {
            !value.trim().is_empty()
                && !DAEMON_ENV_PASSTHROUGH.contains(&name.as_str())
                && (REMOVED_DEPLOYMENT_ENV.contains(&name.as_str())
                    || name.starts_with("TOFU_DB_")
                    || name.starts_with("CHATUI_"))
        })
        .map(|(name, _)| name.as_str())
        .collect();
    removed.sort_unstable();
    if !removed.is_empty() {
        return Err(format!(
            "removed deployment configuration is set: {}",
            removed.join(", ")
        ));
    }

    if mode == "distributed" {
        return Ok("postgres".to_owned());
    }

    if !PERSONAL_PROCESS_ROLES.contains(&role.as_str()) {
        return Err(format!(
            "personal mode requires one of: {}",
            PERSONAL_PROCESS_ROLES.join(", ")
        ));
    }
    let unexpected: Vec<&str> = [
        "TOFU_DISTRIBUTED_PREVIEW_MODE",
        "TOFU_POSTGRES_DSN_FILE",
        "TOFU_REDIS_URL_FILE",
        "TOFU_REPLICA_ID",
    ]
    .into_iter()
    .filter(|name| {
        environment
            .get(*name)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    })
    .collect();
    if !unexpected.is_empty() {
        return Err(format!(
            "distributed-only configuration is set in personal mode: {}",
            unexpected.join(", ")
        ));
    }

    let explicit_backend = environment
        .get("TOFU_PERSONAL_STORAGE_BACKEND")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let backend = if !explicit_backend.is_empty() {
        explicit_backend
    } else {
        let mut resolution = environment.clone();
        let ambient = envpolicy::process_environment();
        for key in ["TOFU_DATA_DIR", "TOFU_DATA_LAYOUT"] {
            if !resolution.contains_key(key) {
                if let Some(val) = ambient.get(key) {
                    resolution.insert(key.to_owned(), val.clone());
                }
            }
        }
        let data_dir = datapaths::runtime_base(project, &resolution).join("data");
        if tofudb_authority_has_data(&data_dir.join("tofudb-authority")) {
            PERSONAL_STORAGE_DEFAULT_BACKEND.to_owned()
        } else if sqlite_authority_bytes(&data_dir).is_some() {
            "sqlite".to_owned()
        } else {
            PERSONAL_STORAGE_DEFAULT_BACKEND.to_owned()
        }
    };
    if backend != "sqlite" && backend != "tofudb" {
        return Err("TOFU_PERSONAL_STORAGE_BACKEND must be sqlite or tofudb".into());
    }
    let transport = environment
        .get("TOFUDB_TRANSPORT")
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "auto".to_owned());
    if !matches!(transport.as_str(), "auto" | "daemon" | "embedded") {
        return Err("TOFUDB_TRANSPORT must be auto, daemon or embedded".into());
    }
    if transport == "embedded" && backend != "tofudb" {
        return Err(
            "TOFUDB_TRANSPORT=embedded requires TOFU_PERSONAL_STORAGE_BACKEND=tofudb".into(),
        );
    }
    Ok(backend)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_retention_setting_has_a_personal_default_and_no_non_retention_key_does() {
        let policy = resource_policy();
        let snap = MemoryDiskSnapshot {
            effective_memory_capacity_mb: Some(8192),
            effective_memory_available_mb: Some(4096),
            disk_total_mb: Some(500 * 1024),
            disk_free_mb: Some(100 * 1024),
        };
        let retention = personal_retention_defaults(&snap, &policy.personal_fallbacks);
        let expected_retention: BTreeSet<String> = policy
            .classes
            .iter()
            .filter(|(_, class)| **class == ResourceClass::Retention)
            .map(|(name, _)| name.clone())
            .collect();
        let actual_retention: BTreeSet<String> = retention.keys().cloned().collect();
        assert_eq!(actual_retention, expected_retention);
    }

    #[test]
    fn server_environment_whitelists_the_native_budget_and_lifecycle_contracts() {
        let budget: BTreeSet<_> = resource_policy().classes.keys().cloned().collect();
        let base: BTreeSet<_> = SERVER_ENV_BASE_KEYS
            .iter()
            .map(|key| (*key).to_owned())
            .collect();
        let allowed = server_env_keys();
        assert_eq!(allowed, base.union(&budget).cloned().collect());
        for lifecycle_key in ["PORT", "BIND_HOST", "TOFU_TLS"] {
            assert!(allowed.contains(lifecycle_key));
        }
        for ambient_only in [
            "LD_PRELOAD",
            "PATH",
            "CODEX_HOME",
            RESOURCE_BUDGET_POLICY_ENV,
        ] {
            assert!(
                !allowed.contains(ambient_only),
                "serverEnv unexpectedly forwards {ambient_only}"
            );
        }
    }

    #[test]
    fn install_process_resource_defaults_respects_overrides_and_upgrades_old_policy() {
        let project = Path::new("/tmp/nonexistent-tofu-policy-test");
        let snap = MemoryDiskSnapshot {
            effective_memory_capacity_mb: Some(8192),
            effective_memory_available_mb: Some(4096),
            disk_total_mb: Some(500 * 1024),
            disk_free_mb: Some(100 * 1024),
        };
        let mut env = Env::new();
        env.insert("TOFU_AGENT_WORKERS".into(), "99".into());
        install_process_resource_defaults(project, &mut env, Some(&snap));
        assert_eq!(env.get("TOFU_AGENT_WORKERS").unwrap(), "99");
        assert_eq!(env.get("TOFU_MALLOC_ARENA_MAX").unwrap(), "8");
        assert_eq!(env.get("MALLOC_ARENA_MAX").unwrap(), "8");
        assert_eq!(
            env.get(RESOURCE_BUDGET_POLICY_ENV).unwrap(),
            RESOURCE_BUDGET_POLICY_VERSION
        );
        assert!(!env.contains_key("TOFU_MAX_INFLIGHT_TASKS"));
        assert!(!env.contains_key("TOFU_NUMERIC_THREADS"));
        let auto = env.get(RESOURCE_BUDGET_AUTOMATIC_ENV).unwrap();
        assert!(!auto.split(',').any(|k| k == "TOFU_AGENT_WORKERS"));
        assert!(auto.split(',').any(|k| k == "TOFU_MALLOC_ARENA_MAX"));

        // Older policy generation discards only its automatic values and keeps explicit ones.
        env.insert(RESOURCE_BUDGET_POLICY_ENV.into(), "2025-01-01.0".into());
        env.insert("TOFU_RETIRED_AUTOMATIC_KEY".into(), "123".into());
        env.insert(
            RESOURCE_BUDGET_AUTOMATIC_ENV.into(),
            "TOFU_RETIRED_AUTOMATIC_KEY,TOFU_MALLOC_ARENA_MAX,TOFU_LOG_TOTAL_BUDGET_MB".into(),
        );
        env.insert("TOFU_LOG_TOTAL_BUDGET_MB".into(), "999".into());
        install_process_resource_defaults(project, &mut env, Some(&snap));
        assert!(!env.contains_key("TOFU_RETIRED_AUTOMATIC_KEY"));
        assert_eq!(env.get("TOFU_AGENT_WORKERS").unwrap(), "99");
        assert_eq!(env.get("TOFU_LOG_TOTAL_BUDGET_MB").unwrap(), "256");
    }

    #[test]
    fn compose_layers_dotenv_manager_server_env_and_shared_storage_transport() {
        let root = std::env::temp_dir().join(format!("tofu-rp-compose-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("contracts")).unwrap();
        fs::write(root.join("contracts/worker_job_lifecycle_v1.json"), "{}").unwrap();
        fs::write(
            root.join(".env"),
            "TOFU_AGENT_QUEUE_CAPACITY=7\nLD_PRELOAD=/evil.so\nDYLD_INSERT_LIBRARIES=/evil.dylib\nPYTHONPATH=/evil\nPORT=15555\n",
        )
        .unwrap();
        let mut manager_values = Env::new();
        manager_values.insert("PORT".into(), "16000".into());
        manager_values.insert(
            "TOFU_PROJECT_PATH".into(),
            root.to_string_lossy().into_owned(),
        );
        manager_values.insert("TOFU_SUPERVISOR_PORT".into(), "18001".into());
        let mut server_env = Env::new();
        server_env.insert("PORT".into(), "17000".into());

        let result = compose(&root, &server_env, &manager_values);
        assert!(result.execution_enabled);
        assert_eq!(result.environment.get("PORT").unwrap(), "17000");
        assert_eq!(
            result.environment.get("TOFU_AGENT_QUEUE_CAPACITY").unwrap(),
            "7"
        );
        assert_eq!(
            result.environment.get("TOFUDB_TRANSPORT").unwrap(),
            "daemon"
        );
        assert_eq!(
            result
                .environment
                .get("TOFU_SUPERVISOR_PORT")
                .map(String::as_str),
            Some("18001")
        );
        assert_ne!(
            result.environment.get("LD_PRELOAD").map(String::as_str),
            Some("/evil.so")
        );
        assert_ne!(
            result
                .environment
                .get("DYLD_INSERT_LIBRARIES")
                .map(String::as_str),
            Some("/evil.dylib")
        );

        let mut embedded_env = Env::new();
        embedded_env.insert("TOFUDB_TRANSPORT".into(), "embedded".into());
        let embedded = compose(&root, &embedded_env, &manager_values);
        assert!(!embedded.execution_enabled);
        assert_eq!(
            embedded.environment.get("TOFUDB_TRANSPORT").unwrap(),
            "embedded"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_and_disk_probe_handles_explicit_cgroup_budget() {
        let snap = combine_memory_and_disk(
            (Some(64 * 1024 * MIB), Some(32 * 1024 * MIB)),
            (Some(8 * 1024 * MIB), Some(2 * 1024 * MIB)),
            (Some(500 * 1024 * MIB), Some(100 * 1024 * MIB)),
        );
        assert_eq!(snap.effective_memory_capacity_mb, Some(8192));
        assert_eq!(snap.effective_memory_available_mb, Some(6144));
        assert_eq!(snap.disk_total_mb, Some(500 * 1024));
        assert_eq!(snap.disk_free_mb, Some(100 * 1024));
    }
}
