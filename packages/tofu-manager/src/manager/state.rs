//! State persistence, environment composition, failure budget and maintenance helpers.

use super::{
    env_from_value, env_value, int_of, merge, obj, value_text, Inner, LifecycleManager, Prepared,
    DEFAULT_FAILURE_HISTORY_KEEP, LOG_MAINTENANCE_SECONDS, RESTART_IN_PROGRESS,
    SCRATCH_MAINTENANCE_SECONDS, STATE_VERSION,
};
use crate::datapaths;
use crate::envpolicy::{self, Env};
use crate::json::{self, Object, ObjectExt};
use crate::lockstatus;
use crate::mlog;
use crate::resource_policy::{self, Composition};
use crate::timing::now;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

impl LifecycleManager {
    pub(super) fn read_project_dotenv(&self) -> Env {
        match envpolicy::read_dotenv(&self.project.join(".env")) {
            Ok(values) => values,
            Err(error) => {
                mlog!(
                    Warning,
                    "project .env not applied; inherited Supervisor values remain in effect: {error}"
                );
                Env::new()
            }
        }
    }

    /// `project_server_env`: the lifecycle-allowlisted values of `.env`.
    pub fn project_server_env(&self) -> Env {
        self.read_project_dotenv()
            .into_iter()
            .filter(|(key, _)| self.server_env_keys.contains(key))
            .collect()
    }

    pub(super) fn port_of(state: &Object) -> u16 {
        int_of(state.get("port"))
            .filter(|port| (1..=65535).contains(port))
            .map(|port| port as u16)
            .unwrap_or(envpolicy::DEFAULT_SERVER_PORT)
    }

    pub fn port(&self, s: &Inner) -> u16 {
        Self::port_of(&s.state)
    }

    pub(super) fn effective_env(&self, overlay: &Env) -> Env {
        let mut env = envpolicy::process_environment();
        env.extend(overlay.iter().map(|(k, v)| (k.clone(), v.clone())));
        env
    }

    pub(super) fn default_state(&self, s: &Inner) -> Object {
        let default_env = s.project_env.clone();
        let port = envpolicy::server_port(&[], &self.effective_env(&default_env));
        let stamp = now();
        obj(json!({
            "version": STATE_VERSION, "projectPath": self.project.to_string_lossy(),
            "desired": "stopped", "observed": "stopped", "worker": {}, "serverArgs": [],
            "serverEnv": default_env, "serverEnvOverrides": {}, "port": port, "restartCount": 0,
            "workerFailureCount": 0, "executionRecovery": {}, "plannedExitCount": 0,
            "exitAccountingSince": stamp, "lastWorkerExitAt": 0.0, "lastWorkerExitKind": "",
            "lastWorkerExitReason": "", "lastConsumedExitMarker": "", "pendingRecoverySource": "",
            "pendingWorkerExitIntent": {}, "consecutiveFailures": 0, "failureHistory": [],
            "activeFailureAt": 0.0, "lastFailureAt": 0.0, "lastFailureReason": "", "lastExitCause": "",
            "lastCgroupOomDelta": 0, "lastCgroupOomKillCount": null, "workerBytecodeCache": {},
            "workerRuntime": {}, "runtimeSuspect": {}, "lastRecoveredAt": 0.0, "lastRecoverySeconds": null,
            "storageBlocker": {}, "storageRetention": {}, "knownGood": {}, "storageRecoveries": [],
            "lastPortReconciledAt": 0.0, "lastPortReconciledFrom": null, "lastPortReconciledSource": "",
            "nextRetryAt": 0.0, "wedgeSince": 0.0, "unreadySince": 0.0, "lastError": "",
            "readinessBlocker": "",
            "environmentQuarantine": {}, "lastTransitionAt": stamp, "launchSource": "", "updatedAt": stamp,
        }))
    }

    pub(super) fn load_state(&self, s: &mut Inner, loaded: Object) -> Object {
        let mut state = self.default_state(s);
        let current = loaded.i64_of("version") == Some(STATE_VERSION);
        if current {
            for (key, value) in loaded.iter() {
                state.insert(key.clone(), value.clone());
            }
        }
        state.insert("projectPath".into(), json!(self.project.to_string_lossy()));
        if !matches!(state.str_of("desired"), "running" | "stopped") {
            state.insert("desired".into(), json!("stopped"));
        }
        if !state
            .get("serverArgs")
            .map(Value::is_array)
            .unwrap_or(false)
        {
            state.insert("serverArgs".into(), json!([]));
        }
        let raw_env = state
            .get("serverEnv")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let normalized: Env = raw_env
            .iter()
            .filter(|(key, value)| {
                self.server_env_keys.contains(*key)
                    && !value.is_null()
                    && !value_text(value).is_empty()
            })
            .map(|(key, value)| (key.clone(), value_text(value)))
            .collect();
        if Value::Object(raw_env.clone()) != env_value(&normalized) {
            s.state_needs_save = true;
        }
        state.insert("serverEnv".into(), env_value(&normalized));
        let overrides: Env = match loaded.get("serverEnvOverrides") {
            Some(Value::Object(_)) if current => env_from_value(loaded.get("serverEnvOverrides")),
            _ => envpolicy::operator_overrides(&normalized, &s.project_env),
        };
        let overrides: Env = overrides
            .into_iter()
            .filter(|(key, value)| normalized.get(key) == Some(value))
            .collect();
        state.insert("serverEnvOverrides".into(), env_value(&overrides));
        for key in ["failureHistory", "storageRecoveries"] {
            if !state.get(key).map(Value::is_array).unwrap_or(false) {
                state.insert(key.into(), json!([]));
            }
        }
        for key in [
            "storageBlocker",
            "storageRetention",
            "knownGood",
            "workerBytecodeCache",
            "workerRuntime",
            "runtimeSuspect",
            "pendingWorkerExitIntent",
            "environmentQuarantine",
        ] {
            if !state.get(key).map(Value::is_object).unwrap_or(false) {
                state.insert(key.into(), json!({}));
            }
        }
        if !state
            .get("pendingRecoverySource")
            .map(Value::is_string)
            .unwrap_or(false)
        {
            state.insert("pendingRecoverySource".into(), json!(""));
        }
        let project_error = envpolicy::production_environment_error(&self.project, &s.project_env);
        let persisted_error = envpolicy::production_environment_error(&self.project, &normalized);
        let error = if project_error.is_empty() {
            persisted_error
        } else {
            project_error.clone()
        };
        if !error.is_empty() {
            let discarded: Vec<String> = normalized.keys().cloned().collect();
            state.insert("serverArgs".into(), json!([]));
            if !project_error.is_empty() {
                state.insert("desired".into(), json!("stopped"));
                state.insert("serverEnv".into(), json!({}));
            } else {
                state.insert("serverEnv".into(), env_value(&s.project_env));
            }
            state.insert("serverEnvOverrides".into(), json!({}));
            let env = self.effective_env(&env_from_value(state.get("serverEnv")));
            state.insert("port".into(), json!(envpolicy::server_port(&[], &env)));
            state.insert(
                "environmentQuarantine".into(),
                json!({"detectedAt": now(), "reason": error, "discardedKeys": discarded}),
            );
            let observed = if state.str_of("desired") == "running" {
                "degraded"
            } else {
                "stopped"
            };
            state.insert("observed".into(), json!(observed));
            state.insert("lastError".into(), json!(error));
            state.insert("lastTransitionAt".into(), json!(now()));
            s.state_needs_save = true;
            mlog!(
                Error,
                "{error}; persisted worker environment was quarantined"
            );
        }
        state
    }

    pub(super) fn structural_state_fingerprint(state: &Object) -> String {
        let ordered: std::collections::BTreeMap<&str, &Value> = state
            .iter()
            .filter(|(key, _)| key.as_str() != "updatedAt")
            .map(|(key, value)| (key.as_str(), value))
            .collect();
        serde_json::to_string(&ordered).unwrap_or_default()
    }

    pub(super) fn save(&self, s: &mut Inner) -> Result<(), String> {
        let fingerprint = Self::structural_state_fingerprint(&s.state);
        s.state.insert("updatedAt".into(), json!(now()));
        json::write_atomic(&self.state_path, &Value::Object(s.state.clone()))
            .map_err(|error| error.to_string())?;
        s.last_persisted_structural = Some(fingerprint);
        Ok(())
    }

    pub(super) fn save_logged(&self, s: &mut Inner) {
        let fingerprint = Self::structural_state_fingerprint(&s.state);
        if s.last_persisted_structural.as_deref() == Some(fingerprint.as_str())
            && self.state_path.is_file()
        {
            return;
        }
        if let Err(error) = self.save(s) {
            mlog!(
                Error,
                "could not persist the manager state to {}: {error}; recovery continues from memory",
                self.state_path.display()
            );
        }
    }

    /// Persist a failure outcome; the in-memory state still drives recovery if it cannot.
    pub(super) fn save_failure_record(&self, s: &mut Inner, record: &str) {
        if let Err(error) = self.save(s) {
            mlog!(
                Error,
                "could not persist the {record} to {}: {error}; recovery continues from memory",
                self.state_path.display()
            );
        }
    }

    pub(super) fn manager_values(&self, port: u16) -> Env {
        [
            ("TOFU_SERVER_WORKER", "1".to_owned()),
            ("TOFU_MANAGED_BY", "supervisor".to_owned()),
            (
                "TOFU_EXTERNAL_CONSOLE_LOG",
                self.worker_log.to_string_lossy().into_owned(),
            ),
            ("TOFU_EXTERNAL_CONSOLE_STREAM", "server_console".to_owned()),
            (
                "TOFU_PROJECT_PATH",
                self.project.to_string_lossy().into_owned(),
            ),
            ("PORT", port.to_string()),
            // The browser restart/shutdown door lives in the server process but
            // submits to this manager over loopback. Forward the manager's own
            // bound port even when the supervisor started it without an explicit
            // environment value (the default case).
            (
                "TOFU_SUPERVISOR_PORT",
                crate::http::configured_port().to_string(),
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }

    pub(super) fn composition(&self, server_env: &Env, port: u16) -> Result<Composition, String> {
        Ok(resource_policy::compose(
            &self.project,
            server_env,
            &self.manager_values(port),
        ))
    }

    /// `_worker_environment`: the same launch environment for preparation and spawning.
    pub(super) fn worker_environment(&self, server_env: &Env, port: u16) -> Result<Env, String> {
        self.composition(server_env, port)
            .map(|composition| composition.environment)
    }

    pub(super) fn server_args(s: &Inner) -> Vec<String> {
        s.state
            .get("serverArgs")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(value_text).collect())
            .unwrap_or_default()
    }

    pub(super) fn server_env(s: &Inner) -> Env {
        env_from_value(s.state.get("serverEnv"))
    }

    fn selected_data_directory(s: &Inner) -> Option<&Path> {
        ["worker", "replacementRetry"].into_iter().find_map(|key| {
            s.state
                .get(key)
                .and_then(|record| record.get("dataDirectory"))
                .and_then(Value::as_str)
                .map(Path::new)
                .filter(|directory| directory.is_absolute())
        })
    }

    pub(super) fn remember_replacement_data_directory(s: &mut Inner, directory: &Path) {
        let mut retry = s.state.obj_of("replacementRetry");
        retry.insert("dataDirectory".into(), json!(directory.to_string_lossy()));
        s.state
            .insert("replacementRetry".into(), Value::Object(retry));
    }

    pub(super) fn server_env_for_recovery(s: &Inner) -> Env {
        let mut env = Self::server_env(s);
        if let Some(directory) = Self::selected_data_directory(s) {
            env.insert(
                "TOFU_DATA_DIR".into(),
                directory.to_string_lossy().into_owned(),
            );
        }
        env
    }

    pub(super) fn worker_data_directory(&self, s: &Inner) -> PathBuf {
        Self::selected_data_directory(s)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| {
                datapaths::storage_data_directory(&self.project, &Self::server_env(s))
            })
    }

    pub(super) fn storage_data_dir(&self, s: &Inner) -> PathBuf {
        self.worker_data_directory(s)
    }

    pub(super) fn lock_status(&self, s: &Inner) -> Object {
        lockstatus::read_lock_status(&self.project, &self.worker_data_directory(s))
    }

    pub(super) fn set_observed(s: &mut Inner, observed: &str, error: &str) {
        if s.state.str_of("observed") != observed {
            s.state.insert("observed".into(), json!(observed));
            s.state.insert("lastTransitionAt".into(), json!(now()));
        }
        if !error.is_empty() {
            s.state.insert("lastError".into(), json!(error));
        }
    }

    pub(super) fn worker(s: &Inner) -> Object {
        s.state.obj_of("worker")
    }

    pub(super) fn trace_total_suffix(s: &Inner) -> String {
        match s.trace_requested_at {
            Some(requested) if requested > 0.0 => {
                format!(" totalSinceRequest={:.1}s", now() - requested)
            }
            _ => String::new(),
        }
    }

    pub(super) fn recent_failure_times(&self, s: &Inner, at: f64) -> Vec<f64> {
        let cutoff = at - self.failure_window;
        let mut values: Vec<f64> = s
            .state
            .get("failureHistory")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| match item {
                        Value::Number(n) => n.as_f64(),
                        Value::String(t) => t.parse().ok(),
                        _ => None,
                    })
                    .filter(|value| cutoff <= *value && *value <= at + 1.0)
                    .collect()
            })
            .unwrap_or_default();
        values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let keep = values.len().saturating_sub(DEFAULT_FAILURE_HISTORY_KEEP);
        values.split_off(keep)
    }

    /// Clear crash-loop gating only after an explicit human start/restart.
    pub(super) fn clear_failure_budget(s: &mut Inner) {
        for (key, value) in [
            ("consecutiveFailures", json!(0)),
            ("failureHistory", json!([])),
            ("activeFailureAt", json!(0.0)),
            ("nextRetryAt", json!(0.0)),
            ("executionRecovery", json!({})),
            ("replacementRetry", json!({})),
            ("storageRecoveries", json!([])),
        ] {
            s.state.insert(key.into(), value);
        }
        s.replacement_inputs = None;
    }

    pub(super) fn record_lead_audit(&self, kind: &str, fields: &Object) {
        let _ = crate::lead_audit::record(kind, fields, &self.logs_dir);
    }

    /// Publish the live restart preparation phase into `lastRestart.preparation`
    /// (`contracts/restart_preparation_v1.json`) while the old worker serves.
    pub(super) fn set_restart_preparation(s: &mut Inner, phase: &str, elapsed_seconds: u64) {
        if let Some(Value::Object(record)) = s.state.get_mut("lastRestart") {
            if record.str_of("outcome") == "started" {
                record.insert(
                    "preparation".into(),
                    json!({
                        "phase": phase,
                        "elapsedSeconds": elapsed_seconds,
                        "updatedAt": now(),
                    }),
                );
            }
        }
    }

    pub(super) fn record_restart_preparation(&self, phase: &str, started: std::time::Instant) {
        let mut s = self.lock();
        Self::set_restart_preparation(&mut s, phase, started.elapsed().as_secs());
    }

    /// Record the outcome of the restart in progress; other spawns leave it alone.
    pub(super) fn settle_restart(
        &self,
        s: &mut Inner,
        outcome: &str,
        message: &str,
        fields: Object,
    ) {
        let Some(Value::Object(record)) = s.state.get_mut("lastRestart") else {
            return;
        };
        if !RESTART_IN_PROGRESS.contains(&record.str_of("outcome")) {
            return;
        }
        record.insert("outcome".into(), json!(outcome));
        record.insert(
            "message".into(),
            json!(message.chars().take(2000).collect::<String>()),
        );
        record.insert("settledAt".into(), json!(now()));
        if outcome == "refused" {
            let now_ts = now();
            let elapsed = record
                .get("startedAt")
                .and_then(Value::as_f64)
                .map(|started_at| (now_ts - started_at).max(0.0) as u64)
                .unwrap_or(0);
            record.insert(
                "preparation".into(),
                json!({
                    "phase": "failed",
                    "elapsedSeconds": elapsed,
                    "updatedAt": now_ts,
                }),
            );
        } else {
            record.remove("preparation");
        }
        for (key, value) in fields {
            record.insert(key, value);
        }
        let snapshot = record.clone();
        self.record_lead_audit("restart_outcome", &snapshot);
    }

    pub(super) fn note_unclean_close(s: &mut Inner, service: &str, detail: &str) {
        if let Some(Value::Object(record)) = s.state.get_mut("lastRestart") {
            if RESTART_IN_PROGRESS.contains(&record.str_of("outcome")) {
                let closes = record.entry("uncleanCloses").or_insert_with(|| json!([]));
                if let Value::Array(items) = closes {
                    items.push(json!({"service": service, "detail": detail, "at": now()}));
                }
            }
        }
    }

    /// A refusal decided while the old worker still serves; it keeps serving.
    pub(super) fn refuse_restart(
        &self,
        s: &mut Inner,
        stage: &str,
        message: &str,
        fields: Object,
    ) -> Object {
        self.settle_restart(s, "refused", message, obj(json!({"stage": stage})));
        self.save_failure_record(s, "restart refusal");
        mlog!(
            Error,
            "worker restart refused at {stage} stage{}; the serving worker is retained: {message}",
            Self::trace_total_suffix(s)
        );
        merge(obj(json!({"ok": false, "message": message})), fields)
    }

    pub(super) fn failure_retry_delay(consecutive: i64, recent: i64) -> f64 {
        (2f64.powi(consecutive.max(recent).min(64) as i32)).min(60.0)
    }

    pub(super) fn account_failure(&self, s: &mut Inner) -> (f64, i64, i64) {
        let at = now();
        let mut history = self.recent_failure_times(s, at);
        history.push(at);
        let keep = history.len().saturating_sub(DEFAULT_FAILURE_HISTORY_KEEP);
        let history = history.split_off(keep);
        let failures = s.state.i64_of("consecutiveFailures").unwrap_or(0) + 1;
        let active = s.state.f64_of("activeFailureAt");
        s.state.insert("failureHistory".into(), json!(history));
        s.state.insert(
            "activeFailureAt".into(),
            json!(if active > 0.0 { active } else { at }),
        );
        s.state.insert("lastFailureAt".into(), json!(at));
        s.state
            .insert("consecutiveFailures".into(), json!(failures));
        (at, history.len() as i64, failures)
    }

    /// A generation that failed before its worker ran is retried, never latched at once.
    pub(super) fn replacement_failed(
        &self,
        s: &mut Inner,
        source: &str,
        message: &str,
        inputs: Option<Prepared>,
        reset_failed: bool,
    ) -> Object {
        let (at, recent, consecutive) = self.account_failure(s);
        s.state.insert("lastFailureReason".into(), json!(message));
        s.state
            .insert("lastExitCause".into(), json!("replacement_start_failed"));
        if recent >= self.max_failures {
            s.state.insert("replacementRetry".into(), json!({}));
            s.replacement_inputs = None;
            s.state.insert("nextRetryAt".into(), json!(0.0));
            let paused = format!(
                "{message}; worker failed {recent} times in {:.0}s; recovery paused",
                self.failure_window
            );
            Self::set_observed(s, "crashloop", &paused);
            self.settle_restart(s, "paused", &paused, Object::new());
            self.save_failure_record(s, "paused recovery");
            mlog!(
                Error,
                "worker recovery paused after {recent} failures in {:.0}s; explicit start/restart is required to reset the crash-loop budget: {message}",
                self.failure_window
            );
            return obj(json!({"ok": false, "message": paused}));
        }
        let delay = Self::failure_retry_delay(consecutive, recent);
        s.state.insert("nextRetryAt".into(), json!(at + delay));
        let retry = merge(
            s.state.obj_of("replacementRetry"),
            obj(
                json!({"source": source, "resetFailed": reset_failed, "failedAt": at, "error": message.chars().take(2000).collect::<String>()}),
            ),
        );
        s.state
            .insert("replacementRetry".into(), Value::Object(retry));
        s.replacement_inputs = inputs;
        let retrying = format!("{message}; retrying in {delay:.0}s");
        Self::set_observed(s, "starting", &retrying);
        self.settle_restart(
            s,
            "retrying",
            &retrying,
            obj(json!({"nextRetryAt": at + delay})),
        );
        self.save_failure_record(s, "replacement retry");
        mlog!(
            Error,
            "worker replacement failed to start (failure {recent}/{} in {:.0}s window, source={source}): {message}; retrying in {delay:.0}s",
            self.max_failures,
            self.failure_window
        );
        obj(json!({
            "ok": true, "retrying": true, "alreadyRunning": false, "launcherPid": null,
            "message": format!("replacement start failed; the manager retries in {delay:.0}s: {message}"),
        }))
    }

    pub(super) fn restart_configuration(&self, s: &Inner) -> String {
        let worker = Self::worker(s);
        json::python_compact_sorted(&json!({
            "desired": s.state.get("desired"), "pid": worker.get("pid"),
            "processStartTime": worker.get("processStartTime"), "serverArgs": s.state.get("serverArgs"),
            "serverEnv": s.state.get("serverEnv"), "port": self.port(s),
        }))
    }

    pub(super) fn disable_legacy_guard(&self) {
        let _ = std::fs::create_dir_all(&self.data_dir);
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(
            self.data_dir
                .join(crate::datapaths::LEGACY_GUARD_DISABLED_FILE),
        );
    }

    pub(super) fn maintain_process_logs(&self, s: &mut Inner, force: bool) {
        if !force
            && s.last_log_maintenance
                .map(|at| at.elapsed().as_secs_f64() < LOG_MAINTENANCE_SECONDS)
                .unwrap_or(false)
        {
            return;
        }
        s.last_log_maintenance = Some(Instant::now());
        for failure in crate::log_retention::maintain_manager_logs(&self.logs_dir) {
            mlog!(Warning, "{failure}");
        }
        if force
            || s.last_scratch_maintenance
                .map(|at| at.elapsed().as_secs_f64() >= SCRATCH_MAINTENANCE_SECONDS)
                .unwrap_or(true)
        {
            s.last_scratch_maintenance = Some(Instant::now());
            let data_root = self
                .explicit_maintenance_data_dir(s)
                .unwrap_or_else(|| self.data_dir.clone());
            crate::scratch_retention::request_project_sweep(
                self.project.clone(),
                self.source_root.clone(),
                data_root,
                self.data_dir.clone(),
            );
        }
    }

    fn explicit_maintenance_data_dir(&self, s: &Inner) -> Option<PathBuf> {
        let server_env = Self::server_env(s);
        let dotenv = envpolicy::read_dotenv(&self.project.join(".env")).unwrap_or_default();
        let has_explicit = server_env
            .get("TOFU_DATA_DIR")
            .or_else(|| dotenv.get("TOFU_DATA_DIR"))
            .is_some_and(|value| !value.trim().is_empty());
        has_explicit.then(|| datapaths::worker_data_directory(&self.project, &dotenv, &server_env))
    }
}

#[cfg(test)]
mod restart_preparation_state_tests {
    use super::*;

    fn test_manager() -> (std::path::PathBuf, std::sync::Arc<LifecycleManager>) {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "tofu-manager-prep-state-{}-{}-{}",
            std::process::id(),
            (now() * 1000.0) as u128,
            NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mgr = LifecycleManager::new(&dir, dir.clone()).expect("manager");
        (dir, mgr)
    }

    #[test]
    fn restart_quiescence_decision_is_persisted_beside_the_restart_record() {
        let (dir, mgr) = test_manager();
        {
            let mut s = mgr.lock();
            s.state.insert(
                "lastRestart".into(),
                json!({
                    "source": "release-server",
                    "outcome": "started",
                    "restartId": "restart:test:1",
                    "startedAt": now() - 1.0,
                }),
            );
            mgr.save_logged(&mut s);
        }
        mgr.record_restart_quiescence(json!({
            "outcome": "deadline",
            "observed": true,
            "inFlightAtRelease": 2,
            "settlement": "live_attempts_force_settled",
            "proceedReason": "deadline-live-attempts-force-settled",
        }));
        let persisted: Value =
            serde_json::from_str(&std::fs::read_to_string(&mgr.state_path).unwrap()).unwrap();
        assert_eq!(
            persisted["lastRestart"]["triggerQuiesce"]["settlement"],
            json!("live_attempts_force_settled"),
            "{persisted}"
        );
        assert_eq!(
            persisted["lastRestart"]["triggerQuiesce"]["proceedReason"],
            json!("deadline-live-attempts-force-settled")
        );
        assert_eq!(
            persisted["lastRestart"]["triggerQuiesce"]["inFlightAtRelease"],
            json!(2)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_restart_preparation_tracks_phases_and_settle_transitions() {
        let (dir, mgr) = test_manager();
        let mut s = mgr.lock();
        s.state.insert(
            "lastRestart".into(),
            json!({
                "source": "application-restart",
                "outcome": "started",
                "startedAt": now() - 5.0,
            }),
        );
        LifecycleManager::set_restart_preparation(&mut s, "compiling", 4);
        assert_eq!(s.state["lastRestart"]["preparation"]["phase"], "compiling");
        assert_eq!(s.state["lastRestart"]["preparation"]["elapsedSeconds"], 4);

        mgr.settle_restart(&mut s, "refused", "build failed", Object::new());
        assert_eq!(s.state["lastRestart"]["outcome"], "refused");
        assert_eq!(s.state["lastRestart"]["preparation"]["phase"], "failed");

        // On completed restart, preparation is cleared.
        s.state.insert(
            "lastRestart".into(),
            json!({
                "source": "application-restart",
                "outcome": "started",
                "startedAt": now() - 2.0,
                "preparation": {"phase": "prepared", "elapsedSeconds": 2, "updatedAt": now()},
            }),
        );
        mgr.settle_restart(&mut s, "completed", "ok", Object::new());
        assert_eq!(s.state["lastRestart"]["outcome"], "completed");
        assert!(s.state["lastRestart"].get("preparation").is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_logged_skips_disk_rewrite_when_no_structural_field_changed() {
        use std::os::unix::fs::MetadataExt;

        let (dir, mgr) = test_manager();
        {
            let mut s = mgr.lock();
            mgr.save_logged(&mut s);
            let meta_before = std::fs::metadata(&mgr.state_path).expect("initial state written");
            let ino_before = meta_before.ino();
            let updated_before = s.state.f64_of("updatedAt");

            // Calling save_logged again with zero structural field changes must
            // skip write_atomic + fsync entirely (same inode and updatedAt).
            mgr.save_logged(&mut s);
            let meta_after_noop = std::fs::metadata(&mgr.state_path).unwrap();
            assert_eq!(meta_after_noop.ino(), ino_before);
            assert_eq!(s.state.f64_of("updatedAt"), updated_before);

            // Mutating any structural field triggers an immediate atomic write.
            s.state
                .insert("lastError".into(), json!("disk-dirty-check"));
            mgr.save_logged(&mut s);
            let persisted: Value =
                serde_json::from_str(&std::fs::read_to_string(&mgr.state_path).unwrap()).unwrap();
            assert_eq!(persisted["lastError"], json!("disk-dirty-check"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
