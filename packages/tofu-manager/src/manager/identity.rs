//! Worker process identity verification, port conflict detection and adoption.

use super::{
    env_from_value, env_value, obj, value_text, Inner, LifecycleManager, DEFAULT_BOOT_GRACE,
};
use crate::envpolicy::{self, Env};
use crate::json::{Object, ObjectExt};
use crate::lockstatus::{self, port_accepts};
use crate::mlog;
use crate::procfs::{self, hostname};
use crate::timing::now;
use serde_json::{json, Value};
use std::path::Path;

impl LifecycleManager {
    // ── worker identity ────────────────────────────────────────────────

    pub(super) fn launcher_is_alive(s: &Inner) -> bool {
        let worker = Self::worker(s);
        let Some(pid) = worker.i64_of("pid") else {
            return false;
        };
        let host = worker.str_of("host");
        if (!host.is_empty() && host != hostname()) || !lockstatus::pid_is_server(pid) {
            return false;
        }
        match (worker.i64_of("processStartTime"), procfs::start_ticks(pid)) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => true,
        }
    }

    pub(super) fn worker_within_boot_grace(s: &Inner) -> bool {
        let spawned = Self::worker(s).f64_of("spawnedAt");
        spawned == 0.0 || now() - spawned <= DEFAULT_BOOT_GRACE
    }

    pub(super) fn identity_error(&self, s: &Inner, status: &Object) -> Option<String> {
        let pid = status.i64_of("pid")?;
        if !status.truthy("running") {
            return None;
        }
        if status.get("sameHost") == Some(&json!(false)) {
            return Some(format!(
                "lock belongs to host {}",
                value_text(status.get("host").unwrap_or(&Value::Null))
            ));
        }
        let Some(cmdline) = status.get("cmdline").and_then(Value::as_str) else {
            return Some(format!("cannot verify cmdline for pid {pid}"));
        };
        if !lockstatus::is_server_command(cmdline) {
            return Some(format!(
                "pid {pid} is not the serving entrypoint (tofu-server or legacy server.py)"
            ));
        }
        if status.get("projectMatches") == Some(&json!(false)) {
            return Some(format!(
                "pid {pid} cwd is {}, not this project",
                value_text(status.get("processCwd").unwrap_or(&Value::Null))
            ));
        }
        let worker_environment: Env = envpolicy::identity_environment_keys()
            .into_iter()
            .filter_map(|key| procfs::env_value(pid, key).map(|value| (key.to_owned(), value)))
            .collect();
        let environment_error =
            envpolicy::production_environment_error(&self.project, &worker_environment);
        if !environment_error.is_empty() {
            return Some(format!(
                "pid {pid} has unsafe environment: {environment_error}"
            ));
        }
        let external = status.str_of("externalOwner");
        if !external.is_empty() && external != "supervisor" {
            return Some(format!(
                "pid {pid} is owned by {external}, not tofu-manager"
            ));
        }
        let remembered = Self::worker(s);
        if remembered.i64_of("pid") == Some(pid) {
            if let (Some(expected), Some(actual)) = (
                remembered.i64_of("processStartTime"),
                status.i64_of("processStartTime"),
            ) {
                if expected != actual {
                    return Some(format!("pid {pid} was reused (process start time changed)"));
                }
            }
        }
        None
    }

    pub(super) fn port_conflict(&self, s: &Inner, status: &Object) -> (bool, Vec<i64>) {
        let port = self.port(s);
        let expected_pid = if status.truthy("running") {
            status.i64_of("pid")
        } else {
            Self::worker(s).i64_of("pid")
        }
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|&pid| pid > 0);
        let pids = lockstatus::listener_pids_hinted(port, expected_pid);
        let mut worker_pid = if status.truthy("running") {
            status.i64_of("pid")
        } else {
            None
        };
        if worker_pid.is_none() && pids.len() == 1 {
            let remembered = Self::worker(s);
            let candidate = pids[0];
            if remembered.i64_of("pid") == Some(candidate)
                && remembered.i64_of("processStartTime").is_some()
                && remembered.i64_of("processStartTime") == procfs::start_ticks(candidate)
                && procfs::cwd(candidate).as_deref() == Some(&*self.project.to_string_lossy())
                && procfs::cmdline(candidate)
                    .map(|cmdline| lockstatus::is_server_command(&cmdline))
                    .unwrap_or(false)
                && procfs::env_value(candidate, "TOFU_MANAGED_BY").as_deref() == Some("supervisor")
            {
                worker_pid = Some(candidate);
            }
        }
        let foreign: Vec<i64> = pids
            .iter()
            .copied()
            .filter(|pid| Some(*pid) != worker_pid)
            .collect();
        let unknown_listener = worker_pid.is_none() && pids.is_empty() && port_accepts(port);
        let owners = if worker_pid.is_some() {
            foreign.clone()
        } else {
            pids.clone()
        };
        (
            !foreign.is_empty() || (!pids.is_empty() && worker_pid.is_none()) || unknown_listener,
            owners,
        )
    }

    pub(super) fn remembered_worker_status(&self, s: &Inner) -> Option<Object> {
        let worker = Self::worker(s);
        let pid = worker.i64_of("pid")?;
        let host = if worker.str_of("host").is_empty() {
            hostname()
        } else {
            worker.str_of("host").to_owned()
        };
        if host != hostname() || !procfs::pid_is_alive(pid) {
            return None;
        }
        let cwd = procfs::cwd(pid);
        Some(obj(json!({
            "projectPath": self.project.to_string_lossy(), "running": true, "pid": pid, "host": host,
            "sameHost": true, "lockPresent": false, "stale": false,
            "processStartTime": procfs::start_ticks(pid), "processStartedAt": procfs::start_epoch(pid),
            "processCwd": cwd, "projectMatches": cwd.as_ref().map(|cwd| Path::new(cwd) == self.project),
            "cmdline": procfs::cmdline(pid), "externalOwner": procfs::env_value(pid, "TOFU_MANAGED_BY"),
        })))
    }

    pub(super) fn remember_worker(s: &mut Inner, status: &Object, source: &str) {
        let Some(pid) = status.i64_of("pid").filter(|pid| *pid != 0) else {
            return;
        };
        let spawned = Self::worker(s).f64_of("spawnedAt");
        let host = if status.str_of("host").is_empty() {
            hostname()
        } else {
            status.str_of("host").to_owned()
        };
        s.state.insert(
            "worker".into(),
            json!({
                "pid": pid, "host": host,
                "processStartTime": status.get("processStartTime"), "processCwd": status.get("processCwd"),
                "spawnedAt": if spawned > 0.0 { spawned } else { now() },
            }),
        );
        if !source.is_empty() {
            s.state.insert("launchSource".into(), json!(source));
        }
    }

    pub(super) fn live_worker_port(status: &Object) -> (Option<u16>, String) {
        if let Some(cmdline) = status
            .get("cmdline")
            .and_then(Value::as_str)
            .filter(|c| !c.trim().is_empty())
        {
            let args: Vec<String> = cmdline.split_whitespace().map(str::to_owned).collect();
            if let Some(port) = envpolicy::explicit_server_port(&args) {
                return (Some(port), "argv".into());
            }
        }
        if let Some(pid) = status.i64_of("pid") {
            for name in ["_TOFU_RUNTIME_PORT", "PORT"] {
                if let Some(port) =
                    procfs::env_value(pid, name).and_then(|value| envpolicy::valid_port(&value))
                {
                    return (Some(port), format!("env:{name}"));
                }
            }
        }
        (None, String::new())
    }

    /// Adopt the endpoint declared by an already identity-checked worker.
    pub(super) fn reconcile_live_worker_port(&self, s: &mut Inner, status: &Object) -> bool {
        let (observed, source) = Self::live_worker_port(status);
        let Some(observed) = observed else {
            return false;
        };
        let previous = self.port(s);
        if observed == previous {
            return false;
        }
        s.state.insert("port".into(), json!(observed));
        let mut server_env = Self::server_env(s);
        server_env.insert("PORT".into(), observed.to_string());
        s.state.insert("serverEnv".into(), env_value(&server_env));
        let mut overrides = env_from_value(s.state.get("serverEnvOverrides"));
        overrides.insert("PORT".into(), observed.to_string());
        s.state
            .insert("serverEnvOverrides".into(), env_value(&overrides));
        let mut args: Vec<String> = s
            .state
            .get("serverArgs")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(value_text).collect())
            .unwrap_or_default();
        for index in 0..args.len() {
            if args[index] == "--port" && index + 1 < args.len() {
                args[index + 1] = observed.to_string();
                break;
            }
            if args[index].starts_with("--port=") {
                args[index] = format!("--port={observed}");
                break;
            }
        }
        s.state.insert("serverArgs".into(), json!(args));
        s.state.insert("lastPortReconciledAt".into(), json!(now()));
        s.state
            .insert("lastPortReconciledFrom".into(), json!(previous));
        s.state
            .insert("lastPortReconciledSource".into(), json!(source));
        mlog!(
            Warning,
            "reconciled live worker port pid={} persisted={previous} observed={observed} source={source}",
            value_text(status.get("pid").unwrap_or(&Value::Null))
        );
        true
    }

    pub(super) fn adopt_existing(&self) {
        let mut s = self.lock();
        let status = self.lock_status(&s);
        if !status.truthy("running") {
            return;
        }
        if let Some(error) = self.identity_error(&s, &status) {
            Self::set_observed(&mut s, "conflict", &error);
            self.save_logged(&mut s);
            return;
        }
        self.reconcile_live_worker_port(&mut s, &status);
        if !(s.had_state && s.state.str_of("desired") == "stopped") {
            s.state.insert("desired".into(), json!("running"));
        }
        let target = if s.state.str_of("desired") == "stopped" {
            "stopping"
        } else if port_accepts(self.port(&s)) {
            "running"
        } else {
            "starting"
        };
        Self::set_observed(&mut s, target, "");
        let source = if s.state.str_of("launchSource").is_empty() {
            "adopted".to_owned()
        } else {
            s.state.str_of("launchSource").to_owned()
        };
        Self::remember_worker(&mut s, &status, &source);
        self.disable_legacy_guard();
        self.save_logged(&mut s);
    }

    pub(super) fn foreign_owner(s: &Inner, status: &Object) -> String {
        let here = hostname();
        let worker = Self::worker(s);
        let host = worker.str_of("host");
        if worker.truthy("pid") && !host.is_empty() && host != here {
            let pid = value_text(&worker["pid"]);
            return format!(
                "worker pid {pid} runs on host {host}; this Supervisor on {here} cannot observe it, so it neither records its exit nor starts another worker (start explicitly here only after {host} stopped serving this checkout)"
            );
        }
        if status.get("sameHost") == Some(&json!(false)) {
            return format!(
                "instance lock is held by pid {} on host {}; this Supervisor on {here} cannot observe it and starts no worker beside it",
                value_text(status.get("pid").unwrap_or(&Value::Null)),
                value_text(status.get("host").unwrap_or(&Value::Null))
            );
        }
        String::new()
    }
}
