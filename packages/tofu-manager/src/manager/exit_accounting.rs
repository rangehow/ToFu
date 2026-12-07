//! Worker exit observation, planned-exit consumption and failure accounting.

use super::{
    cgroup_oom_kill_count, obj, value_text, Inner, LifecycleManager, CLEAN_WORKER_EXIT_REASONS,
    DEFAULT_EXIT_INTENT_WINDOW,
};
use crate::json::{read_object, Object, ObjectExt};
use crate::mlog;
use crate::procfs::{self, hostname};
use crate::timing::now;
use serde_json::{json, Value};

impl LifecycleManager {
    // ── exit accounting ────────────────────────────────────────────────

    pub(super) fn clean_exit_marker(&self, s: &Inner) -> Option<Object> {
        let worker = Self::worker(s);
        let pid = worker.i64_of("pid")?;
        let marker = read_object(&self.storage_data_dir(s).join(".server_shutdown.json"));
        let reason = marker.str_of("reason").to_owned();
        if marker.str_of("state") != "clean"
            || marker.i64_of("pid") != Some(pid)
            || marker.str_of("host") != hostname()
            || !CLEAN_WORKER_EXIT_REASONS.contains(&reason.as_str())
        {
            return None;
        }
        let clean_ts = marker.get("clean_ts").and_then(Value::as_f64)?;
        let spawned = worker.f64_of("spawnedAt");
        if !clean_ts.is_finite() || clean_ts < (spawned - 1.0).max(0.0) || clean_ts > now() + 5.0 {
            return None;
        }
        let key = format!("{pid}:{clean_ts:.6}:{reason}");
        Some(obj(json!({
            "pid": pid, "reason": reason, "cleanTs": clean_ts, "markerKey": key,
            "alreadyConsumed": key == s.state.str_of("lastConsumedExitMarker"),
        })))
    }

    pub(super) fn pending_exit_intent(s: &Inner, pid: i64, clean_ts: f64) -> Object {
        let intent = s.state.obj_of("pendingWorkerExitIntent");
        let reason = intent.str_of("reason");
        if intent.i64_of("pid") != Some(pid)
            || intent.str_of("host") != hostname()
            || !matches!(reason, "manual" | "restart")
        {
            return Object::new();
        }
        let Some(requested) = intent.get("requestedAt").and_then(Value::as_f64) else {
            return Object::new();
        };
        let spawned = Self::worker(s).f64_of("spawnedAt");
        if !requested.is_finite()
            || requested < (spawned - 1.0).max(0.0)
            || requested > now() + 5.0
            || requested > clean_ts + 1.0
            || clean_ts - requested > DEFAULT_EXIT_INTENT_WINDOW
        {
            return Object::new();
        }
        intent
    }

    pub(super) fn departed_worker_exit(&self, s: &Inner) -> Object {
        let Some(clean) = self.clean_exit_marker(s) else {
            return obj(json!({"kind": "failure"}));
        };
        if clean.truthy("alreadyConsumed") {
            return obj(json!({"kind": "failure"}));
        }
        let mut reason = clean.str_of("reason").to_owned();
        let pid = clean.i64_of("pid").unwrap_or(0);
        let clean_ts = clean.f64_of("cleanTs");
        let intent = Self::pending_exit_intent(s, pid, clean_ts);
        if reason == "signal" && !intent.is_empty() {
            reason = intent.str_of("reason").to_owned();
        }
        let planned = |recovery: &str, reason: &str| {
            obj(
                json!({"kind": "planned", "reason": reason, "pid": pid, "markerKey": clean.str_of("markerKey"),
                       "exitedAt": clean_ts, "recoverySource": recovery}),
            )
        };
        match reason.as_str() {
            "manual" => planned("", "manual"),
            "restart" => {
                let recovery = if intent.str_of("recoverySource").is_empty() {
                    "clean-restart-recovery"
                } else {
                    intent.str_of("recoverySource")
                };
                planned(recovery, "restart")
            }
            "signal" => {
                let ready = s.state.f64_of("workerReadyLoggedAt");
                if 0.0 < ready && ready <= clean_ts + 1.0 {
                    planned("external-drain-recovery", "signal")
                } else {
                    obj(
                        json!({"kind": "failure", "exitedAt": clean_ts, "exitCause": "unintended_signal",
                               "failureReason": format!("worker exited after unplanned graceful signal pid {pid}")}),
                    )
                }
            }
            _ => obj(
                json!({"kind": "failure", "exitedAt": clean_ts, "exitCause": "memory_recycle",
                            "failureReason": format!("worker requested graceful memory recycle pid {pid}")}),
            ),
        }
    }

    /// Exit status of a retired generation, read before it is reaped.
    pub(super) fn worker_exit_observation(s: &mut Inner, worker: &Object) -> Object {
        let pid = worker.i64_of("pid").unwrap_or(0);
        let observation =
            procfs::exit_observation(pid, worker.i64_of("processStartTime").unwrap_or(0));
        if !observation.is_empty() {
            return observation;
        }
        let Some(child) = s
            .worker_process
            .as_mut()
            .filter(|child| child.id() as i64 == pid)
        else {
            return observation;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                use std::os::unix::process::ExitStatusExt;
                s.worker_process = None;
                let signal = status.signal();
                obj(json!({
                    "pid": pid, "processStartTime": worker.get("processStartTime"), "source": "popen_returncode",
                    "rawStatus": null, "signal": signal, "signalName": signal.map(procfs::signal_name).unwrap_or_default(),
                    "exitCode": status.code(), "coreDumpFlag": null,
                }))
            }
            _ => Object::new(),
        }
    }

    pub(super) fn reap_retired_worker(s: &mut Inner, worker: &Object) {
        let pid = worker.i64_of("pid").unwrap_or(0);
        if let Some(child) = s.worker_process.as_mut() {
            if child.id() as i64 == pid {
                if !matches!(child.try_wait(), Ok(None)) {
                    s.worker_process = None;
                }
                return;
            }
        }
        procfs::reap_exited_child(pid, worker.i64_of("processStartTime").unwrap_or(0));
    }

    pub(super) fn log_worker_exit(worker: &Object, observation: &Object, level: crate::log::Level) {
        let message = if observation.is_empty() {
            format!(
                "worker process exit observation unavailable pid={}: not an unreaped child of this Supervisor process",
                value_text(worker.get("pid").unwrap_or(&Value::Null))
            )
        } else {
            format!(
                "worker process exit observation: {}",
                Value::Object(observation.clone())
            )
        };
        crate::log::write(level, "server_manager", &message);
    }

    /// Consume one controlled exit without spending crash-loop budget.
    pub(super) fn record_planned_exit(
        &self,
        s: &mut Inner,
        reason: &str,
        pid: Option<i64>,
        marker_key: &str,
        recovery: &str,
        exited_at: Option<f64>,
    ) -> bool {
        if !marker_key.is_empty() && marker_key == s.state.str_of("lastConsumedExitMarker") {
            return false;
        }
        let retired = Self::worker(s);
        let planned = s.state.i64_of("plannedExitCount").unwrap_or(0) + 1;
        s.state.insert("plannedExitCount".into(), json!(planned));
        s.state.insert(
            "lastWorkerExitAt".into(),
            json!(exited_at.unwrap_or_else(now)),
        );
        s.state
            .insert("lastWorkerExitKind".into(), json!("planned"));
        s.state.insert("lastWorkerExitReason".into(), json!(reason));
        s.state
            .insert("lastConsumedExitMarker".into(), json!(marker_key));
        s.state
            .insert("pendingRecoverySource".into(), json!(recovery));
        s.state.insert("pendingWorkerExitIntent".into(), json!({}));
        s.state.insert("nextRetryAt".into(), json!(0.0));
        let observation = Self::worker_exit_observation(s, &retired);
        s.state.insert(
            "lastWorkerProcessExit".into(),
            Value::Object(observation.clone()),
        );
        s.state.insert("worker".into(), json!({}));
        mlog!(
            Info,
            "worker controlled exit recorded pid={} reason={reason} recovery={}",
            pid.map(|p| p.to_string()).unwrap_or_else(|| "None".into()),
            if recovery.is_empty() {
                "none"
            } else {
                recovery
            }
        );
        Self::log_worker_exit(&retired, &observation, crate::log::Level::Info);
        self.save_logged(s);
        Self::reap_retired_worker(s, &retired);
        true
    }

    pub(super) fn account_worker_failure(
        &self,
        s: &mut Inner,
        exit_cause: &str,
        failure_reason: &str,
        exited_at: Option<f64>,
    ) -> (f64, i64, i64, Object) {
        let (at, recent, failures) = self.account_failure(s);
        let prior_oom = s.state.i64_of("lastCgroupOomKillCount");
        let current_oom = cgroup_oom_kill_count();
        let oom_delta = match (prior_oom, current_oom) {
            (Some(prior), Some(current)) => (current - prior).max(0),
            _ => 0,
        };
        if let Some(current) = current_oom {
            s.state
                .insert("lastCgroupOomKillCount".into(), json!(current));
        }
        let prior_error = s.state.str_of("lastError").to_owned();
        let retired = Self::worker(s);
        let observation = Self::worker_exit_observation(s, &retired);
        s.state.insert(
            "lastWorkerProcessExit".into(),
            Value::Object(observation.clone()),
        );
        let (cause, reason) = if !exit_cause.is_empty() && !failure_reason.is_empty() {
            (exit_cause.to_owned(), failure_reason.to_owned())
        } else if oom_delta > 0 {
            (
                "cgroup_oom_event".into(),
                format!("worker disappeared while shared cgroup oom_kill advanced by {oom_delta}"),
            )
        } else if prior_error.starts_with("recovered wedged worker") {
            ("health_wedge".into(), prior_error.clone())
        } else if observation.truthy("signal") {
            (
                "fatal_signal".into(),
                format!(
                    "worker pid={} terminated with {} ({}); signal sender unknown; inspect the native core",
                    value_text(&observation["pid"]),
                    observation.str_of("signalName"),
                    value_text(&observation["signal"])
                ),
            )
        } else {
            (
                "unexpected_exit".into(),
                if prior_error.is_empty() {
                    "worker exited unexpectedly".into()
                } else {
                    prior_error
                },
            )
        };
        for (key, value) in [
            ("lastFailureReason", json!(reason)),
            ("lastExitCause", json!(cause)),
            ("lastWorkerExitAt", json!(exited_at.unwrap_or(at))),
            ("lastWorkerExitKind", json!("failure")),
            ("lastWorkerExitReason", json!(cause)),
            ("lastCgroupOomDelta", json!(oom_delta)),
            (
                "restartCount",
                json!(s.state.i64_of("restartCount").unwrap_or(0) + 1),
            ),
            (
                "workerFailureCount",
                json!(s.state.i64_of("workerFailureCount").unwrap_or(0) + 1),
            ),
            ("pendingWorkerExitIntent", json!({})),
            ("worker", json!({})),
        ] {
            s.state.insert(key.into(), value);
        }
        mlog!(
            Warning,
            "worker failure {recent}/{} in {:.0}s window (consecutive={failures}, cause={cause}): {reason}",
            self.max_failures,
            self.failure_window
        );
        Self::log_worker_exit(&retired, &observation, crate::log::Level::Warning);
        (at, recent, failures, retired)
    }

    /// Record a gone generation's exit before anything retires its record.
    pub(super) fn settle_departed_worker(&self, s: &mut Inner) {
        let worker = Self::worker(s);
        let Some(pid) = worker.i64_of("pid") else {
            return;
        };
        let host = worker.str_of("host");
        if (!host.is_empty() && host != hostname()) || Self::launcher_is_alive(s) {
            return;
        }
        mlog!(Info, "worker pid={pid} exited while unobserved; recording its exit before the record is retired");
        let departed = self.departed_worker_exit(s);
        if departed.str_of("kind") == "planned" {
            self.record_planned_exit(
                s,
                departed.str_of("reason"),
                departed.i64_of("pid"),
                departed.str_of("markerKey"),
                "",
                departed.get("exitedAt").and_then(Value::as_f64),
            );
            return;
        }
        let (_, _, _, retired) = self.account_worker_failure(
            s,
            departed.str_of("exitCause"),
            departed.str_of("failureReason"),
            departed.get("exitedAt").and_then(Value::as_f64),
        );
        self.save_logged(s);
        Self::reap_retired_worker(s, &retired);
    }
}
