//! Worker heartbeat/readiness probes and storage-authority lease coordination.

use super::{
    boot_heartbeat_grace_seconds, int_of, value_text, Inner, LifecycleManager,
    DEFAULT_ORPHAN_SIDECAR_REAP_WAIT, DEFAULT_SIDECAR_LEASE_RELEASE_WAIT,
    DEFAULT_STORAGE_LEASE_POLL_INTERVAL, DEFAULT_WEDGE_STALE, RESOURCE_BUDGET_AUTOMATIC_ENV,
    WORKER_BUDGET_STATUS_KEYS,
};
use crate::datapaths;
use crate::envpolicy;
use crate::json::{read_object, Object, ObjectExt};
use crate::lockstatus;
use crate::mlog;
use crate::probe;
use crate::procfs;
use crate::resource_policy::RESOURCE_BUDGET_POLICY_ENV;
use crate::timing::{now, sleep, Deadline};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

impl LifecycleManager {
    // ── heartbeat and readiness ────────────────────────────────────────

    pub(super) fn heartbeat_stale_age(&self, s: &Inner, pid: i64) -> Option<f64> {
        let dotenv = envpolicy::read_dotenv(&self.project.join(".env")).unwrap_or_default();
        let directory = dotenv
            .get("TOFU_HEARTBEAT_DIR")
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| std::env::var("TOFU_HEARTBEAT_DIR").ok())
            .unwrap_or_default();
        let heartbeat =
            datapaths::instance_heartbeat_path(&self.worker_data_directory(s), &directory);
        let value = read_object(&heartbeat);
        if int_of(value.get("pid")) != Some(pid) {
            return None;
        }
        let ts = match value.get("ts") {
            Some(Value::Number(n)) => n.as_f64()?,
            _ => return None,
        };
        let age = now() - ts;
        if age < 0.0 {
            return None;
        }
        let threshold = if value.str_of("phase") == "booting" {
            boot_heartbeat_grace_seconds()
        } else {
            DEFAULT_WEDGE_STALE
        };
        (age > threshold).then_some(age)
    }

    pub(super) fn http_probe(
        &self,
        s: &mut Inner,
        pid: i64,
        start_ticks: Option<i64>,
        force_surface: bool,
    ) -> Object {
        let mode =
            std::fs::read_to_string(self.data_dir.join(".last_serve_mode")).unwrap_or_default();
        let preferred = if mode.trim() == "https" {
            "https"
        } else {
            "http"
        };
        let worker_key = (pid, start_ticks);
        let verify_surface = force_surface || s.certified_surface_worker != Some(worker_key);
        let result = probe::probe_application_readiness_with_surface(
            self.port(s),
            Some(pid),
            preferred,
            2.0,
            verify_surface,
        );
        if result.truthy("liveness") && result.truthy("ready") {
            if verify_surface {
                s.certified_surface_worker = Some(worker_key);
            }
        } else {
            s.certified_surface_worker = None;
        }
        result
    }

    pub(super) fn native_storage_verdict(&self) -> String {
        let record = self.storage.record();
        if record.str_of("state") != "failed" {
            return String::new();
        }
        let error = if record.truthy("error") {
            value_text(&record["error"])
        } else {
            "no error recorded".into()
        };
        if record.truthy("retrying") {
            return format!("native storage host degraded: {error}; it retries the start minutes apart, and an explicit restart retries at once");
        }
        format!("native storage host failed: {error}; explicit restart required")
    }

    pub(super) fn note_unready_worker(&self, s: &mut Inner, pid: i64, readiness_error: &str) {
        let verdict = self.native_storage_verdict();
        let error = if verdict.is_empty() {
            readiness_error.to_owned()
        } else {
            format!("{readiness_error}; {verdict}")
        };
        s.state.insert("readinessBlocker".into(), json!(""));
        if s.state.f64_of("unreadySince") == 0.0 {
            s.state.insert("unreadySince".into(), json!(now()));
        }
        if s.state.str_of("lastError") != error {
            mlog!(Error, "worker pid={pid} is live but not ready: {error}");
        }
        Self::set_observed(s, "degraded", &error);
    }

    /// The worker is live but `/api/ready` reports storage not yet ready.
    ///
    /// This is a boot/restart wait on the storage authority, not a degraded
    /// application surface: keep the process alive, report the blocker
    /// explicitly, and do not count unready churn while storage opens.
    pub(super) fn note_storage_gated_worker(
        &self,
        s: &mut Inner,
        pid: i64,
        readiness_error: &str,
        storage_state: &str,
    ) {
        let verdict = self.native_storage_verdict();
        let error = if verdict.is_empty() {
            readiness_error.to_owned()
        } else {
            format!("{readiness_error}; {verdict}")
        };
        s.state
            .insert("readinessBlocker".into(), json!("storage_unavailable"));
        s.state.insert("storageState".into(), json!(storage_state));
        s.state.insert("unreadySince".into(), json!(0.0));
        if s.state.str_of("lastError") != error {
            mlog!(
                Info,
                "worker pid={pid} is waiting for storage ({storage_state}): {error}"
            );
        }
        Self::set_observed(s, "starting", &error);
    }

    pub(super) fn worker_resource_budget_snapshot(&self, pid: Option<i64>) -> Value {
        let Some(pid) = pid.filter(|pid| *pid > 0) else {
            return Value::Null;
        };
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            return Value::Null;
        }
        #[cfg(target_os = "linux")]
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/environ")) else {
            return Value::Null;
        };
        #[cfg(target_os = "linux")]
        {
            let mut found = std::collections::BTreeMap::new();
            for item in raw.split(|byte| *byte == 0) {
                let Some(at) = item.iter().position(|byte| *byte == b'=') else {
                    continue;
                };
                let key = String::from_utf8_lossy(&item[..at]).into_owned();
                if WORKER_BUDGET_STATUS_KEYS.contains(&key.as_str())
                    || key == RESOURCE_BUDGET_POLICY_ENV
                    || key == RESOURCE_BUDGET_AUTOMATIC_ENV
                {
                    found.insert(key, String::from_utf8_lossy(&item[at + 1..]).into_owned());
                }
            }
            let automatic: BTreeSet<&str> = found
                .get(RESOURCE_BUDGET_AUTOMATIC_ENV)
                .map(String::as_str)
                .unwrap_or("")
                .split(',')
                .filter(|name| self.resource_budget_keys.contains(*name))
                .collect();
            let policy = found
                .get(RESOURCE_BUDGET_POLICY_ENV)
                .cloned()
                .unwrap_or_default();
            let values: Object = WORKER_BUDGET_STATUS_KEYS
                .iter()
                .filter_map(|name| {
                    found
                        .get(*name)
                        .map(|value| (name.to_string(), json!(value)))
                })
                .collect();
            json!({
                "policyVersion": if policy.is_empty() { Value::Null } else { json!(policy) },
                "currentPolicyVersion": self.resource_budget_policy_version,
                "policyCurrent": policy == self.resource_budget_policy_version,
                "automatic": automatic.into_iter().collect::<Vec<_>>(),
                "values": values,
            })
        }
    }

    // ── storage lease ──────────────────────────────────────────────────

    pub(super) fn active_storage_lease(&self, s: &Inner) -> Object {
        self.local_storage_lease_directory(s)
            .map(|directory| lockstatus::read_storage_lease_status(&directory))
            .unwrap_or_default()
    }

    pub(super) fn storage_lease_blocks_worker(&self, lease: &Object) -> bool {
        lease.truthy("held") && !self.storage.owns_lease(lease)
    }

    /// Let a just-stopped worker's child sidecar release its OS lease.
    pub(super) fn wait_for_stopped_sidecar_release(&self, s: &Inner) -> Object {
        self.local_storage_lease_directory(s)
            .map(|directory| self.wait_for_stopped_sidecar_release_at(&directory))
            .unwrap_or_default()
    }

    pub(super) fn wait_for_stopped_sidecar_release_at(&self, data_dir: &Path) -> Object {
        let started = Instant::now();
        let deadline = Deadline::after(DEFAULT_SIDECAR_LEASE_RELEASE_WAIT);
        loop {
            let lease = lockstatus::read_storage_lease_status(data_dir);
            if self.storage.owns_lease(&lease) {
                return lease;
            }
            if !lease.truthy("held") || lease.str_of("kind") != "storage_authority_sql" {
                let waited = started.elapsed().as_secs_f64();
                if waited >= DEFAULT_STORAGE_LEASE_POLL_INTERVAL {
                    mlog!(
                        Info,
                        "stopped storage sidecar released its lease after {waited:.1}s"
                    );
                }
                return lease;
            }
            if deadline.expired() {
                mlog!(Warning, "stopped storage sidecar still holds its lease after {DEFAULT_SIDECAR_LEASE_RELEASE_WAIT:.1}s");
                return self.reap_orphaned_storage_authority_sql(data_dir, lease);
            }
            sleep(DEFAULT_STORAGE_LEASE_POLL_INTERVAL.min(deadline.remaining()));
        }
    }

    fn reap_orphaned_storage_authority_sql(&self, data_dir: &Path, lease: Object) -> Object {
        if self.storage.owns_lease(&lease) {
            return lease;
        }
        let Some(pid) = lease.i64_of("pid") else {
            return lease;
        };
        if !lease.truthy("held")
            || lease.str_of("kind") != "storage_authority_sql"
            || !lease.truthy("holderVerified")
        {
            return lease;
        }
        let (kind, _) =
            lockstatus::legacy_storage_lease_owner(&procfs::cmdline(pid).unwrap_or_default());
        if kind != "storage_authority_sql" {
            mlog!(Warning, "storage lease holder pid={pid} no longer matches a sidecar identity; refusing to reap");
            return lease;
        }
        let expected_ticks = lease
            .i64_of("processStartTime")
            .or_else(|| procfs::start_ticks(pid));
        mlog!(
            Warning,
            "reaping orphaned storage sidecar pid={pid} that survived its worker"
        );
        #[cfg(unix)]
        for (signal, wait, name) in [
            (libc::SIGTERM, DEFAULT_ORPHAN_SIDECAR_REAP_WAIT, "SIGTERM"),
            (libc::SIGKILL, 3.0, "SIGKILL"),
        ] {
            let before = lockstatus::read_storage_lease_status(data_dir);
            if !before.truthy("held") || before.i64_of("pid") != Some(pid) {
                return before;
            }
            if let Some(expected) = expected_ticks {
                if procfs::start_ticks(pid) != Some(expected) {
                    mlog!(
                        Warning,
                        "orphaned storage sidecar pid={pid} start ticks changed before {name}; refusing to signal recycled PID"
                    );
                    return lockstatus::read_storage_lease_status(data_dir);
                }
            } else {
                let (recheck_kind, _) = lockstatus::legacy_storage_lease_owner(
                    &procfs::cmdline(pid).unwrap_or_default(),
                );
                if recheck_kind != "storage_authority_sql" {
                    mlog!(
                        Warning,
                        "orphaned storage sidecar pid={pid} identity changed before {name}; refusing to signal"
                    );
                    return lockstatus::read_storage_lease_status(data_dir);
                }
            }
            if unsafe { libc::kill(pid as i32, signal) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return lockstatus::read_storage_lease_status(data_dir);
                }
                mlog!(
                    Warning,
                    "orphaned storage sidecar pid={pid} {name} failed: {error}"
                );
                return lease;
            }
            let deadline = Deadline::after(wait);
            while !deadline.expired() {
                let current = lockstatus::read_storage_lease_status(data_dir);
                if !current.truthy("held") || current.i64_of("pid") != Some(pid) {
                    mlog!(
                        Info,
                        "orphaned storage sidecar pid={pid} released its lease after {name}"
                    );
                    return current;
                }
                sleep(DEFAULT_STORAGE_LEASE_POLL_INTERVAL);
            }
        }
        #[cfg(windows)]
        {
            if let Some(expected) = expected_ticks {
                if procfs::start_ticks(pid) != Some(expected) {
                    mlog!(
                        Warning,
                        "orphaned storage sidecar pid={pid} start ticks changed before TerminateProcess; refusing to terminate recycled PID"
                    );
                    return lockstatus::read_storage_lease_status(data_dir);
                }
            }
            let _ = crate::win32::terminate_pid(pid as u32, 1);
            let deadline = Deadline::after(DEFAULT_ORPHAN_SIDECAR_REAP_WAIT);
            while !deadline.expired() {
                let current = lockstatus::read_storage_lease_status(data_dir);
                if !current.truthy("held") || current.i64_of("pid") != Some(pid) {
                    mlog!(
                        Info,
                        "orphaned storage sidecar pid={pid} released its lease after TerminateProcess"
                    );
                    return current;
                }
                sleep(DEFAULT_STORAGE_LEASE_POLL_INTERVAL);
            }
        }
        mlog!(
            Error,
            "orphaned storage sidecar pid={pid} survived SIGKILL; start stays refused"
        );
        lease
    }

    pub(super) fn storage_blocker_message(lease: &Object) -> String {
        let label = if lease.str_of("label").is_empty() {
            "Storage operation"
        } else {
            lease.str_of("label")
        };
        let holder = match (lease.i64_of("pid"), lease.str_of("host")) {
            (Some(pid), _) => format!("{label} (PID {pid})"),
            (None, host) if !host.is_empty() => format!("{label} on {host}"),
            _ => label.to_owned(),
        };
        if lease.str_of("kind") == "offline_maintenance" {
            return format!("{holder} holds the storage lease; start is queued and will resume automatically after maintenance");
        }
        format!("{holder} holds the storage lease; refusing to start a second storage authority")
    }

    pub(super) fn defer_for_storage_lease(
        &self,
        s: &mut Inner,
        lease: &Object,
        resume_source: &str,
    ) -> bool {
        let maintenance = lease.str_of("kind") == "offline_maintenance";
        let mut blocker: Object = [
            "held",
            "kind",
            "label",
            "pid",
            "host",
            "startedAt",
            "holderVerified",
        ]
        .iter()
        .map(|key| {
            (
                key.to_string(),
                lease.get(*key).cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
        if !resume_source.is_empty() {
            blocker.insert("resumeSource".into(), json!(resume_source));
        }
        s.state
            .insert("storageBlocker".into(), Value::Object(blocker));
        s.state.insert("worker".into(), json!({}));
        Self::set_observed(
            s,
            if maintenance {
                "maintenance"
            } else {
                "conflict"
            },
            &Self::storage_blocker_message(lease),
        );
        self.save_logged(s);
        maintenance
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct ScratchManager {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
    }

    impl ScratchManager {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-readiness-leases-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            if dir.exists() {
                std::fs::remove_dir_all(&dir).expect("clean prior scratch");
            }
            std::fs::create_dir_all(dir.join("data")).expect("create data dir");
            std::fs::write(dir.join("data/.keep"), "")
                .expect("populate data dir for intree layout");
            std::fs::write(
                dir.join(".env"),
                format!(
                    "TOFU_DATA_LAYOUT=intree\nTOFU_HEARTBEAT_DIR={}\n",
                    dir.join("heartbeat").display()
                ),
            )
            .expect("write .env");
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
    fn heartbeat_stale_age_distinguishes_fresh_stale_booting_future_and_pid_mismatch() {
        let fx = ScratchManager::new("heartbeat");
        let s = fx.mgr.lock();
        let hb_path = datapaths::instance_heartbeat_path(
            &fx.mgr.worker_data_directory(&s),
            &fx.dir.join("heartbeat").to_string_lossy(),
        );
        std::fs::create_dir_all(hb_path.parent().expect("hb parent")).expect("create hb dir");

        // Missing file -> None.
        assert_eq!(fx.mgr.heartbeat_stale_age(&s, 1001), None);

        // Wrong PID -> None.
        let t = now();
        std::fs::write(
            &hb_path,
            json!({"pid": 2002, "ts": t - DEFAULT_WEDGE_STALE - 30.0, "phase": "running"})
                .to_string(),
        )
        .expect("write hb");
        assert_eq!(fx.mgr.heartbeat_stale_age(&s, 1001), None);

        // Future timestamp -> None.
        std::fs::write(
            &hb_path,
            json!({"pid": 1001, "ts": t + 60.0, "phase": "running"}).to_string(),
        )
        .expect("write future hb");
        assert_eq!(fx.mgr.heartbeat_stale_age(&s, 1001), None);

        // Fresh running heartbeat -> None.
        std::fs::write(
            &hb_path,
            json!({"pid": 1001, "ts": t - 5.0, "phase": "running"}).to_string(),
        )
        .expect("write fresh hb");
        assert_eq!(fx.mgr.heartbeat_stale_age(&s, 1001), None);

        // Stale running heartbeat -> Some(age) > DEFAULT_WEDGE_STALE.
        std::fs::write(
            &hb_path,
            json!({"pid": 1001, "ts": t - DEFAULT_WEDGE_STALE - 15.0, "phase": "running"})
                .to_string(),
        )
        .expect("write stale hb");
        let age = fx
            .mgr
            .heartbeat_stale_age(&s, 1001)
            .expect("stale running heartbeat must report age");
        assert!(age > DEFAULT_WEDGE_STALE, "age={age}");

        // Booting phase respects boot_heartbeat_grace_seconds threshold.
        let boot_grace = boot_heartbeat_grace_seconds();
        std::fs::write(
            &hb_path,
            json!({"pid": 1001, "ts": t - boot_grace + 30.0, "phase": "booting"}).to_string(),
        )
        .expect("write fresh booting hb");
        assert_eq!(fx.mgr.heartbeat_stale_age(&s, 1001), None);

        std::fs::write(
            &hb_path,
            json!({"pid": 1001, "ts": t - boot_grace - 15.0, "phase": "booting"}).to_string(),
        )
        .expect("write stale booting hb");
        let boot_age = fx
            .mgr
            .heartbeat_stale_age(&s, 1001)
            .expect("stale booting heartbeat must report age");
        assert!(boot_age > boot_grace, "boot_age={boot_age}");
    }

    #[test]
    fn native_storage_verdict_and_note_unready_worker_compose_degraded_diagnostics() {
        let fx = ScratchManager::new("unready");
        let mut s = fx.mgr.lock();

        // No storage record -> empty verdict, note_unready_worker sets degraded + unreadySince.
        assert_eq!(fx.mgr.native_storage_verdict(), "");
        fx.mgr
            .note_unready_worker(&mut s, 4321, "/api/ready returned 503");
        assert_eq!(s.state.str_of("observed"), "degraded");
        assert_eq!(s.state.str_of("lastError"), "/api/ready returned 503");
        let first_unready = s.state.f64_of("unreadySince");
        assert!(first_unready > 0.0);

        // Failed non-retrying storage record appends explicit restart verdict.
        let storage_record = json!({
            "format": fx.mgr.storage.record_format(),
            "projectPath": fx.mgr.project.to_string_lossy(),
            "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
            "state": "failed",
            "retrying": false,
            "error": "wal corrupt",
        });
        crate::json::write_private_atomic(&fx.mgr.storage.state_path, &storage_record)
            .expect("write failed storage record");
        assert_eq!(
            fx.mgr.native_storage_verdict(),
            "native storage host failed: wal corrupt; explicit restart required"
        );
        fx.mgr
            .note_unready_worker(&mut s, 4321, "/api/ready returned 503");
        assert_eq!(
            s.state.str_of("lastError"),
            "/api/ready returned 503; native storage host failed: wal corrupt; explicit restart required"
        );
        assert_eq!(s.state.f64_of("unreadySince"), first_unready);

        // Retrying storage record produces degraded retry verdict.
        let retrying_record = json!({
            "format": fx.mgr.storage.record_format(),
            "projectPath": fx.mgr.project.to_string_lossy(),
            "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
            "state": "failed",
            "retrying": true,
            "error": "port busy",
        });
        crate::json::write_private_atomic(&fx.mgr.storage.state_path, &retrying_record)
            .expect("write retrying storage record");
        assert!(fx
            .mgr
            .native_storage_verdict()
            .starts_with("native storage host degraded: port busy; it retries"));
    }

    #[test]
    fn storage_gated_unready_worker_reports_blocker_without_degraded_churn() {
        let fx = ScratchManager::new("storage-gated");
        let mut s = fx.mgr.lock();

        fx.mgr.note_storage_gated_worker(
            &mut s,
            4321,
            "application readiness failed: storage authority is starting; lifecycle=starting, storage=starting, HTTP 503",
            "starting",
        );
        assert_eq!(s.state.str_of("observed"), "starting");
        assert_eq!(s.state.str_of("readinessBlocker"), "storage_unavailable");
        assert_eq!(s.state.str_of("storageState"), "starting");
        assert_eq!(s.state.f64_of("unreadySince"), 0.0);
        assert!(s
            .state
            .str_of("lastError")
            .contains("storage authority is starting"));

        // A real non-storage readiness failure clears the blocker and degrades.
        fx.mgr
            .note_unready_worker(&mut s, 4321, "application surface failed: / -> HTTP 500");
        assert_eq!(s.state.str_of("readinessBlocker"), "");
        assert_eq!(s.state.str_of("observed"), "degraded");
        assert_eq!(
            s.state.str_of("lastError"),
            "application surface failed: / -> HTTP 500"
        );
    }

    #[test]
    fn defer_for_storage_lease_transitions_maintenance_and_conflict_and_guards_reaping() {
        let fx = ScratchManager::new("lease-defer");
        let mut s = fx.mgr.lock();
        s.state.insert("worker".into(), json!({"pid": 1234}));

        let maintenance_lease = super::super::obj(json!({
            "held": true,
            "kind": "offline_maintenance",
            "label": "SQLite deep clean",
            "pid": 888,
            "host": "local",
            "startedAt": 100.0,
            "holderVerified": true,
        }));
        assert!(fx.mgr.storage_lease_blocks_worker(&maintenance_lease));
        assert!(fx
            .mgr
            .defer_for_storage_lease(&mut s, &maintenance_lease, "manual-start"));
        assert_eq!(s.state.str_of("observed"), "maintenance");
        assert!(s.state.obj_of("worker").is_empty());
        assert_eq!(s.state["storageBlocker"]["resumeSource"], "manual-start");
        assert_eq!(s.state["storageBlocker"]["kind"], "offline_maintenance");
        assert!(s
            .state
            .str_of("lastError")
            .ends_with("resume automatically after maintenance"));

        let foreign_lease = super::super::obj(json!({
            "held": true,
            "kind": "storage_authority_sql",
            "label": "Storage sidecar",
            "pid": i64::from(std::process::id()),
            "host": procfs::hostname(),
            "startedAt": 100.0,
            "holderVerified": true,
        }));
        assert!(!fx.mgr.defer_for_storage_lease(&mut s, &foreign_lease, ""));
        assert_eq!(s.state.str_of("observed"), "conflict");
        assert!(s
            .state
            .str_of("lastError")
            .ends_with("refusing to start a second storage authority"));

        // Reaping refuses when holder PID does not have a sidecar command line (our own test PID!).
        let returned = fx.mgr.reap_orphaned_storage_authority_sql(
            &fx.mgr.storage_data_dir(&s),
            foreign_lease.clone(),
        );
        assert_eq!(returned, foreign_lease);

        // Unheld lease never blocks the worker.
        assert!(!fx
            .mgr
            .storage_lease_blocks_worker(&super::super::obj(json!({"held": false}))));
    }

    #[test]
    fn worker_resource_budget_snapshot_handles_invalid_and_self_pids() {
        let fx = ScratchManager::new("budget-snap");
        assert_eq!(fx.mgr.worker_resource_budget_snapshot(None), Value::Null);
        assert_eq!(fx.mgr.worker_resource_budget_snapshot(Some(0)), Value::Null);
        assert_eq!(
            fx.mgr.worker_resource_budget_snapshot(Some(999_999_999)),
            Value::Null
        );

        let self_snap = fx
            .mgr
            .worker_resource_budget_snapshot(Some(i64::from(std::process::id())));
        assert_eq!(
            self_snap["currentPolicyVersion"],
            json!(fx.mgr.resource_budget_policy_version)
        );
        assert!(self_snap["automatic"].is_array());
        assert!(self_snap["values"].is_object());
    }

    #[test]
    fn http_probe_certifies_surface_once_per_worker_generation() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let port = listener.local_addr().expect("mock addr").port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_server = Arc::clone(&seen);
        let server = std::thread::spawn(move || {
            // 1st probe (gen 1): 5 requests (/api/ready, /, /api/v4/server-config, /api/v4/model-routing, /api/v4/auth/mode)
            // 2nd probe (gen 1 steady state): 1 request (/api/ready)
            // 3rd probe (gen 2 new start ticks): 5 requests (re-certifies surface!)
            for _ in 0..11 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let first = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                seen_server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(path.clone());
                let body = match path.as_str() {
                    "/api/ready" => r#"{"ok":true,"ready":true,"pid":4242,"state":"ready"}"#,
                    "/" => r#"<script type="module" src="static/vite/assets/main.js"></script>"#,
                    "/api/v4/auth/mode" => r#"{"mode":"open"}"#,
                    _ => r#"{"data":{}}"#,
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let fx = ScratchManager::new("surface-cert-once");
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(port));

        // 1st probe for generation (4242, Some(100)) runs full surface certification.
        let p1 = fx.mgr.http_probe(&mut s, 4242, Some(100), false);
        assert_eq!(p1["ready"], json!(true));
        assert_eq!(s.certified_surface_worker, Some((4242, Some(100))));

        // 2nd probe for the SAME generation skips surface routes (no 401 polling storm).
        let p2 = fx.mgr.http_probe(&mut s, 4242, Some(100), false);
        assert_eq!(p2["ready"], json!(true));
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).len(),
            6,
            "second steady-state tick must issue only /api/ready"
        );

        // 3rd probe for a NEW generation (start_ticks=200) re-certifies the surface once.
        let p3 = fx.mgr.http_probe(&mut s, 4242, Some(200), false);
        assert_eq!(p3["ready"], json!(true));
        assert_eq!(s.certified_surface_worker, Some((4242, Some(200))));
        server.join().expect("mock worker thread");

        let paths = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(paths.len(), 11, "observed paths: {paths:?}");
        assert_eq!(
            paths
                .iter()
                .filter(|p| p.as_str() == "/api/v4/server-config")
                .count(),
            2
        );
        assert_eq!(
            paths
                .iter()
                .filter(|p| p.as_str() == "/api/v4/model-routing")
                .count(),
            2
        );
    }
}
