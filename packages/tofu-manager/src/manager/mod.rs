//! The lifecycle state machine (`server_manager.LifecycleManager`).
//!
//! One project's desired/observed server state, its worker generation, the
//! resident storage and execution hosts, and the restart commit point:
//! every refusal is decided while the old worker serves; once it stopped,
//! the manager drives the replacement to a serving worker, charging failures
//! to the windowed failure budget (docs/modules/infra_runtime.md, "A restart
//! that stopped its old server always ends serving").
//!
//! The state file `data/server-manager-state.json` keeps schema version 1.

mod exit_accounting;
mod identity;
mod lifecycle_ops;
mod prewarm;
mod readiness_and_leases;
mod reconcile;
mod recovery;
mod services;
mod spawn;
mod state;
mod storage_selection;
pub use storage_selection::bind_install_storage;

use crate::datapaths;
use crate::envpolicy::{self, Env};
use crate::json::{read_object, Object, ObjectExt};
use crate::mlog;
use crate::procfs;
use crate::resident::{Kind, ResidentService};
use crate::resource_policy;
use crate::server_binary;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

pub const STATE_VERSION: i64 = 1;
pub const MANAGER_STATE_FILE: &str = "server-manager-state.json";
const DEFAULT_MONITOR_INTERVAL: f64 = 5.0;
const DEFAULT_BOOT_GRACE: f64 = 180.0;
const DEFAULT_WEDGE_STALE: f64 = 180.0;
const DEFAULT_WEDGE_STREAK: f64 = 120.0;
const DEFAULT_MAX_FAILURES: i64 = 5;
const DEFAULT_FAILURE_WINDOW: f64 = 120.0;
const DEFAULT_FAILURE_HISTORY_KEEP: usize = 50;
const DEFAULT_SIDECAR_LEASE_RELEASE_WAIT: f64 = 10.0;
const DEFAULT_ORPHAN_SIDECAR_REAP_WAIT: f64 = 15.0;
const DEFAULT_STORAGE_LEASE_POLL_INTERVAL: f64 = 0.1;
const DEFAULT_WORKER_SHUTDOWN_HARD_SECS: f64 = 30.0;
const WORKER_TERMINATE_TIMEOUT_MARGIN: f64 = 5.0;
const DEFAULT_EXIT_INTENT_WINDOW: f64 = 120.0;
const DEFAULT_BOOT_HEARTBEAT_GRACE: f64 = 180.0;
const LOG_MAINTENANCE_SECONDS: f64 = 900.0;
const SCRATCH_MAINTENANCE_SECONDS: f64 = 3600.0;
const CLEAN_WORKER_EXIT_REASONS: [&str; 4] = ["manual", "signal", "restart", "memory_recycle"];
const RESTART_IN_PROGRESS: [&str; 3] = ["started", "retrying", "deferred"];
const WORKER_BUDGET_STATUS_KEYS: [&str; 2] = ["TOFU_MAX_INFLIGHT_TASKS", "TOFU_AGENT_WORKERS"];
const RESOURCE_BUDGET_AUTOMATIC_ENV: &str = "TOFU_RESOURCE_BUDGET_AUTOMATIC_DEFAULTS";
const RETAINED_ENGINE_ENVIRONMENT: &str = "TOFU_STORAGE_RETAINED_ENGINE_SHA256";
const SOURCE_CHANGED_BEFORE_BOOT: &str = "source_changed_before_boot";
const CGROUP_OOM_EVENT_PATHS: [&str; 2] = [
    "/sys/fs/cgroup/memory.events",
    "/sys/fs/cgroup/memory/memory.oom_control",
];

/// Children present when this image started belong to an earlier image
/// (`/reload` re-execs in place); no `Child` here owns their exit.
static INHERITED_CHILDREN: Mutex<Vec<(i64, i64)>> = Mutex::new(Vec::new());

pub fn capture_inherited_children() {
    let mut found = Vec::new();
    if let Ok(threads) = std::fs::read_dir("/proc/self/task") {
        for thread in threads.flatten() {
            let Ok(text) = std::fs::read_to_string(thread.path().join("children")) else {
                continue;
            };
            for child in text
                .split_whitespace()
                .filter_map(|pid| pid.parse::<i64>().ok())
            {
                if let Some(ticks) = procfs::start_ticks(child) {
                    found.push((child, ticks));
                }
            }
        }
    }
    *INHERITED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner()) = found;
}

fn reap_children_of_previous_image(pending_worker: Option<i64>) {
    let mut inherited = INHERITED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let me = std::process::id().to_string();
    inherited.retain(|(pid, ticks)| {
        let Some(fields) = procfs::stat_fields(*pid) else { return false };
        if fields[1] != me || fields[19] != ticks.to_string() {
            return false;
        }
        if fields[0] == "Z" && Some(*pid) != pending_worker {
            if let Some(status) = procfs::reap_exited_child(*pid, *ticks) {
                mlog!(Info, "reaped child pid={pid} inherited from an earlier Supervisor image (wait status {status})");
                return false;
            }
        }
        true
    });
}

fn cgroup_oom_kill_count() -> Option<i64> {
    for path in CGROUP_OOM_EVENT_PATHS {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 2 && fields[0] == "oom_kill" {
                return fields[1].parse().ok();
            }
        }
    }
    None
}

fn boot_heartbeat_grace_seconds() -> f64 {
    std::env::var("TOFU_BOOT_HEARTBEAT_GRACE_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(DEFAULT_BOOT_HEARTBEAT_GRACE)
        .clamp(60.0, 900.0)
}

fn env_float(name: &str) -> Option<f64> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

fn env_from_value(value: Option<&Value>) -> Env {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), value_text(value)))
                .collect()
        })
        .unwrap_or_default()
}

fn env_value(env: &Env) -> Value {
    json!(env)
}

fn merge(mut base: Object, extra: Object) -> Object {
    for (key, value) in extra {
        base.insert(key, value);
    }
    base
}

fn obj(value: Value) -> Object {
    match value {
        Value::Object(map) => map,
        _ => Object::new(),
    }
}

fn int_of(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

/// A prepared launch carried across the commit point.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub environment: Env,
    pub storage_plan: Option<Value>,
    pub execution_plan: Option<Value>,
    pub server: Option<server_binary::PreparedServer>,
    /// One committed generation for every long-lived native process.
    pub runtime: Option<crate::runtime_binaries::PreparedRuntime>,
}

enum SpawnError {
    StorageLeaseStillHeld(Object),
    Failed(String),
}

pub struct Inner {
    pub state: Object,
    had_state: bool,
    state_needs_save: bool,
    last_persisted_structural: Option<String>,
    project_env: Env,
    worker_process: Option<Child>,
    replacement_inputs: Option<Prepared>,
    trace_requested_at: Option<f64>,
    last_monitor_error: String,
    monitor_error_count: u64,
    last_log_maintenance: Option<Instant>,
    last_scratch_maintenance: Option<Instant>,
    /// Worker generation `(pid, process_start_ticks)` whose full application
    /// surface has already been certified. Steady-state 5s monitor ticks skip
    /// unauthenticated `/api/v4/*` surface probes once certified.
    certified_surface_worker: Option<(i64, Option<i64>)>,
}

pub struct LifecycleManager {
    pub project: PathBuf,
    pub source_root: PathBuf,
    pub data_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub state_path: PathBuf,
    pub worker_log: PathBuf,
    pub storage: ResidentService,
    pub execution: ResidentService,
    server_env_keys: BTreeSet<String>,
    resource_budget_keys: BTreeSet<String>,
    resource_budget_policy_version: String,
    pub monitor_interval: f64,
    pub failure_window: f64,
    pub max_failures: i64,
    inner: Mutex<Inner>,
    /// On Windows, the write end of the worker's stdin pipe; closing it delivers
    /// a clean graceful-shutdown signal to `tofu-server` even under `CREATE_NO_WINDOW`.
    #[cfg(windows)]
    worker_control: Mutex<Option<(i64, std::process::ChildStdin)>>,
    /// Lock order across lifecycle preparation:
    /// `restart_operation` -> `restart_preparation` -> `prewarm_gate` -> `inner`.
    /// `restart_operation` is held for the whole restart so a second request is
    /// refused immediately instead of waiting behind or cancelling a prewarm.
    restart_operation: Mutex<()>,
    restart_preparation: Mutex<()>,
    prewarm_gate: Mutex<prewarm::PrewarmGate>,
    closed: AtomicBool,
    /// `(closed, monitor_running)` synchronized with `close()` so the monitor
    /// thread wakes immediately and finishes any in-flight subprocess (`ss`)
    /// before the manager exits (matching Python `server_manager.LifecycleManager.close`).
    monitor_sync: (Mutex<(bool, bool)>, Condvar),
}

impl LifecycleManager {
    pub fn new(project: &Path, source_root: PathBuf) -> Result<Arc<Self>, String> {
        let project = std::fs::canonicalize(project)
            .map(crate::win32::normalize_path)
            .map_err(|e| format!("{}: {e}", project.display()))?;
        let monitor_interval = env_float("TOFU_MANAGER_INTERVAL")
            .unwrap_or(DEFAULT_MONITOR_INTERVAL)
            .max(0.2);
        let failure_window = env_float("TOFU_MANAGER_FAILURE_WINDOW_SECS")
            .unwrap_or(DEFAULT_FAILURE_WINDOW)
            .clamp(30.0, 3600.0);
        let max_failures = std::env::var("TOFU_MANAGER_MAX_FAILURES")
            .ok()
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_MAX_FAILURES)
            .clamp(2, 100);
        // A packaged app may be installed read-only or inside a macOS bundle;
        // the launcher then names a writable runtime root explicitly. Without
        // that declaration the manager keeps the checkout's own data/logs.
        let environment = envpolicy::process_environment();
        let runtime_base = if environment
            .get("TOFU_DATA_DIR")
            .is_some_and(|value| !value.trim().is_empty())
        {
            datapaths::runtime_base(&project, &environment)
        } else {
            project.clone()
        };
        let data_dir = runtime_base.join("data");
        let logs_dir = runtime_base.join("logs");
        let manager = LifecycleManager {
            state_path: data_dir.join(MANAGER_STATE_FILE),
            worker_log: logs_dir.join("server-console.log"),
            storage: ResidentService::new(Kind::Storage, &project)
                .with_runtime_dirs(data_dir.clone(), logs_dir.clone()),
            execution: ResidentService::new(Kind::Execution, &project)
                .with_runtime_dirs(data_dir.clone(), logs_dir.clone())
                .with_source_root(source_root.clone()),
            data_dir,
            logs_dir,
            source_root,
            server_env_keys: resource_policy::server_env_keys(),
            resource_budget_keys: resource_policy::resource_budget_keys(),
            resource_budget_policy_version: resource_policy::RESOURCE_BUDGET_POLICY_VERSION
                .to_owned(),
            monitor_interval,
            failure_window,
            max_failures,
            inner: Mutex::new(Inner {
                state: Object::new(),
                had_state: false,
                state_needs_save: false,
                last_persisted_structural: None,
                project_env: Env::new(),
                worker_process: None,
                replacement_inputs: None,
                trace_requested_at: None,
                last_monitor_error: String::new(),
                monitor_error_count: 0,
                last_log_maintenance: None,
                last_scratch_maintenance: None,
                certified_surface_worker: None,
            }),
            #[cfg(windows)]
            worker_control: Mutex::new(None),
            closed: AtomicBool::new(false),
            restart_operation: Mutex::new(()),
            restart_preparation: Mutex::new(()),
            prewarm_gate: Mutex::new(prewarm::PrewarmGate::default()),
            monitor_sync: (Mutex::new((false, false)), Condvar::new()),
            project,
        };
        {
            let mut s = manager.lock();
            s.project_env = manager.project_server_env();
            let loaded = read_object(&manager.state_path);
            s.had_state = loaded.i64_of("version") == Some(STATE_VERSION);
            s.state = manager.load_state(&mut s, loaded);
            let mut prewarm = s.state.obj_of("prewarm");
            if prewarm.str_of("status") == "building" {
                prewarm.insert("status".into(), json!("interrupted"));
                prewarm.insert(
                    "error".into(),
                    json!("the manager restarted before the prewarm finished"),
                );
                s.state.insert("prewarm".into(), Value::Object(prewarm));
                s.state_needs_save = true;
            }
            if s.state_needs_save {
                manager.save(&mut s)?;
            } else if s.had_state && manager.state_path.is_file() {
                s.last_persisted_structural = Some(Self::structural_state_fingerprint(&s.state));
            }
        }
        manager.adopt_existing();
        Ok(Arc::new(manager))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::truthy;

    #[test]
    fn retry_delay_doubles_to_the_minute_cap() {
        assert_eq!(LifecycleManager::failure_retry_delay(1, 1), 2.0);
        assert_eq!(LifecycleManager::failure_retry_delay(1, 3), 8.0);
        assert_eq!(LifecycleManager::failure_retry_delay(9, 2), 60.0);
    }

    #[test]
    fn storage_blocker_messages_name_the_holder() {
        let lease =
            obj(json!({"label": "Storage sidecar", "pid": 42, "kind": "storage_authority_sql"}));
        assert_eq!(
            LifecycleManager::storage_blocker_message(&lease),
            "Storage sidecar (PID 42) holds the storage lease; refusing to start a second storage authority"
        );
        let maintenance =
            obj(json!({"label": "SQLite deep clean", "host": "h", "kind": "offline_maintenance"}));
        assert!(LifecycleManager::storage_blocker_message(&maintenance)
            .ends_with("resume automatically after maintenance"));
    }

    #[test]
    fn value_text_matches_python_str_for_scalars() {
        assert_eq!(value_text(&json!(null)), "None");
        assert_eq!(value_text(&json!(true)), "True");
        assert_eq!(value_text(&json!(5)), "5");
        assert_eq!(value_text(&json!("x")), "x");
    }

    #[test]
    fn truthiness_follows_python() {
        assert!(!truthy(Some(&json!({}))));
        assert!(truthy(Some(&json!({"a": 1}))));
        assert!(!truthy(Some(&json!(0.0))));
    }

    #[test]
    fn env_float_rejects_non_finite_values() {
        let key = "TOFU_TEST_NON_FINITE_FLOAT_MANAGER";
        for bad in ["inf", "-inf", "NaN", "infinity"] {
            std::env::set_var(key, bad);
            assert_eq!(env_float(key), None, "must reject {bad}");
        }
        std::env::set_var(key, "2.5");
        assert_eq!(env_float(key), Some(2.5));
        std::env::remove_var(key);
    }
}
