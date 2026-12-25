//! Periodic reconciliation loop, monitor lifecycle and external status queries.

use super::{
    cgroup_oom_kill_count, obj, reap_children_of_previous_image, value_text, Inner,
    LifecycleManager, DEFAULT_BOOT_GRACE, DEFAULT_WEDGE_STREAK,
};
use crate::json::{Object, ObjectExt};
use crate::mlog;
use crate::server_binary;
use crate::timing::now;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Default)]
struct DriftWarningState {
    warned_checkout_by_root: HashMap<PathBuf, Option<String>>,
    warned_identity: Option<&'static str>,
}

/// One atomic snapshot of source and binary drift: a reconcile pass either
/// records both observations together or leaves the previous record intact.
pub(super) fn drift_snapshot(
    installed_fp: &str,
    checkout: Option<&str>,
    identity: &str,
    binary_drifted: bool,
    image: Value,
    image_matches_path: bool,
) -> Value {
    let source_stale = checkout.is_some_and(|checkout| checkout != installed_fp);
    Value::Object(obj(json!({
        "source": {
            "installed": installed_fp,
            "checkout": checkout,
            "drifted": source_stale,
        },
        "binary": {
            "identity": identity,
            "drifted": binary_drifted,
            "image": image,
            "imageMatchesPath": image_matches_path,
        },
        "drifted": source_stale || binary_drifted,
    })))
}

fn drift_warning_state() -> &'static Mutex<DriftWarningState> {
    static STATE: OnceLock<Mutex<DriftWarningState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DriftWarningState::default()))
}

fn evaluate_drift_warnings(
    state: &mut DriftWarningState,
    source_root: &Path,
    installed_fp: &str,
    checkout_fp: Option<&str>,
    identity_condition: &'static str,
    image_clause: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let root_key = source_root.to_path_buf();
    let stale_checkout = checkout_fp.filter(|checkout| *checkout != installed_fp);
    let slot = state
        .warned_checkout_by_root
        .entry(root_key)
        .or_insert(None);
    match stale_checkout {
        Some(checkout) => {
            if slot.as_deref() != Some(checkout) {
                *slot = Some(checkout.to_owned());
                warnings.push(format!(
                    "tofu-manager source drift detected for {}: installed={} checkout={checkout}; rebuild/publish and POST /reload to update the supervisor",
                    source_root.display(),
                    installed_fp
                ));
            }
        }
        None => {
            *slot = None;
        }
    }
    if identity_condition != crate::self_image::IDENTITY_RUNNING {
        if state.warned_identity != Some(identity_condition) {
            state.warned_identity = Some(identity_condition);
            warnings.push(format!(
                "tofu-manager binary identity drift detected: identity={identity_condition} image={image_clause}; reload onto the published data/releases/manager-current image"
            ));
        }
    } else {
        state.warned_identity = None;
    }
    warnings
}

impl LifecycleManager {
    /// Record source and binary-identity drift together in ONE state record
    /// (`managerDrift`) and warn once per condition.
    ///
    /// The two facts are reconciled as one observation under the manager lock:
    /// a stale checkout and a path-replaced image can be true at the same time,
    /// and writing them separately let a reader see one half updated without
    /// the other (or the warning latch outlive the state it described).
    fn check_manager_drift(&self, s: &mut Inner) {
        let installed_fp = crate::fingerprint::installed_source_fingerprint();
        let checkout_fp =
            crate::fingerprint::refresh_checkout_source_fingerprint(&self.source_root);
        let identity = crate::self_image::SelfIdentity::live();
        let condition = identity.condition();
        let clause = if condition == crate::self_image::IDENTITY_RUNNING {
            String::new()
        } else {
            identity.image.clause()
        };
        let warnings = {
            let mut state = drift_warning_state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            evaluate_drift_warnings(
                &mut state,
                &self.source_root,
                installed_fp,
                checkout_fp.as_deref(),
                condition,
                &clause,
            )
        };
        let checkout = checkout_fp.as_deref();
        let binary_drifted = condition != crate::self_image::IDENTITY_RUNNING;
        let snapshot = drift_snapshot(
            installed_fp,
            checkout,
            condition,
            binary_drifted,
            identity.image.to_json(),
            identity.image_matches_path(),
        );
        let previous = s.state.obj_of("managerDrift");
        let had_previous = !previous.is_empty();
        let drifted = snapshot.get("drifted") == Some(&json!(true));
        // A healthy manager with no prior drift record writes nothing (a
        // refused stop must not mutate persisted state); the record is created
        // when drift is observed and updated once more when it clears.
        if drifted || had_previous {
            let mut previous_fields = previous.clone();
            previous_fields.remove("updatedAt");
            previous_fields.remove("warnings");
            if Value::Object(previous_fields) != snapshot {
                let mut record = snapshot.as_object().cloned().unwrap_or_default();
                record.insert("warnings".into(), json!(warnings.clone()));
                record.insert("updatedAt".into(), json!(now()));
                s.state.insert("managerDrift".into(), Value::Object(record));
                self.save_logged(s);
            }
        }
        for warning in warnings {
            mlog!(Warning, "{warning}");
        }
    }

    pub fn reconcile(&self) {
        let mut guard = self.lock();
        let s = &mut *guard;
        self.check_manager_drift(s);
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
                if self
                    .persist_stop_intent(s, &status, "manual", "", |_| {})
                    .is_err()
                {
                    return;
                }
                let drain_seconds = self.worker_shutdown_hard_seconds(s);
                let (ok, _, error) = self.terminate(s, &status, drain_seconds);
                if !ok {
                    Self::set_observed(s, "conflict", &error);
                    self.save_logged(s);
                    return;
                }
            }
            self.settle_departed_worker(s);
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
            s.state.insert("replacementRetry".into(), json!({}));
            s.replacement_inputs = None;
            s.certified_surface_worker = None;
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
                    let drain = self.worker_drain(s);
                    let data_dir = self.worker_data_directory(s);
                    Self::remember_replacement_data_directory(s, &data_dir);
                    let worker = Self::worker(s);
                    Self::remember_departed_storage_selection(s, &worker);
                    self.stop_locked(s, "native-storage-recovery", true, drain);
                    return;
                }
                Ok(true) => {}
            }
            Self::remember_worker(s, &status, "");
            let execution_ready = self.recover_execution_service(s);
            let start_ticks = status.i64_of("processStartTime");
            let probe = self.http_probe(s, pid, start_ticks, false);
            if probe.truthy("liveness") && probe.truthy("ready") {
                s.state.insert("readinessBlocker".into(), json!(""));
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
                let storage_state = probe.str_of("storageState");
                if probe.get("storageReady") == Some(&json!(false)) && !storage_state.is_empty() {
                    self.note_storage_gated_worker(s, pid, &error, storage_state);
                } else {
                    self.note_unready_worker(s, pid, &error);
                }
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
        s.certified_surface_worker = None;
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

    /// Exposed for tests.
    pub fn state_snapshot(&self) -> Object {
        self.lock().state.clone()
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;
