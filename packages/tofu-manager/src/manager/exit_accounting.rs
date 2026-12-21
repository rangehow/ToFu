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
use std::path::Path;

impl LifecycleManager {
    // ── exit accounting ────────────────────────────────────────────────

    pub(super) fn remember_departed_storage_selection(s: &mut Inner, worker: &Object) {
        let directory = Path::new(worker.str_of("dataDirectory"));
        if directory.is_absolute() {
            Self::remember_replacement_data_directory(s, directory);
        }
        if let Some(selection) = worker.get("storageSelectionSha256").and_then(Value::as_str) {
            Self::remember_replacement_storage_selection(
                s,
                selection,
                worker.get("localStorageLease").and_then(Value::as_bool),
            );
        }
    }

    pub(super) fn clean_exit_marker(&self, s: &Inner) -> Option<Object> {
        let worker = Self::worker(s);
        let pid = worker.i64_of("pid")?;
        let marker = read_object(&self.storage_data_dir(s).join(".server_shutdown.json"));
        let reason = marker.str_of("reason").to_owned();
        if marker.str_of("state") != "clean"
            || marker.i64_of("pid") != Some(pid)
            || !procfs::same_host(&marker.str_of("host"), &hostname())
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
            || !procfs::same_host(&intent.str_of("host"), &hostname())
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
                s.worker_process = None;
                #[cfg(unix)]
                let signal = {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal()
                };
                #[cfg(not(unix))]
                let signal: Option<i32> = None;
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
        // A manager-initiated restart may already have committed new settings.
        // Its automatic storage recovery callers pin their directory before stop.
        if !recovery.is_empty() && recovery != "manager-restart" {
            Self::remember_departed_storage_selection(s, &retired);
        }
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
        Self::remember_departed_storage_selection(s, &retired);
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
        if (!host.is_empty() && !procfs::same_host(&host, &hostname()))
            || Self::launcher_is_alive(s)
        {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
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
                "tofu-exit-acct-{label}-{}-{:?}",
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

    fn write_shutdown_marker(mgr: &LifecycleManager, s: &Inner, marker: Value) {
        let dir = mgr.storage_data_dir(s);
        std::fs::create_dir_all(&dir).expect("create storage dir");
        std::fs::write(dir.join(".server_shutdown.json"), marker.to_string())
            .expect("write shutdown marker");
    }

    fn wait_child_zombie(pid: i64, mut pipe: std::process::ChildStdout) {
        let mut sink = Vec::new();
        pipe.read_to_end(&mut sink).expect("wait for pipe EOF");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !procfs::stat_fields(pid).is_some_and(|fields| fields[0] == "Z") {
            assert!(
                std::time::Instant::now() < deadline,
                "child pid={pid} never entered zombie state"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn clean_exit_marker_validates_pid_host_reason_bounds_and_consumption() {
        let fx = ScratchManager::new("marker");
        let mut s = fx.mgr.lock();
        let t = now();
        let here = hostname();
        s.state.insert(
            "worker".into(),
            json!({"pid": 4242, "host": here, "spawnedAt": t - 10.0}),
        );

        // Valid marker accepted.
        write_shutdown_marker(
            &fx.mgr,
            &s,
            json!({"state": "clean", "pid": 4242, "host": here, "reason": "restart", "clean_ts": t - 2.0}),
        );
        let parsed = fx.mgr.clean_exit_marker(&s).expect("valid marker accepted");
        assert_eq!(parsed.i64_of("pid"), Some(4242));
        assert_eq!(parsed.str_of("reason"), "restart");
        assert!(!parsed.truthy("alreadyConsumed"));
        let marker_key = parsed.str_of("markerKey").to_owned();

        // Consumed marker flagged when matching lastConsumedExitMarker.
        s.state
            .insert("lastConsumedExitMarker".into(), json!(marker_key));
        let consumed = fx
            .mgr
            .clean_exit_marker(&s)
            .expect("consumed marker still parses");
        assert!(consumed.truthy("alreadyConsumed"));

        // Wrong PID, wrong host, unsupported reason, out-of-window timestamps all rejected.
        for bad in [
            json!({"state": "clean", "pid": 9999, "host": here, "reason": "manual", "clean_ts": t - 2.0}),
            json!({"state": "clean", "pid": 4242, "host": "other-host", "reason": "manual", "clean_ts": t - 2.0}),
            json!({"state": "dirty", "pid": 4242, "host": here, "reason": "manual", "clean_ts": t - 2.0}),
            json!({"state": "clean", "pid": 4242, "host": here, "reason": "crash", "clean_ts": t - 2.0}),
            json!({"state": "clean", "pid": 4242, "host": here, "reason": "manual", "clean_ts": t - 20.0}),
            json!({"state": "clean", "pid": 4242, "host": here, "reason": "manual", "clean_ts": t + 30.0}),
        ] {
            write_shutdown_marker(&fx.mgr, &s, bad);
            assert_eq!(fx.mgr.clean_exit_marker(&s), None);
        }
    }

    #[test]
    fn departed_worker_exit_classifies_planned_intents_ready_signals_and_failures() {
        let fx = ScratchManager::new("departed");
        let mut s = fx.mgr.lock();
        let t = now();
        let here = hostname();
        s.state.insert(
            "worker".into(),
            json!({"pid": 5150, "host": here, "spawnedAt": t - 20.0}),
        );

        // No marker -> failure.
        assert_eq!(fx.mgr.departed_worker_exit(&s).str_of("kind"), "failure");

        // Manual clean exit -> planned with empty recovery source.
        write_shutdown_marker(
            &fx.mgr,
            &s,
            json!({"state": "clean", "pid": 5150, "host": here, "reason": "manual", "clean_ts": t - 1.0}),
        );
        let manual = fx.mgr.departed_worker_exit(&s);
        assert_eq!(manual.str_of("kind"), "planned");
        assert_eq!(manual.str_of("reason"), "manual");
        assert_eq!(manual.str_of("recoverySource"), "");

        // Signal exit with matching pending restart intent -> promoted to planned restart using intent recoverySource.
        write_shutdown_marker(
            &fx.mgr,
            &s,
            json!({"state": "clean", "pid": 5150, "host": here, "reason": "signal", "clean_ts": t - 1.0}),
        );
        s.state.insert(
            "pendingWorkerExitIntent".into(),
            json!({"pid": 5150, "host": here, "reason": "restart", "requestedAt": t - 5.0, "recoverySource": "deploy-restart"}),
        );
        let promoted = fx.mgr.departed_worker_exit(&s);
        assert_eq!(promoted.str_of("kind"), "planned");
        assert_eq!(promoted.str_of("reason"), "restart");
        assert_eq!(promoted.str_of("recoverySource"), "deploy-restart");

        // Signal without intent BEFORE workerReadyLoggedAt -> unintended_signal failure.
        s.state.insert("pendingWorkerExitIntent".into(), json!({}));
        s.state.insert("workerReadyLoggedAt".into(), json!(0.0));
        let unintended = fx.mgr.departed_worker_exit(&s);
        assert_eq!(unintended.str_of("kind"), "failure");
        assert_eq!(unintended.str_of("exitCause"), "unintended_signal");
        assert!(unintended.str_of("failureReason").contains("5150"));

        // Signal without intent AFTER workerReadyLoggedAt -> planned external-drain-recovery.
        s.state
            .insert("workerReadyLoggedAt".into(), json!(t - 10.0));
        let drained = fx.mgr.departed_worker_exit(&s);
        assert_eq!(drained.str_of("kind"), "planned");
        assert_eq!(drained.str_of("reason"), "signal");
        assert_eq!(drained.str_of("recoverySource"), "external-drain-recovery");

        // memory_recycle marker -> accounted as memory_recycle failure.
        write_shutdown_marker(
            &fx.mgr,
            &s,
            json!({"state": "clean", "pid": 5150, "host": here, "reason": "memory_recycle", "clean_ts": t - 1.0}),
        );
        let recycled = fx.mgr.departed_worker_exit(&s);
        assert_eq!(recycled.str_of("kind"), "failure");
        assert_eq!(recycled.str_of("exitCause"), "memory_recycle");

        // Expired pending intent (> DEFAULT_EXIT_INTENT_WINDOW) is ignored.
        s.state.insert(
            "pendingWorkerExitIntent".into(),
            json!({"pid": 5150, "host": here, "reason": "manual", "requestedAt": t - DEFAULT_EXIT_INTENT_WINDOW - 10.0}),
        );
        assert!(LifecycleManager::pending_exit_intent(&s, 5150, t - 1.0).is_empty());
    }

    #[test]
    fn record_planned_exit_is_idempotent_and_preserves_failure_budget() {
        let fx = ScratchManager::new("planned-idempotent");
        let mut s = fx.mgr.lock();
        let data_dir = fx.dir.join("worker/data");
        s.state.insert(
            "worker".into(),
            json!({"pid": 7777, "host": hostname(), "dataDirectory": data_dir}),
        );
        let key = "7777:100.000000:restart";

        assert!(fx.mgr.record_planned_exit(
            &mut s,
            "restart",
            Some(7777),
            key,
            "clean-restart-recovery",
            Some(100.0),
        ));
        assert_eq!(s.state.i64_of("plannedExitCount"), Some(1));
        assert_eq!(s.state.i64_of("workerFailureCount"), Some(0));
        assert_eq!(s.state.str_of("lastWorkerExitKind"), "planned");
        assert_eq!(s.state.str_of("lastWorkerExitReason"), "restart");
        assert_eq!(
            s.state.str_of("pendingRecoverySource"),
            "clean-restart-recovery"
        );
        assert!(s.state.obj_of("worker").is_empty());
        assert_eq!(fx.mgr.worker_data_directory(&s), data_dir);

        // Duplicate consumption of the same marker key is a no-op.
        assert!(!fx.mgr.record_planned_exit(
            &mut s,
            "restart",
            Some(7777),
            key,
            "clean-restart-recovery",
            Some(100.0),
        ));
        assert_eq!(s.state.i64_of("plannedExitCount"), Some(1));
    }

    #[test]
    fn worker_exit_observation_captures_exit_code_fatal_signal_and_reaps_child() {
        let fx = ScratchManager::new("reap");
        let mut s = fx.mgr.lock();

        // 1. Non-zero exit code child.
        let mut exit_child = Command::new("sh")
            .args(["-c", "exit 7"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn exit-7 child");
        let exit_pid = i64::from(exit_child.id());
        let exit_ticks = procfs::start_ticks(exit_pid).expect("child start ticks");
        let exit_pipe = exit_child.stdout.take().expect("stdout pipe");
        s.worker_process = Some(exit_child);
        let data_dir = fx.dir.join("worker/data");
        s.state.insert(
            "worker".into(),
            json!({"pid": exit_pid, "host": hostname(), "processStartTime": exit_ticks,
                   "dataDirectory": data_dir}),
        );
        wait_child_zombie(exit_pid, exit_pipe);

        let (_at, recent, failures, retired) = fx.mgr.account_worker_failure(&mut s, "", "", None);
        assert_eq!(recent, 1);
        assert_eq!(failures, 1);
        assert_eq!(s.state.str_of("lastExitCause"), "unexpected_exit");
        assert_eq!(s.state["lastWorkerProcessExit"]["exitCode"], json!(7));
        assert_eq!(s.state.i64_of("workerFailureCount"), Some(1));
        assert_eq!(s.state.i64_of("restartCount"), Some(1));
        assert_eq!(fx.mgr.worker_data_directory(&s), data_dir);
        LifecycleManager::reap_retired_worker(&mut s, &retired);
        assert!(s.worker_process.is_none());

        // 2. Fatal SIGKILL signal child.
        let mut sig_child = Command::new("sh")
            .args(["-c", "kill -KILL $$"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sigkill child");
        let sig_pid = i64::from(sig_child.id());
        let sig_ticks = procfs::start_ticks(sig_pid).expect("sig child start ticks");
        let sig_pipe = sig_child.stdout.take().expect("sig stdout pipe");
        s.worker_process = Some(sig_child);
        s.state.insert(
            "worker".into(),
            json!({"pid": sig_pid, "host": hostname(), "processStartTime": sig_ticks}),
        );
        wait_child_zombie(sig_pid, sig_pipe);

        let (_at, recent, failures, retired) = fx.mgr.account_worker_failure(&mut s, "", "", None);
        assert_eq!(recent, 2);
        assert_eq!(failures, 2);
        assert_eq!(s.state.str_of("lastExitCause"), "fatal_signal");
        assert!(
            s.state.str_of("lastFailureReason").contains("SIGKILL"),
            "expected SIGKILL in reason: {}",
            s.state.str_of("lastFailureReason")
        );
        assert_eq!(s.state["lastWorkerProcessExit"]["signal"], json!(9));
        assert_eq!(
            s.state["lastWorkerProcessExit"]["signalName"],
            json!("SIGKILL")
        );
        LifecycleManager::reap_retired_worker(&mut s, &retired);
        assert!(s.worker_process.is_none());
    }

    #[test]
    fn settle_departed_worker_records_unobserved_exits_and_skips_remote_hosts() {
        let fx = ScratchManager::new("unobserved");
        let mut s = fx.mgr.lock();

        // Remote host worker is never settled or retired locally.
        s.state.insert(
            "worker".into(),
            json!({"pid": 999999, "host": "remote-node.invalid"}),
        );
        fx.mgr.settle_departed_worker(&mut s);
        assert_eq!(s.state.obj_of("worker").i64_of("pid"), Some(999999));
        assert_eq!(s.state.i64_of("workerFailureCount"), Some(0));

        // Local unobserved dead worker with no clean marker is recorded as a failure.
        s.state.insert(
            "worker".into(),
            json!({"pid": 999999, "host": hostname(), "spawnedAt": now() - 5.0}),
        );
        fx.mgr.settle_departed_worker(&mut s);
        assert!(s.state.obj_of("worker").is_empty());
        assert_eq!(s.state.i64_of("workerFailureCount"), Some(1));
        assert_eq!(s.state.str_of("lastWorkerExitKind"), "failure");

        // Local unobserved dead worker with clean manual marker is recorded as planned.
        let t = now();
        s.state.insert(
            "worker".into(),
            json!({"pid": 888888, "host": hostname(), "spawnedAt": t - 5.0}),
        );
        write_shutdown_marker(
            &fx.mgr,
            &s,
            json!({"state": "clean", "pid": 888888, "host": hostname(), "reason": "manual", "clean_ts": t - 1.0}),
        );
        fx.mgr.settle_departed_worker(&mut s);
        assert!(s.state.obj_of("worker").is_empty());
        assert_eq!(s.state.i64_of("plannedExitCount"), Some(1));
        assert_eq!(s.state.i64_of("workerFailureCount"), Some(1));
        assert_eq!(s.state.str_of("lastWorkerExitKind"), "planned");
    }
}
