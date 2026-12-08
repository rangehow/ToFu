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

    pub(super) fn http_probe(&self, s: &Inner, pid: i64) -> Object {
        let mode =
            std::fs::read_to_string(self.data_dir.join(".last_serve_mode")).unwrap_or_default();
        let preferred = if mode.trim() == "https" {
            "https"
        } else {
            "http"
        };
        probe::probe_application_readiness(self.port(s), Some(pid), preferred, 2.0)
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
        if s.state.f64_of("unreadySince") == 0.0 {
            s.state.insert("unreadySince".into(), json!(now()));
        }
        if s.state.str_of("lastError") != error {
            mlog!(Error, "worker pid={pid} is live but not ready: {error}");
        }
        Self::set_observed(s, "degraded", &error);
    }

    pub(super) fn worker_resource_budget_snapshot(&self, pid: Option<i64>) -> Value {
        let Some(pid) = pid.filter(|pid| *pid > 0) else {
            return Value::Null;
        };
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/environ")) else {
            return Value::Null;
        };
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

    // ── storage lease ──────────────────────────────────────────────────

    pub(super) fn active_storage_lease(&self, s: &Inner) -> Object {
        lockstatus::read_storage_lease_status(&self.storage_data_dir(s))
    }

    pub(super) fn storage_lease_blocks_worker(&self, lease: &Object) -> bool {
        lease.truthy("held") && !self.storage.owns_lease(lease)
    }

    /// Let a just-stopped worker's child sidecar release its OS lease.
    pub(super) fn wait_for_stopped_sidecar_release(&self, s: &Inner) -> Object {
        let started = Instant::now();
        let deadline = Deadline::after(DEFAULT_SIDECAR_LEASE_RELEASE_WAIT);
        loop {
            let lease = self.active_storage_lease(s);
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
                return self.reap_orphaned_storage_authority_sql(s, lease);
            }
            sleep(DEFAULT_STORAGE_LEASE_POLL_INTERVAL.min(deadline.remaining()));
        }
    }

    pub(super) fn reap_orphaned_storage_authority_sql(&self, s: &Inner, lease: Object) -> Object {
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
        mlog!(
            Warning,
            "reaping orphaned storage sidecar pid={pid} that survived its worker"
        );
        for (signal, wait, name) in [
            (libc::SIGTERM, DEFAULT_ORPHAN_SIDECAR_REAP_WAIT, "SIGTERM"),
            (libc::SIGKILL, 3.0, "SIGKILL"),
        ] {
            if unsafe { libc::kill(pid as i32, signal) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return self.active_storage_lease(s);
                }
                mlog!(
                    Warning,
                    "orphaned storage sidecar pid={pid} {name} failed: {error}"
                );
                return lease;
            }
            let deadline = Deadline::after(wait);
            while !deadline.expired() {
                let current = self.active_storage_lease(s);
                if !current.truthy("held") {
                    mlog!(
                        Info,
                        "orphaned storage sidecar pid={pid} released its lease after {name}"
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
