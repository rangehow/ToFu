//! Periodic reconciliation loop, monitor lifecycle and external status queries.

use super::{
    cgroup_oom_kill_count, obj, reap_children_of_previous_image, value_text, LifecycleManager,
    DEFAULT_BOOT_GRACE, DEFAULT_WEDGE_STREAK,
};
use crate::front_door::FrontDoorChild;
use crate::json::{Object, ObjectExt};
use crate::mlog;
use crate::procfs::hostname;
use crate::server_binary;
use crate::timing::now;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

impl LifecycleManager {
    pub fn reconcile(&self) {
        let mut guard = self.lock();
        let s = &mut *guard;
        self.maintain_process_logs(s, false);
        reap_children_of_previous_image(Self::worker(s).i64_of("pid"));
        let mut status = self.lock_status(s);
        if !status.truthy("running") && s.state.str_of("desired") == "stopped" {
            if let Some(remembered) = self.remembered_worker_status(s) {
                status = remembered;
            }
        }
        let desired = s.state.str_of("desired").to_owned();
        if status.truthy("running") {
            if let Some(error) = self.identity_error(s, &status) {
                Self::set_observed(s, "conflict", &error);
                self.save_logged(s);
                return;
            }
            self.reconcile_live_worker_port(s, &status);
        }
        let (conflict, foreign) = self.port_conflict(s, &status);
        if conflict {
            let owner = if foreign.is_empty() {
                "an unknown process".to_owned()
            } else {
                format!("pid(s) {foreign:?}")
            };
            let message = format!("port {} owned by {owner}", self.port(s));
            Self::set_observed(s, "conflict", &message);
            self.save_logged(s);
            return;
        }
        if desired == "stopped" {
            if status.truthy("running") {
                s.state.insert(
                    "pendingWorkerExitIntent".into(),
                    json!({"pid": status.get("pid"), "host": hostname(), "reason": "manual", "requestedAt": now(), "recoverySource": ""}),
                );
                Self::set_observed(s, "stopping", "");
                self.save_logged(s);
                let (ok, _, error) = self.terminate(s, &status);
                if !ok {
                    Self::set_observed(s, "conflict", &error);
                    self.save_logged(s);
                    return;
                }
            }
            self.settle_departed_worker(s);
            self.stop_front_door(s);
            if let Err(error) = self.stop_resident_services(s) {
                Self::set_observed(
                    s,
                    "conflict",
                    &format!("resident service shutdown incomplete: {error}"),
                );
                self.save_logged(s);
                return;
            }
            s.state.insert("pendingWorkerExitIntent".into(), json!({}));
            s.state.insert("storageBlocker".into(), json!({}));
            Self::set_observed(s, "stopped", "");
            self.save_logged(s);
            return;
        }
        if status.truthy("running") {
            let pid = status.i64_of("pid").unwrap_or(0);
            match self.recover_native_storage_service(s, pid) {
                Err(error) => {
                    Self::set_observed(
                        s,
                        "degraded",
                        &format!("native storage recovery failed: {error}"),
                    );
                    self.save_logged(s);
                    return;
                }
                Ok(false) => {
                    mlog!(
                        Warning,
                        "native storage host is not serving worker pid={pid}; draining the worker to restart the storage generation"
                    );
                    self.stop_locked(s, "native-storage-recovery", true);
                    return;
                }
                Ok(true) => {}
            }
            Self::remember_worker(s, &status, "");
            let execution_ready = self.recover_execution_service(s);
            let front_door_error = self.reconcile_front_door(s);
            let probe = self.http_probe(s, pid);
            if probe.truthy("liveness") && probe.truthy("ready") {
                let unready_since = s.state.f64_of("unreadySince");
                if unready_since > 0.0 {
                    s.state.insert("unreadySince".into(), json!(0.0));
                    mlog!(
                        Info,
                        "worker pid={pid} is ready again after {:.0}s unready",
                        (now() - unready_since).max(0.0)
                    );
                }
                if !execution_ready {
                    self.save_logged(s);
                    return;
                }
                if !front_door_error.is_empty() {
                    Self::set_observed(s, "degraded", &front_door_error);
                    self.save_logged(s);
                    return;
                }
                let recovered_from = s.state.f64_of("activeFailureAt");
                let at = now();
                if recovered_from > 0.0 {
                    let elapsed = (at - recovered_from).max(0.0);
                    s.state.insert("lastRecoveredAt".into(), json!(at));
                    s.state.insert(
                        "lastRecoverySeconds".into(),
                        json!((elapsed * 1000.0).round() / 1000.0),
                    );
                    s.state.insert("activeFailureAt".into(), json!(0.0));
                    mlog!(
                        Info,
                        "worker recovered pid={pid} in {elapsed:.3}s after failure"
                    );
                }
                if !s.state.truthy("workerReadyLoggedAt") {
                    s.state.insert("workerReadyLoggedAt".into(), json!(at));
                    let spawned = Self::worker(s).f64_of("spawnedAt");
                    let boot = (spawned > 0.0).then(|| (at - spawned).max(0.0));
                    let launch = if s.state.str_of("launchSource").is_empty() {
                        "unknown".to_owned()
                    } else {
                        s.state.str_of("launchSource").to_owned()
                    };
                    mlog!(
                        Info,
                        "worker ready pid={pid} source={launch}{}{}",
                        boot.map(|b| format!(" bootTime={b:.1}s"))
                            .unwrap_or_default(),
                        Self::trace_total_suffix(s)
                    );
                    let since_request = s
                        .trace_requested_at
                        .filter(|r| *r > 0.0)
                        .map(|r| ((now() - r) * 10.0).round() / 10.0);
                    self.record_lead_audit(
                        "restart_outcome",
                        &obj(json!({"outcome": "ready", "pid": pid, "source": launch,
                                    "bootSeconds": boot.map(|b| (b * 10.0).round() / 10.0), "secondsSinceRequest": since_request})),
                    );
                    self.remember_known_good(s);
                    let runtime = s.state.obj_of("workerRuntime");
                    let revision = runtime.str_of("sourceRevision");
                    if !revision.is_empty() {
                        let server = server_binary::PreparedServer {
                            binary: PathBuf::from(runtime.str_of("binaryPath")),
                            sha256: runtime.str_of("binarySha256").to_owned(),
                            source_revision: Some(revision.to_owned()),
                            fingerprints_path: self
                                .project
                                .join("data")
                                .join(crate::fingerprint::BINARY_FINGERPRINTS_FILE),
                        };
                        if let Err(error) = server_binary::retain_ready(&self.project, pid, &server)
                        {
                            mlog!(Warning, "Could not retain ready Rust executable: {error}");
                        }
                    }
                }
                let history = self.recent_failure_times(s, at);
                s.state.insert("failureHistory".into(), json!(history));
                if let Some(count) = cgroup_oom_kill_count() {
                    s.state
                        .insert("lastCgroupOomKillCount".into(), json!(count));
                }
                s.state.insert("consecutiveFailures".into(), json!(0));
                s.state.insert("nextRetryAt".into(), json!(0.0));
                s.state.insert("wedgeSince".into(), json!(0.0));
                s.state.insert("lastError".into(), json!(""));
                Self::set_observed(s, "running", "");
                self.save_logged(s);
                return;
            }
            if probe.truthy("liveness") {
                s.state.insert("wedgeSince".into(), json!(0.0));
                if self.recover_generation_that_never_served(s, pid) {
                    return;
                }
                let error = if probe.truthy("readinessError") {
                    probe.str_of("readinessError").to_owned()
                } else {
                    "application readiness probe failed".into()
                };
                self.note_unready_worker(s, pid, &error);
                self.save_logged(s);
                return;
            }
            let Some(age) = self.heartbeat_stale_age(s, pid) else {
                let error = if probe.truthy("livenessError") {
                    probe.str_of("livenessError").to_owned()
                } else {
                    "identity liveness failed".into()
                };
                Self::set_observed(s, "degraded", &format!("{error}; heartbeat not stale"));
                self.save_logged(s);
                return;
            };
            let first = s.state.f64_of("wedgeSince");
            if first == 0.0 {
                s.state.insert("wedgeSince".into(), json!(now()));
                Self::set_observed(
                    s,
                    "degraded",
                    &format!("possible wedge; heartbeat stale {age:.0}s"),
                );
                self.save_logged(s);
                return;
            }
            if now() - first < DEFAULT_WEDGE_STREAK {
                self.save_logged(s);
                return;
            }
            let error = format!(
                "worker pid {pid} preserved during event-loop stall; health probes and heartbeat remain unavailable; waiting for in-place recovery"
            );
            if s.state.str_of("lastError") != error {
                mlog!(Error, "{error} (heartbeat stale {age:.0}s)");
            }
            Self::set_observed(s, "degraded", &error);
            self.save_logged(s);
            return;
        }
        if Self::launcher_is_alive(s) {
            if Self::worker_within_boot_grace(s) {
                Self::set_observed(s, "starting", "");
                self.save_logged(s);
                return;
            }
            let error = format!(
                "worker pid {} is alive but holds no instance lock {DEFAULT_BOOT_GRACE:.0}s after spawn; retained, no second worker is started",
                value_text(&Self::worker(s)["pid"])
            );
            if s.state.str_of("lastError") != error {
                mlog!(Error, "{error}");
            }
            Self::set_observed(s, "degraded", &error);
            self.save_logged(s);
            return;
        }
        let foreign_owner = Self::foreign_owner(s, &status);
        if !foreign_owner.is_empty() {
            if s.state.str_of("lastError") != foreign_owner {
                mlog!(Warning, "{foreign_owner}");
            }
            Self::set_observed(s, "conflict", &foreign_owner);
            return;
        }
        let prior_blocker = s.state.obj_of("storageBlocker");
        if !prior_blocker.is_empty() {
            let lease = self.active_storage_lease(s);
            if self.storage_lease_blocks_worker(&lease) {
                self.defer_for_storage_lease(s, &lease, prior_blocker.str_of("resumeSource"));
                return;
            }
            s.state.insert("storageBlocker".into(), json!({}));
            s.state.insert("lastError".into(), json!(""));
            let source = [
                prior_blocker.str_of("resumeSource"),
                s.state.str_of("pendingRecoverySource"),
            ]
            .into_iter()
            .find(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if prior_blocker.str_of("kind") == "offline_maintenance" {
                    "storage-maintenance-complete"
                } else {
                    "storage-lease-released"
                }
                .to_owned()
            });
            let retry_at = s.state.f64_of("nextRetryAt");
            if retry_at > 0.0 && now() < retry_at {
                Self::set_observed(
                    s,
                    "starting",
                    &format!("storage lease released; retrying at {retry_at:.3}"),
                );
                self.save_logged(s);
                return;
            }
            if retry_at > 0.0 {
                s.state.insert("nextRetryAt".into(), json!(0.0));
            }
            self.spawn(s, &source, None, false, false);
            return;
        }
        let pending = s.state.str_of("pendingRecoverySource").to_owned();
        if !pending.is_empty() {
            let lease = self.wait_for_stopped_sidecar_release(s);
            if self.storage_lease_blocks_worker(&lease) {
                self.defer_for_storage_lease(s, &lease, &pending);
                return;
            }
            self.spawn(s, &pending, None, false, false);
            return;
        }
        let departed = self.departed_worker_exit(s);
        if departed.str_of("kind") == "planned" {
            let reason = departed.str_of("reason").to_owned();
            let recovery = departed.str_of("recoverySource").to_owned();
            if reason == "manual" {
                s.state.insert("desired".into(), json!("stopped"));
            }
            self.record_planned_exit(
                s,
                &reason,
                departed.i64_of("pid"),
                departed.str_of("markerKey"),
                &recovery,
                departed.get("exitedAt").and_then(Value::as_f64),
            );
            if reason == "manual" {
                s.state.insert("storageBlocker".into(), json!({}));
                Self::set_observed(s, "stopped", "");
                s.state.insert("lastError".into(), json!(""));
                self.save_logged(s);
                return;
            }
            let lease = self.wait_for_stopped_sidecar_release(s);
            if self.storage_lease_blocks_worker(&lease) {
                self.defer_for_storage_lease(s, &lease, &recovery);
            } else {
                self.spawn(s, &recovery, None, false, false);
            }
            return;
        }
        if departed.truthy("failureReason") {
            s.state
                .insert("lastError".into(), json!(departed.str_of("failureReason")));
        }
        self.record_failure(
            s,
            departed.str_of("exitCause"),
            departed.str_of("failureReason"),
            departed.get("exitedAt").and_then(Value::as_f64),
        );
        if s.state.str_of("observed") == "crashloop" || Self::launcher_is_alive(s) {
            return;
        }
        let lease = self.wait_for_stopped_sidecar_release(s);
        if self.storage_lease_blocks_worker(&lease) {
            self.defer_for_storage_lease(s, &lease, "automatic-recovery");
        }
    }

    /// One monitor thread per project; it reconciles every interval.
    pub fn monitor_loop(self: Arc<Self>) {
        struct RunningGuard<'a>(&'a LifecycleManager);
        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                let (lock, cv) = &self.0.monitor_sync;
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.1 = false;
                cv.notify_all();
            }
        }
        {
            let (lock, _) = &self.monitor_sync;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.0 {
                return;
            }
            state.1 = true;
        }
        let _guard = RunningGuard(&self);
        {
            let mut s = self.lock();
            self.maintain_process_logs(&mut s, true);
        }
        let interval = Duration::from_secs_f64(self.monitor_interval);
        while !self.closed.load(Ordering::SeqCst) {
            {
                let (lock, cv) = &self.monitor_sync;
                let state = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (state, _) = cv
                    .wait_timeout_while(state, interval, |st| !st.0)
                    .unwrap_or_else(|e| e.into_inner());
                if state.0 {
                    break;
                }
            }
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.reconcile();
                self.prewarm_if_needed();
            }));
            match outcome {
                Ok(()) => {
                    let mut s = self.lock();
                    s.last_monitor_error.clear();
                    s.monitor_error_count = 0;
                }
                Err(panic) => {
                    let text = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|t| t.to_string()))
                        .unwrap_or_else(|| "panic".into());
                    let mut s = self.lock();
                    Self::set_observed(&mut s, "degraded", &format!("monitor error: {text}"));
                    let saved = self.save(&mut s);
                    let signature: String = text.chars().take(240).collect();
                    if signature == s.last_monitor_error {
                        s.monitor_error_count += 1;
                    } else {
                        s.last_monitor_error = signature;
                        s.monitor_error_count = 1;
                    }
                    let occurrence = s.monitor_error_count;
                    if occurrence.is_power_of_two() {
                        mlog!(
                            Error,
                            "lifecycle monitor reconcile failed (occurrences={occurrence}, degraded_state_saved={}): {text}",
                            if saved.is_ok() { "True" } else { "False" }
                        );
                        if let Err(error) = saved {
                            mlog!(
                                Warning,
                                "lifecycle monitor could not persist degraded state: {error}"
                            );
                        }
                    }
                }
            }
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let (lock, cv) = &self.monitor_sync;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = true;
        cv.notify_all();
        let timeout = Duration::from_secs_f64((self.monitor_interval + 1.0).max(1.0));
        let deadline = Instant::now() + timeout;
        while state.1 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, result) = cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            if result.timed_out() {
                break;
            }
        }
        drop(state);
        self.cancel_and_join_prewarm_for_close();
    }

    /// Writer descriptors of this manager's hosts that must survive `/reload`.
    pub fn exec_retained_descriptors(&self) -> Vec<i32> {
        [
            self.storage.exec_retained_descriptor(),
            self.execution.exec_retained_descriptor(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Whether a worker serves (used by ownership loss retirement).
    pub fn worker_running(&self) -> bool {
        let s = self.lock();
        self.lock_status(&s).truthy("running")
    }

    /// Whether an optional front-door child is alive (used by ownership loss retirement).
    pub fn front_door_running(&self) -> bool {
        let mut s = self.lock();
        s.front_door.as_mut().is_some_and(FrontDoorChild::is_alive)
    }

    /// Exposed for tests.
    pub fn state_snapshot(&self) -> Object {
        self.lock().state.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::net::TcpListener;
    use std::process::{Command, Stdio};

    struct ScratchManager {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
    }

    impl ScratchManager {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-reconcile-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            if dir.exists() {
                std::fs::remove_dir_all(&dir).expect("clean prior scratch");
            }
            std::fs::create_dir_all(dir.join("data")).expect("create data dir");
            std::fs::write(dir.join("data/.keep"), "")
                .expect("populate data dir for intree layout");
            std::fs::write(dir.join(".env"), "TOFU_DATA_LAYOUT=intree\n").expect("write .env");
            let mgr = LifecycleManager::new(&dir, dir.clone()).expect("construct manager");
            Self { dir, mgr }
        }
    }

    impl Drop for ScratchManager {
        fn drop(&mut self) {
            if self.dir.exists() {
                std::fs::remove_dir_all(&self.dir).expect("cleanup scratch");
            }
        }
    }

    #[test]
    fn reconcile_desired_stopped_clears_blockers_settles_departed_and_persists_stopped() {
        let fx = ScratchManager::new("stopped");
        {
            let mut s = fx.mgr.lock();
            // Pick a free ephemeral port so nothing conflicts with the host.
            let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
            let free_port = probe.local_addr().expect("addr").port();
            drop(probe);
            s.state.insert("port".into(), json!(free_port));
            s.state.insert("desired".into(), json!("stopped"));
            s.state.insert(
                "worker".into(),
                json!({"pid": 999_999_999, "host": hostname(), "spawnedAt": now() - 10.0}),
            );
            s.state.insert(
                "storageBlocker".into(),
                json!({"held": true, "kind": "unknown"}),
            );
            s.state.insert(
                "pendingWorkerExitIntent".into(),
                json!({"pid": 999_999_999, "reason": "manual"}),
            );
        }

        fx.mgr.reconcile();
        let snap = fx.mgr.state_snapshot();
        assert_eq!(snap.str_of("observed"), "stopped");
        assert!(snap.obj_of("worker").is_empty());
        assert!(snap.obj_of("storageBlocker").is_empty());
        assert!(snap.obj_of("pendingWorkerExitIntent").is_empty());
        assert_eq!(snap.i64_of("workerFailureCount"), Some(1));
        assert_eq!(snap.str_of("lastWorkerExitKind"), "failure");
        assert!(fx.mgr.state_path.is_file());
    }

    #[test]
    fn reconcile_reports_port_conflict_when_foreign_listener_holds_port() {
        let fx = ScratchManager::new("port-conflict");
        let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
        let busy_port = occupied.local_addr().expect("addr").port();
        {
            let mut s = fx.mgr.lock();
            s.state.insert("port".into(), json!(busy_port));
            s.state.insert("desired".into(), json!("running"));
        }

        fx.mgr.reconcile();
        let snap = fx.mgr.state_snapshot();
        assert_eq!(snap.str_of("observed"), "conflict");
        assert!(
            snap.str_of("lastError")
                .contains(&format!("port {busy_port} owned by")),
            "unexpected conflict message: {}",
            snap.str_of("lastError")
        );
        assert!(
            snap.str_of("lastError")
                .contains(&std::process::id().to_string()),
            "expected owning PID in error: {}",
            snap.str_of("lastError")
        );
        drop(occupied);
    }

    #[test]
    fn reconcile_desired_running_transitions_manual_clean_exit_to_stopped_without_failure() {
        let fx = ScratchManager::new("manual-exit");
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        let free_port = probe.local_addr().expect("addr").port();
        drop(probe);
        let t = now();
        {
            let mut s = fx.mgr.lock();
            s.state.insert("port".into(), json!(free_port));
            s.state.insert("desired".into(), json!("running"));
            s.state.insert(
                "worker".into(),
                json!({"pid": 999_999_999, "host": hostname(), "spawnedAt": t - 10.0}),
            );
            let storage_dir = fx.mgr.storage_data_dir(&s);
            std::fs::create_dir_all(&storage_dir).expect("create storage dir");
            std::fs::write(
                storage_dir.join(".server_shutdown.json"),
                json!({
                    "state": "clean",
                    "pid": 999_999_999,
                    "host": hostname(),
                    "reason": "manual",
                    "clean_ts": t - 1.0,
                })
                .to_string(),
            )
            .expect("write manual clean exit marker");
        }

        fx.mgr.reconcile();
        let snap = fx.mgr.state_snapshot();
        assert_eq!(snap.str_of("desired"), "stopped");
        assert_eq!(snap.str_of("observed"), "stopped");
        assert_eq!(snap.i64_of("plannedExitCount"), Some(1));
        assert_eq!(snap.i64_of("workerFailureCount"), Some(0));
        assert_eq!(snap.str_of("lastWorkerExitReason"), "manual");
        assert!(snap.obj_of("worker").is_empty());
    }

    #[test]
    fn reconcile_desired_running_detects_foreign_host_owner_and_live_launcher_boot_grace() {
        let fx = ScratchManager::new("foreign-and-boot");
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        let free_port = probe.local_addr().expect("addr").port();
        drop(probe);

        // 1. Worker recorded on a different host -> conflict without starting another worker.
        {
            let mut s = fx.mgr.lock();
            s.state.insert("port".into(), json!(free_port));
            s.state.insert("desired".into(), json!("running"));
            s.state.insert(
                "worker".into(),
                json!({"pid": 12345, "host": "remote-host.invalid"}),
            );
        }
        fx.mgr.reconcile();
        let snap = fx.mgr.state_snapshot();
        assert_eq!(snap.str_of("observed"), "conflict");
        assert!(snap.str_of("lastError").contains("remote-host.invalid"));

        // 2. Live server-like launcher process without instance lock: starting within boot grace,
        //    degraded after boot grace expires (and still retained, not replaced).
        //    `sh -c "read _"` blocks inside sh itself without forking any grandchild process.
        let mut child = Command::new("sh")
            .args(["-c", "read _", "tofu-server"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn server-like launcher");
        let pid = i64::from(child.id());
        let ticks = crate::procfs::start_ticks(pid).expect("child ticks");
        {
            let mut s = fx.mgr.lock();
            s.state.insert(
                "worker".into(),
                json!({"pid": pid, "host": hostname(), "processStartTime": ticks, "spawnedAt": now()}),
            );
        }
        fx.mgr.reconcile();
        assert_eq!(fx.mgr.state_snapshot().str_of("observed"), "starting");

        {
            let mut s = fx.mgr.lock();
            s.state["worker"]["spawnedAt"] = json!(now() - DEFAULT_BOOT_GRACE - 10.0);
        }
        fx.mgr.reconcile();
        let degraded = fx.mgr.state_snapshot();
        assert_eq!(degraded.str_of("observed"), "degraded");
        assert!(
            degraded
                .str_of("lastError")
                .contains("holds no instance lock"),
            "unexpected error: {}",
            degraded.str_of("lastError")
        );
        assert_eq!(degraded["worker"]["pid"], json!(pid));

        child.kill().expect("kill helper child");
        let _status = child.wait().expect("reap helper child");
    }

    #[test]
    fn reconcile_handles_storage_blocker_deferral_release_and_crashloop_transition() {
        let fx = ScratchManager::new("blocker-and-crashloop");
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        let free_port = probe.local_addr().expect("addr").port();
        drop(probe);

        let storage_dir = {
            let mut s = fx.mgr.lock();
            s.state.insert("port".into(), json!(free_port));
            s.state.insert("desired".into(), json!("running"));
            s.state.insert(
                "storageBlocker".into(),
                json!({"held": true, "kind": "offline_maintenance", "resumeSource": "manual"}),
            );
            fx.mgr.storage_data_dir(&s)
        };
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(storage_dir.join(".storage-sidecar.lock"))
            .expect("open lock");
        lock_file.lock().expect("acquire flock");
        std::fs::write(
            storage_dir.join(".storage-sidecar-lease.json"),
            json!({"owner_kind": "offline_maintenance", "owner_label": "SQLite deep clean", "host": hostname()})
                .to_string(),
        )
        .expect("write lease stamp");

        // Active lease keeps manager deferred in maintenance state.
        fx.mgr.reconcile();
        assert_eq!(fx.mgr.state_snapshot().str_of("observed"), "maintenance");

        // Releasing the lease with a future nextRetryAt clears storageBlocker and waits in starting.
        lock_file.unlock().expect("unlock flock explicitly");
        drop(lock_file);
        {
            let mut s = fx.mgr.lock();
            s.state.insert("nextRetryAt".into(), json!(now() + 30.0));
        }
        fx.mgr.reconcile();
        let after_release = fx.mgr.state_snapshot();
        assert!(after_release.obj_of("storageBlocker").is_empty());
        assert_eq!(after_release.str_of("observed"), "starting");
        assert!(after_release
            .str_of("lastError")
            .starts_with("storage lease released; retrying at"));

        // Crash at failure budget ceiling enters crashloop and pauses automatic recovery.
        {
            let mut s = fx.mgr.lock();
            let t = now();
            let prior: Vec<Value> = (0..(fx.mgr.max_failures - 1))
                .map(|i| json!(t - 10.0 + i as f64))
                .collect();
            s.state.insert("failureHistory".into(), Value::Array(prior));
            s.state.insert("nextRetryAt".into(), json!(0.0));
            s.state.insert(
                "worker".into(),
                json!({"pid": 999_999_999, "host": hostname(), "spawnedAt": t - 5.0}),
            );
        }
        fx.mgr.reconcile();
        let crashed = fx.mgr.state_snapshot();
        assert_eq!(crashed.str_of("observed"), "crashloop");
        assert_eq!(crashed.f64_of("nextRetryAt"), 0.0);
        assert!(crashed.str_of("lastError").contains("recovery paused"));
    }

    #[test]
    fn monitor_loop_exits_promptly_when_closed() {
        let fx = ScratchManager::new("monitor-close");
        let mgr = fx.mgr.clone();
        let handle = std::thread::spawn(move || mgr.monitor_loop());
        fx.mgr.close();
        handle.join().expect("monitor thread joined cleanly");
    }
}
