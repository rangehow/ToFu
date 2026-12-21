//! Automatic known-good engine rollback, resident host recovery and crash-loop backoff.

use super::{
    obj, value_text, Inner, LifecycleManager, RETAINED_ENGINE_ENVIRONMENT,
    SOURCE_CHANGED_BEFORE_BOOT,
};
use crate::json::{self, ObjectExt};
use crate::mlog;
use crate::native_engine;
use crate::procfs::{self, hostname};
use crate::resident::{self, ServiceError, NATIVE_SERVICE_STOP_SECONDS};
use crate::timing::now;
use serde_json::{json, Value};
use std::collections::BTreeSet;

impl LifecycleManager {
    // ── recovery ───────────────────────────────────────────────────────

    pub(super) fn remember_known_good(&self, s: &mut Inner) {
        match native_engine::retain_known_good(&self.project, &self.storage.record()) {
            Ok(mut known) => {
                if !known.is_empty() {
                    known.insert("at".into(), json!(now()));
                    s.state.insert("knownGood".into(), Value::Object(known));
                }
            }
            Err(error) => mlog!(
                Warning,
                "last known-good storage engine was not retained: {error}"
            ),
        }
        if let Some(Value::Object(record)) = s.state.get_mut("lastRestart") {
            if let Some(Value::Object(recovery)) = record.get_mut("recovery") {
                if !recovery.truthy("restoredAt") {
                    let restored = now();
                    recovery.insert("restoredAt".into(), json!(restored));
                    let at = recovery.f64_of("at");
                    let action = if recovery.str_of("action").is_empty() {
                        "storage host replaced".to_owned()
                    } else {
                        recovery.str_of("action").to_owned()
                    };
                    mlog!(
                        Info,
                        "service restored after automatic storage recovery ({action}) in {:.1}s",
                        restored - if at > 0.0 { at } else { restored }
                    );
                }
            }
        }
    }

    /// Restore service when a new generation's storage failed before it ever served.
    pub(super) fn recover_generation_that_never_served(&self, s: &mut Inner, pid: i64) -> bool {
        if s.state.truthy("workerReadyLoggedAt")
            || matches!(s.state.str_of("launchSource"), "" | "adopted")
        {
            return false;
        }
        let record = self.storage.record();
        if record.str_of("state") != "failed" || self.local_storage_lease_directory(s).is_none() {
            return false;
        }
        let verdict = format!(
            "native storage host failed: {}",
            if record.truthy("error") {
                value_text(&record["error"])
            } else {
                "no error recorded".into()
            }
        );
        let mut recoveries: Vec<Value> = s
            .state
            .get("storageRecoveries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if recoveries.len() as i64 >= self.max_failures {
            if !s
                .state
                .str_of("lastError")
                .starts_with("automatic storage recovery exhausted")
            {
                let error = format!(
                    "automatic storage recovery exhausted after {} attempts; {verdict}; explicit restart required",
                    recoveries.len()
                );
                mlog!(Error, "{error}");
                Self::set_observed(s, "degraded", &error);
                self.save_logged(s);
            }
            return true;
        }
        let at = now();
        let known = s.state.obj_of("knownGood");
        let data_dir = self.worker_data_directory(s);
        let action = match native_engine::restore_known_good(
            &self.project,
            &record,
            &known,
            &data_dir,
        ) {
            Ok(action) => action,
            Err(error) => {
                let engine: String = known.str_of("binarySha256").chars().take(12).collect();
                mlog!(
                    Error,
                    "rollback to the last known-good storage engine {} refused: {error}; replacing the failed storage host with the current generation",
                    if engine.is_empty() { "none".into() } else { engine }
                );
                String::new()
            }
        };
        recoveries.push(json!(at));
        let attempt = recoveries.len();
        s.state
            .insert("storageRecoveries".into(), Value::Array(recoveries));
        if !s
            .state
            .get("lastRestart")
            .map(Value::is_object)
            .unwrap_or(false)
        {
            s.state.insert(
                "lastRestart".into(),
                json!({"source": "automatic", "startedAt": at}),
            );
        }
        let action_text = if action.is_empty() {
            "failed storage host and unready worker replaced".to_owned()
        } else {
            action.clone()
        };
        if let Some(Value::Object(outcome)) = s.state.get_mut("lastRestart") {
            outcome.insert(
                "recovery".into(),
                json!({"at": at, "attempt": attempt, "cause": verdict.chars().take(2000).collect::<String>(),
                       "action": action_text, "rolledBack": !action.is_empty(),
                       "knownGoodEngine": known.str_of("binarySha256")}),
            );
        }
        mlog!(
            Error,
            "worker pid={pid} never became ready: {verdict}; restoring service automatically (recovery {attempt}/{}): {}",
            self.max_failures,
            if action.is_empty() { "replacing the failed storage host and the unready worker" } else { &action }
        );
        let drain = self.worker_drain(s);
        Self::remember_replacement_data_directory(s, &data_dir);
        let worker = Self::worker(s);
        Self::remember_departed_storage_selection(s, &worker);
        let stopped = self.stop_locked(s, "storage-recovery", true, drain);
        if !stopped.truthy("ok") {
            mlog!(
                Error,
                "automatic storage recovery could not stop worker pid={pid}: {}",
                stopped.str_of("message")
            );
            return true;
        }
        self.wait_for_stopped_sidecar_release(s);
        let result = self.spawn(s, "storage-recovery", None, true, false);
        if let Some(Value::Object(outcome)) = s.state.get_mut("lastRestart") {
            if let Some(Value::Object(recovery)) = outcome.get_mut("recovery") {
                recovery.insert(
                    "spawn".into(),
                    json!(result
                        .str_of("message")
                        .chars()
                        .take(500)
                        .collect::<String>()),
                );
            }
        }
        self.save_logged(s);
        true
    }

    /// Recover a departed manager's host without changing a live app's engine.
    pub(super) fn recover_native_storage_service(
        &self,
        s: &mut Inner,
        worker_pid: i64,
    ) -> Result<bool, String> {
        let mut record = self.storage.record();
        if record.is_empty()
            || self.storage.host_matches(&record)
            || self.local_storage_lease_directory(s).is_none()
        {
            return Ok(true);
        }
        if record.str_of("state") == "failed" {
            return Err(if record.truthy("error") {
                value_text(&record["error"])
            } else {
                "native storage failed; explicit restart required".into()
            });
        }
        if self.active_storage_lease(s).truthy("held") {
            return Ok(true);
        }
        let me = std::process::id() as i64;
        if record.i64_of("managerPid") == Some(me)
            && resident::process_matches(Some(me), record.i64_of("managerStartTime"))
        {
            if record.str_of("implementation") == "rust" {
                // The Rust storage resident is the manager's own child. The
                // worker holds the old port/token, so it must drain before the
                // replacement generation starts; reconcile respawns both.
                return Ok(false);
            }
            let error = "native storage host exited unexpectedly; explicit restart required";
            record.insert("state".into(), json!("failed"));
            record.insert("error".into(), json!(error));
            if let Err(write_err) =
                json::write_private_atomic(&self.storage.state_path, &Value::Object(record))
            {
                mlog!(
                    Warning,
                    "could not persist failed native storage state to {}: {write_err}",
                    self.storage.state_path.display()
                );
            }
            return Err(error.into());
        }
        let environment = self.verified_recovery_worker_environment(s)?;
        let plan = self.storage.prepare(&environment)?;
        if let Some(plan) = plan
            .as_ref()
            .filter(|plan| record.get("plan") == Some(*plan))
        {
            self.storage
                .ensure(plan, &environment)
                .map_err(|e| e.to_string())?;
            // A manager crash closes the storage owner pipe, so the serving
            // worker is orphaned and still holds the old port/token. The
            // replacement generation only becomes usable after a drain.
            if procfs::parent_pid(worker_pid) != Some(me) {
                return Ok(false);
            }
            return Ok(true);
        }
        if !procfs::same_host(&record.str_of("host"), &hostname())
            || resident::process_matches(
                record.i64_of("managerPid"),
                record.i64_of("managerStartTime"),
            )
            || procfs::env_value(worker_pid, "TOFU_STORAGE_CONNECTION_FILE").as_deref()
                != Some(record.str_of("connectionFile"))
        {
            return Err(
                "native storage configuration changed; drain/restart the worker to replace it"
                    .into(),
            );
        }
        Ok(false)
    }

    /// `ExecutionService.recover` with the manager's shared failure budget.
    pub(super) fn recover_execution_service(&self, s: &mut Inner) -> bool {
        let record = self.execution.record();
        if record.is_empty() {
            return true;
        }
        if self.execution.host_matches(&record) {
            if record.str_of("state") == "ready" {
                s.state.insert("executionRecovery".into(), json!({}));
                return true;
            }
            let error = if record.truthy("error") {
                value_text(&record["error"])
            } else {
                "execution service is starting".into()
            };
            Self::set_observed(s, "degraded", &error);
            return false;
        }
        let mut recovery = s.state.obj_of("executionRecovery");
        if recovery.get("serviceId") != record.get("serviceId") {
            let (at, recent, consecutive) = self.account_failure(s);
            let exhausted = recent >= self.max_failures;
            let error = if exhausted {
                "execution recovery paused; explicit restart required"
            } else {
                "execution service exited; waiting for recovery"
            };
            recovery = obj(
                json!({"serviceId": record.get("serviceId"), "retryAt": at + Self::failure_retry_delay(consecutive, recent),
                                  "requiresRestart": exhausted, "error": error}),
            );
            s.state
                .insert("executionRecovery".into(), Value::Object(recovery.clone()));
            s.state.insert("lastFailureReason".into(), json!(error));
            s.state
                .insert("lastExitCause".into(), json!("execution_exit"));
        }
        if recovery.truthy("requiresRestart") || now() < recovery.f64_of("retryAt") {
            let observed = if recovery.truthy("requiresRestart") {
                "crashloop"
            } else {
                "degraded"
            };
            Self::set_observed(s, observed, recovery.str_of("error"));
            return false;
        }
        let outcome = (|| -> Result<(), ServiceError> {
            let failed = ServiceError::Failed;
            let mut environment = self
                .verified_recovery_worker_environment(s)
                .map_err(failed)?;
            environment
                .entry("TOFU_STORAGE_CONNECTION_FILE".into())
                .or_insert_with(|| self.storage.result_path());
            let engine = s
                .state
                .obj_of("storageRetention")
                .str_of("engineSha256")
                .to_owned();
            if !engine.is_empty() {
                environment.insert(RETAINED_ENGINE_ENVIRONMENT.into(), engine);
            }
            let plan = self
                .execution
                .prepare(&environment)
                .map_err(ServiceError::Failed)?
                .unwrap_or(json!({}));
            let original = record.get("plan").cloned().unwrap_or(json!({}));
            let unentered_source_change = record.str_of("state") == "failed"
                && record.str_of("failureKind") == SOURCE_CHANGED_BEFORE_BOOT
                && crate::execution_plan::source_only_change(&original, &plan);
            if original != plan && !unentered_source_change {
                let (a, b) = (
                    original.as_object().cloned().unwrap_or_default(),
                    plan.as_object().cloned().unwrap_or_default(),
                );
                let changed: BTreeSet<&String> = a
                    .keys()
                    .chain(b.keys())
                    .filter(|key| a.get(*key) != b.get(*key))
                    .collect();
                let changed: Vec<&str> = changed.into_iter().map(String::as_str).collect();
                return Err(ServiceError::Failed(format!(
                    "execution configuration or code changed; explicit restart required (changed fields: {})",
                    changed.join(", ")
                )));
            }
            if unentered_source_change && !self.storage_retention_active(s, &environment) {
                let env = self
                    .verified_recovery_worker_environment(s)
                    .map_err(ServiceError::Failed)?;
                let storage_plan = self.storage.prepare(&env).map_err(ServiceError::Failed)?;
                if self.storage.needs_replacement(storage_plan.as_ref(), false) {
                    return Err(ServiceError::Failed(
                        "storage generation changed; explicit restart required".into(),
                    ));
                }
            }
            self.execution.stop(NATIVE_SERVICE_STOP_SECONDS, false)?;
            self.execution.ensure(&plan, &environment)?;
            Ok(())
        })();
        match outcome {
            Err(ServiceError::Draining(error)) => {
                let since = match recovery.get("drainingSince").and_then(Value::as_f64) {
                    Some(since) => since,
                    None => {
                        let since = now();
                        recovery.insert("drainingSince".into(), json!(since));
                        since
                    }
                };
                if now() - since < NATIVE_SERVICE_STOP_SECONDS {
                    s.state
                        .insert("executionRecovery".into(), Value::Object(recovery));
                    Self::set_observed(
                        s,
                        "degraded",
                        &format!("execution service is still exiting: {error}"),
                    );
                    return false;
                }
                let message = format!("execution recovery failed: {error}");
                recovery.insert("requiresRestart".into(), json!(true));
                recovery.insert("error".into(), json!(message));
                s.state
                    .insert("executionRecovery".into(), Value::Object(recovery));
                Self::set_observed(s, "degraded", &message);
                false
            }
            Err(ServiceError::Failed(error)) => {
                let message = format!("execution recovery failed: {error}");
                recovery.insert("requiresRestart".into(), json!(true));
                recovery.insert("error".into(), json!(message));
                s.state
                    .insert("executionRecovery".into(), Value::Object(recovery));
                Self::set_observed(s, "degraded", &message);
                false
            }
            Ok(()) => {
                Self::set_observed(s, "degraded", "execution service is starting");
                false
            }
        }
    }

    pub(super) fn record_failure(
        &self,
        s: &mut Inner,
        exit_cause: &str,
        failure_reason: &str,
        exited_at: Option<f64>,
    ) {
        if s.state.str_of("observed") == "crashloop" {
            return;
        }
        let retry_at = s.state.f64_of("nextRetryAt");
        if retry_at > 0.0 {
            if now() < retry_at {
                self.save_logged(s);
                return;
            }
            s.state.insert("nextRetryAt".into(), json!(0.0));
            if self.lock_status(s).truthy("running") {
                self.save_logged(s);
                return;
            }
            self.spawn(s, "automatic-recovery", None, false, false);
            return;
        }
        let (at, recent, failures, retired) =
            self.account_worker_failure(s, exit_cause, failure_reason, exited_at);
        if recent >= self.max_failures {
            Self::set_observed(
                s,
                "crashloop",
                &format!(
                    "worker failed {recent} times in {:.0}s; recovery paused",
                    self.failure_window
                ),
            );
            s.state.insert("nextRetryAt".into(), json!(0.0));
            self.save_logged(s);
            Self::reap_retired_worker(s, &retired);
            mlog!(
                Error,
                "worker recovery paused after {recent} failures in {:.0}s; explicit start/restart is required to reset the crash-loop budget",
                self.failure_window
            );
            return;
        }
        let delay = Self::failure_retry_delay(failures, recent);
        s.state.insert("nextRetryAt".into(), json!(at + delay));
        Self::set_observed(
            s,
            "starting",
            &format!("worker exited; retrying in {delay:.0}s"),
        );
        self.save_logged(s);
        Self::reap_retired_worker(s, &retired);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    struct ScratchManager {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
    }

    impl ScratchManager {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-recovery-{label}-{}-{:?}",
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
    fn record_failure_escalates_backoff_and_pauses_at_max_failures_and_resets_cleanly() {
        let fx = ScratchManager::new("backoff-escalation");
        let mut s = fx.mgr.lock();
        let max = fx.mgr.max_failures;

        let mut observed_delays = Vec::new();
        for step in 1..max {
            s.state.insert("nextRetryAt".into(), json!(0.0));
            let before = now();
            fx.mgr
                .record_failure(&mut s, "unexpected_exit", "boom", Some(before));
            assert_eq!(s.state.str_of("observed"), "starting");
            assert_eq!(s.state.i64_of("consecutiveFailures"), Some(step));
            let retry_at = s.state.f64_of("nextRetryAt");
            let expected_delay = LifecycleManager::failure_retry_delay(step, step);
            observed_delays.push(expected_delay);
            assert!(
                retry_at >= before + expected_delay - 0.5,
                "step {step}: retry_at={retry_at}, before={before}, expected_delay={expected_delay}"
            );
            assert!(s
                .state
                .str_of("lastError")
                .contains(&format!("retrying in {expected_delay:.0}s")));
        }
        assert!(observed_delays.windows(2).all(|w| w[1] >= w[0]));

        // While nextRetryAt is still in the future, record_failure does not double-count.
        let count_before_wait = s.state.i64_of("workerFailureCount").unwrap_or(0);
        fx.mgr
            .record_failure(&mut s, "unexpected_exit", "ignored-while-waiting", None);
        assert_eq!(
            s.state.i64_of("workerFailureCount"),
            Some(count_before_wait)
        );

        // The max_failures-th crash transitions into crashloop and pauses automatic recovery.
        s.state.insert("nextRetryAt".into(), json!(0.0));
        fx.mgr
            .record_failure(&mut s, "unexpected_exit", "final crash", None);
        assert_eq!(s.state.str_of("observed"), "crashloop");
        assert_eq!(s.state.f64_of("nextRetryAt"), 0.0);
        assert_eq!(s.state.i64_of("consecutiveFailures"), Some(max));
        assert!(s.state.str_of("lastError").contains("recovery paused"));

        // Further record_failure calls in crashloop are no-ops.
        fx.mgr
            .record_failure(&mut s, "unexpected_exit", "after crashloop", None);
        assert_eq!(s.state.i64_of("consecutiveFailures"), Some(max));

        // Explicit budget reset clears crashloop counters and retry state.
        LifecycleManager::clear_failure_budget(&mut s);
        assert_eq!(s.state.i64_of("consecutiveFailures"), Some(0));
        assert_eq!(s.state.f64_of("nextRetryAt"), 0.0);
        assert_eq!(s.state.f64_of("activeFailureAt"), 0.0);
        assert!(s.state["failureHistory"]
            .as_array()
            .expect("array")
            .is_empty());
        assert!(s.state.obj_of("executionRecovery").is_empty());
        assert!(s.state.obj_of("replacementRetry").is_empty());
    }

    #[test]
    fn recover_execution_service_tracks_live_ready_starting_and_exited_crashloop() {
        let fx = ScratchManager::new("exec-recovery");
        let mut s = fx.mgr.lock();

        // Empty execution record -> healthy no-op.
        assert!(fx.mgr.recover_execution_service(&mut s));

        // Spawn a real process whose argv matches host_matches_kind for Execution
        // (`sh -c "read _"` blocks inside sh itself without spawning an orphan grandchild).
        let mut child = Command::new("sh")
            .args([
                "-c",
                "read _",
                "_",
                "serve",
                "--state-file",
                "/tmp/s.json",
                "--service-id",
                "svc-live-1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake execution host");
        let pid = i64::from(child.id());
        let ticks = procfs::start_ticks(pid).expect("child start ticks");

        let write_exec_record =
            |state: &str, service_id: &str, rec_pid: i64, error: Option<&str>| {
                let mut rec = json!({
                    "format": fx.mgr.execution.record_format(),
                    "projectPath": fx.mgr.project.to_string_lossy(),
                    "host": hostname(),
                    "pid": rec_pid,
                    "processStartTime": ticks,
                    "serviceId": service_id,
                    "state": state,
                });
                if let Some(msg) = error {
                    rec["error"] = json!(msg);
                }
                json::write_private_atomic(&fx.mgr.execution.state_path, &rec)
                    .expect("write private execution record");
            };

        // Live ready host clears prior executionRecovery and returns true.
        s.state
            .insert("executionRecovery".into(), json!({"serviceId": "old"}));
        write_exec_record("ready", "svc-live-1", pid, None);
        assert!(fx.mgr.recover_execution_service(&mut s));
        assert!(s.state.obj_of("executionRecovery").is_empty());

        // Live starting host with error degrades state and returns false.
        write_exec_record("starting", "svc-live-1", pid, Some("loading index"));
        assert!(!fx.mgr.recover_execution_service(&mut s));
        assert_eq!(s.state.str_of("observed"), "degraded");
        assert_eq!(s.state.str_of("lastError"), "loading index");

        child.kill().expect("kill fake execution host");
        let _status = child.wait().expect("reap fake execution host");

        // Dead host accounts failure into shared budget and schedules retry backoff.
        write_exec_record("ready", "svc-dead-1", 999_999_999, None);
        assert!(!fx.mgr.recover_execution_service(&mut s));
        assert_eq!(s.state.str_of("observed"), "degraded");
        assert_eq!(s.state.str_of("lastExitCause"), "execution_exit");
        assert_eq!(s.state["executionRecovery"]["serviceId"], "svc-dead-1");
        assert_eq!(
            s.state["executionRecovery"]["requiresRestart"],
            json!(false)
        );

        // Exhausting failure budget transitions execution recovery to crashloop + requiresRestart.
        let t = now();
        let prior: Vec<Value> = (0..(fx.mgr.max_failures - 1))
            .map(|i| json!(t - 5.0 + i as f64))
            .collect();
        s.state.insert("failureHistory".into(), Value::Array(prior));
        write_exec_record("ready", "svc-dead-2", 999_999_999, None);
        assert!(!fx.mgr.recover_execution_service(&mut s));
        assert_eq!(s.state.str_of("observed"), "crashloop");
        assert_eq!(s.state["executionRecovery"]["requiresRestart"], json!(true));
        assert_eq!(
            s.state.str_of("lastError"),
            "execution recovery paused; explicit restart required"
        );
    }

    #[test]
    fn recover_native_storage_service_handles_empty_failed_and_owned_exits() {
        let fx = ScratchManager::new("storage-recovery");
        let mut s = fx.mgr.lock();
        let me = i64::from(std::process::id());
        let my_ticks = procfs::start_ticks(me).expect("self start ticks");

        // Empty storage record -> Ok(true).
        assert_eq!(fx.mgr.recover_native_storage_service(&mut s, me), Ok(true));

        // Failed storage record returns its recorded error.
        let write_storage = |extra: Value| {
            let mut base = json!({
                "format": fx.mgr.storage.record_format(),
                "projectPath": fx.mgr.project.to_string_lossy(),
                "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
                "host": hostname(),
                "pid": 999_999_999,
                "processStartTime": 1,
                "managerPid": me,
                "managerStartTime": my_ticks,
            });
            for (k, v) in extra.as_object().expect("extra object") {
                base[k] = v.clone();
            }
            json::write_private_atomic(&fx.mgr.storage.state_path, &base)
                .expect("write private storage record");
        };

        write_storage(json!({"state": "failed", "error": "disk corrupt"}));
        assert_eq!(
            fx.mgr.recover_native_storage_service(&mut s, me),
            Err("disk corrupt".into())
        );

        // Owned dead Rust storage resident returns Ok(false) so reconcile drains the worker.
        write_storage(json!({"state": "ready", "implementation": "rust"}));
        assert_eq!(fx.mgr.recover_native_storage_service(&mut s, me), Ok(false));

        // Owned dead non-Rust storage resident marks state failed on disk and returns Err.
        write_storage(json!({"state": "ready", "implementation": "legacy"}));
        let err = fx
            .mgr
            .recover_native_storage_service(&mut s, me)
            .unwrap_err();
        assert_eq!(
            err,
            "native storage host exited unexpectedly; explicit restart required"
        );
        assert_eq!(fx.mgr.storage.record().str_of("state"), "failed");
    }

    #[test]
    fn recover_generation_that_never_served_guards_ready_adopted_and_exhaustion_and_remembers_restored(
    ) {
        let fx = ScratchManager::new("never-served");
        let mut s = fx.mgr.lock();

        // Skips when launchSource is empty or "adopted" or worker already served.
        assert!(!fx.mgr.recover_generation_that_never_served(&mut s, 100));
        s.state.insert("launchSource".into(), json!("adopted"));
        assert!(!fx.mgr.recover_generation_that_never_served(&mut s, 100));
        s.state.insert("launchSource".into(), json!("restart"));
        s.state.insert("workerReadyLoggedAt".into(), json!(123.0));
        assert!(!fx.mgr.recover_generation_that_never_served(&mut s, 100));

        // Exhausted storageRecoveries pauses with explicit error and degraded state.
        s.state.insert("workerReadyLoggedAt".into(), json!(0.0));
        let exhausted: Vec<Value> = (0..fx.mgr.max_failures).map(|i| json!(i as f64)).collect();
        s.state
            .insert("storageRecoveries".into(), Value::Array(exhausted));
        json::write_private_atomic(
            &fx.mgr.storage.state_path,
            &json!({
                "format": fx.mgr.storage.record_format(),
                "projectPath": fx.mgr.project.to_string_lossy(),
                "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
                "state": "failed",
                "error": "engine crash",
            }),
        )
        .expect("write failed storage record");

        assert!(fx.mgr.recover_generation_that_never_served(&mut s, 100));
        assert_eq!(s.state.str_of("observed"), "degraded");
        assert!(s
            .state
            .str_of("lastError")
            .starts_with("automatic storage recovery exhausted after"));
        assert!(s.state.str_of("lastError").contains("engine crash"));

        // remember_known_good populates restoredAt on an active lastRestart.recovery entry.
        s.state.insert(
            "lastRestart".into(),
            json!({
                "source": "automatic",
                "recovery": {"at": now() - 2.0, "action": "rolled back storage engine"}
            }),
        );
        fx.mgr.remember_known_good(&mut s);
        assert!(s.state["lastRestart"]["recovery"]["restoredAt"]
            .as_f64()
            .is_some_and(|ts| ts > 0.0));
    }
}
