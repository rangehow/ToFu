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
        if record.str_of("state") != "failed" {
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
        let action = match native_engine::restore_known_good(&self.project, &record, &known) {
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
        let stopped = self.stop_locked(s, "storage-recovery", true);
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
        if record.is_empty() || self.storage.host_matches(&record) {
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
        let environment = self.worker_environment(&Self::server_env(s), self.port(s))?;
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
        if record.str_of("host") != hostname()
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
                .worker_environment(&Self::server_env(s), self.port(s))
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
            if unentered_source_change && !self.storage_retention_active(s) {
                let env = self
                    .worker_environment(&Self::server_env(s), self.port(s))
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
