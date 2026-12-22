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
        if (!host.is_empty() && !procfs::same_host(host, &hostname()))
            || !lockstatus::pid_is_server(pid)
        {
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
        self.port_conflict_with_listener_scan(s, status, lockstatus::listener_pids_hinted)
    }

    fn port_conflict_with_listener_scan(
        &self,
        s: &Inner,
        status: &Object,
        mut listener_pids: impl FnMut(u16, Option<u32>) -> Vec<i64>,
    ) -> (bool, Vec<i64>) {
        let port = self.port(s);
        let expected_pid = if status.truthy("running") {
            status.i64_of("pid")
        } else {
            Self::worker(s).i64_of("pid")
        }
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|&pid| pid > 0);
        let mut pids = listener_pids(port, expected_pid);
        let mut worker_pid = if status.truthy("running") {
            status.i64_of("pid")
        } else {
            None
        };
        let unknown_listener = if worker_pid.is_none() && pids.is_empty() && port_accepts(port) {
            // A worker can bind between an empty ownership scan and the TCP
            // probe. Attribute the now-observed listener before reporting a conflict.
            pids = listener_pids(port, expected_pid);
            pids.is_empty()
        } else {
            false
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
        pids.retain(|pid| Some(*pid) != worker_pid);
        (unknown_listener || !pids.is_empty(), pids)
    }

    pub(super) fn remembered_worker_status(&self, s: &Inner) -> Option<Object> {
        let worker = Self::worker(s);
        let pid = worker.i64_of("pid")?;
        let host = if worker.str_of("host").is_empty() {
            hostname()
        } else {
            worker.str_of("host").to_owned()
        };
        if !procfs::same_host(&host, &hostname()) || !procfs::pid_is_alive(pid) {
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
        let previous = Self::worker(s);
        let spawned = previous.f64_of("spawnedAt");
        let same_worker = previous.i64_of("pid") == Some(pid)
            && previous
                .i64_of("processStartTime")
                .zip(status.i64_of("processStartTime"))
                .is_none_or(|(before, after)| before == after);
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
                "dataDirectory": previous.get("dataDirectory").filter(|_| same_worker),
                "storageSelectionSha256": previous.get("storageSelectionSha256").filter(|_| same_worker),
                "localStorageLease": previous.get("localStorageLease").filter(|_| same_worker),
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
            if let Some(&port) = lockstatus::listening_ports_for_pid(pid).first() {
                return (Some(port), "tcp_table".into());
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
        if let Some((index, mut address)) = envpolicy::native_listener(&args) {
            address.set_port(observed);
            args[index] = address.to_string();
        } else if let Some((index, _)) = envpolicy::legacy_port(&args) {
            if args[index] == "--port" {
                args[index + 1] = observed.to_string();
            } else {
                args[index] = format!("--port={observed}");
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
        if worker.truthy("pid") && !host.is_empty() && !procfs::same_host(host, &here) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct ScratchManager {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
    }

    impl ScratchManager {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-identity-{label}-{}-{:?}",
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
    fn identity_error_checks_host_cmdline_cwd_owner_and_pid_reuse() {
        let fx = ScratchManager::new("checks");
        let mut s = fx.mgr.lock();
        let pid = 999_999_999i64;

        // Stopped status produces no identity error.
        assert_eq!(
            fx.mgr
                .identity_error(&s, &obj(json!({"running": false, "pid": pid}))),
            None
        );

        // Remote host lock rejected.
        let err = fx
            .mgr
            .identity_error(
                &s,
                &obj(json!({"running": true, "pid": pid, "sameHost": false, "host": "node-b"})),
            )
            .expect("remote host must fail");
        assert_eq!(err, "lock belongs to host node-b");

        // Missing cmdline rejected.
        let err = fx
            .mgr
            .identity_error(
                &s,
                &obj(json!({"running": true, "pid": pid, "sameHost": true})),
            )
            .expect("missing cmdline must fail");
        assert_eq!(err, format!("cannot verify cmdline for pid {pid}"));

        // Non-server cmdline rejected.
        let err = fx
            .mgr
            .identity_error(
                &s,
                &obj(json!({"running": true, "pid": pid, "sameHost": true, "cmdline": "sleep 60"})),
            )
            .expect("non-server cmdline must fail");
        assert!(err.contains("is not the serving entrypoint"), "{err}");

        // Wrong working directory rejected.
        let err = fx
            .mgr
            .identity_error(
                &s,
                &obj(json!({
                    "running": true, "pid": pid, "sameHost": true,
                    "cmdline": "tofu-server serve", "projectMatches": false, "processCwd": "/other"
                })),
            )
            .expect("wrong cwd must fail");
        assert_eq!(err, format!("pid {pid} cwd is /other, not this project"));

        // Foreign external owner rejected.
        let err = fx
            .mgr
            .identity_error(
                &s,
                &obj(json!({
                    "running": true, "pid": pid, "sameHost": true,
                    "cmdline": "tofu-server serve", "projectMatches": true, "externalOwner": "systemd"
                })),
            )
            .expect("foreign owner must fail");
        assert_eq!(
            err,
            format!("pid {pid} is owned by systemd, not tofu-manager")
        );

        // PID reuse (start ticks changed) rejected.
        s.state.insert(
            "worker".into(),
            json!({"pid": pid, "processStartTime": 12345}),
        );
        let err = fx
            .mgr
            .identity_error(
                &s,
                &obj(json!({
                    "running": true, "pid": pid, "sameHost": true,
                    "cmdline": "tofu-server serve", "projectMatches": true,
                    "externalOwner": "supervisor", "processStartTime": 67890
                })),
            )
            .expect("pid reuse must fail");
        assert_eq!(
            err,
            format!("pid {pid} was reused (process start time changed)")
        );

        // Valid supervisor-owned tofu-server with matching start time accepted.
        assert_eq!(
            fx.mgr.identity_error(
                &s,
                &obj(json!({
                    "running": true, "pid": pid, "sameHost": true,
                    "cmdline": "tofu-server serve", "projectMatches": true,
                    "externalOwner": "supervisor", "processStartTime": 12345
                })),
            ),
            None
        );
    }

    #[test]
    fn managed_port_matches_the_worker_listener_before_and_after_adoption() {
        let env = Env::from([("PORT".into(), "15000".into())]);
        for args in [
            vec!["--port=18442".into()],
            vec!["--port".into(), "17000".into(), "--port=18442".into()],
            vec!["--port=17000".into(), "--port".into(), "18442".into()],
            vec!["--listen".into(), "127.0.0.1:18442".into()],
            vec![
                "--listen".into(),
                "127.0.0.1:17000".into(),
                "--listen".into(),
                "[::1]:18442".into(),
                "--port=15000".into(),
            ],
        ] {
            let port = envpolicy::server_port(&args, &env);
            let argv = crate::server_binary::worker_argv(&env, port, &args).unwrap();
            let status = obj(json!({"cmdline": format!("tofu-server {}", argv.join(" "))}));
            let listener_port = argv[2].parse::<std::net::SocketAddr>().unwrap().port();
            assert_eq!(listener_port, 18442);
            assert_eq!(port, listener_port, "{args:?}");
            assert_eq!(
                LifecycleManager::live_worker_port(&status),
                (Some(listener_port), "argv".into()),
                "{status:?}"
            );
        }
    }

    #[test]
    fn adopted_port_updates_the_effective_legacy_argument() {
        let fx = ScratchManager::new("legacy-port");
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(15000));
        s.state.insert(
            "serverArgs".into(),
            json!(["--port=17000", "--port", "15000"]),
        );
        let status = obj(json!({"cmdline": "tofu-server serve --listen 127.0.0.1:18442"}));
        assert!(fx.mgr.reconcile_live_worker_port(&mut s, &status));
        fx.mgr.refresh_port(&mut s);
        assert_eq!(fx.mgr.port(&s), 18442);
        assert_eq!(
            s.state["serverArgs"],
            json!(["--port=17000", "--port", "18442"])
        );
    }

    #[test]
    fn adopted_native_port_survives_restart_without_changing_the_configured_host() {
        let fx = ScratchManager::new("native-port");
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(15000));
        s.state
            .insert("serverArgs".into(), json!(["--listen", "[::]:15000"]));
        let status = obj(json!({"cmdline": "tofu-server serve --listen [::1]:18442"}));
        assert!(fx.mgr.reconcile_live_worker_port(&mut s, &status));
        fx.mgr.refresh_port(&mut s);
        assert_eq!(fx.mgr.port(&s), 18442);
        assert_eq!(s.state["serverArgs"], json!(["--listen", "[::]:18442"]));
        assert_eq!(s.state["serverEnvOverrides"]["PORT"], "18442");
    }

    #[test]
    fn live_worker_port_reconciliation_updates_state_env_overrides_and_server_args() {
        let fx = ScratchManager::new("port-reconcile");
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(15000));
        s.state
            .insert("serverArgs".into(), json!(["--port", "15000", "--no-tls"]));

        let status = obj(json!({
            "pid": 999_999_999,
            "cmdline": "tofu-server serve --port 18442"
        }));
        assert_eq!(
            LifecycleManager::live_worker_port(&status),
            (Some(18442), "argv".into())
        );
        assert!(fx.mgr.reconcile_live_worker_port(&mut s, &status));
        assert_eq!(fx.mgr.port(&s), 18442);
        assert_eq!(s.state["serverEnv"]["PORT"], json!("18442"));
        assert_eq!(s.state["serverEnvOverrides"]["PORT"], json!("18442"));
        assert_eq!(
            s.state["serverArgs"],
            json!(["--port", "18442", "--no-tls"])
        );
        assert_eq!(s.state["lastPortReconciledFrom"], json!(15000));
        assert_eq!(s.state["lastPortReconciledSource"], json!("argv"));

        // Second identical call is a no-op.
        assert!(!fx.mgr.reconcile_live_worker_port(&mut s, &status));

        // `--port=N` style is also rewritten cleanly.
        s.state.insert("serverArgs".into(), json!(["--port=18442"]));
        let status_eq = obj(json!({
            "pid": 999_999_999,
            "cmdline": "tofu-server serve --port=18443"
        }));
        assert!(fx.mgr.reconcile_live_worker_port(&mut s, &status_eq));
        assert_eq!(s.state["serverArgs"], json!(["--port=18443"]));
    }

    #[test]
    fn port_conflict_distinguishes_free_port_foreign_listener_and_own_worker() {
        let fx = ScratchManager::new("port-conflict");
        let mut s = fx.mgr.lock();

        // Bind a real ephemeral loopback socket owned by this test process.
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let bound_port = listener.local_addr().expect("local addr").port();
        let my_pid = i64::from(std::process::id());
        s.state.insert("port".into(), json!(bound_port));

        // With no running worker, this listener is a foreign conflict naming our PID.
        let (conflict, owners) = fx.mgr.port_conflict(&s, &obj(json!({"running": false})));
        assert!(conflict, "occupied port must report conflict");
        assert!(
            owners.contains(&my_pid),
            "expected our pid {my_pid} in {owners:?}"
        );

        // When status identifies a different worker PID, our listener is still a foreign conflict.
        let (conflict_other, owners_other) = fx
            .mgr
            .port_conflict(&s, &obj(json!({"running": true, "pid": 999_999_999})));
        assert!(conflict_other);
        assert!(
            owners_other.contains(&my_pid),
            "expected our pid {my_pid} in {owners_other:?}"
        );

        // When status identifies our PID as the running worker, our own PID is excluded from
        // foreign owners (port_conflict filters worker_pid out of the listener set).
        let (conflict_self, owners_self) = fx
            .mgr
            .port_conflict(&s, &obj(json!({"running": true, "pid": my_pid})));
        assert!(
            !owners_self.contains(&my_pid),
            "own worker pid must be excluded from foreign owners: {owners_self:?}"
        );
        assert_eq!(conflict_self, !owners_self.is_empty());

        // After releasing the listener, our PID is no longer reported as owning the port.
        drop(listener);
        let (conflict_after, owners_after) =
            fx.mgr.port_conflict(&s, &obj(json!({"running": false})));
        assert!(
            !owners_after.contains(&my_pid),
            "released listener must no longer report our pid: {owners_after:?}"
        );
        assert_eq!(conflict_after, !owners_after.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn port_conflict_attributes_a_listener_seen_only_after_the_first_scan() {
        let fx = ScratchManager::new("late-listener");
        let mut s = fx.mgr.lock();
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        s.state.insert("port".into(), json!(port));
        let status = obj(json!({"running": false}));

        // Model a bind after the initial ownership snapshot. The real TCP probe
        // can already connect, and the next snapshot can identify the listener.
        let mut scans = 0;
        let (conflict, owners) =
            fx.mgr
                .port_conflict_with_listener_scan(&s, &status, |port, hint| {
                    scans += 1;
                    if scans == 1 {
                        Vec::new()
                    } else {
                        lockstatus::listener_pids_hinted(port, hint)
                    }
                });
        assert!(conflict);
        assert!(
            owners.contains(&i64::from(std::process::id())),
            "{owners:?}"
        );
        assert_eq!(scans, 2);

        let unresolved = fx
            .mgr
            .port_conflict_with_listener_scan(&s, &status, |_, _| Vec::new());
        assert_eq!(unresolved, (true, Vec::new()));
    }

    #[test]
    fn foreign_owner_boot_grace_and_remember_worker_preserve_invariants() {
        let fx = ScratchManager::new("foreign-and-remember");
        let mut s = fx.mgr.lock();

        // Remote worker in state reports foreign owner.
        s.state.insert(
            "worker".into(),
            json!({"pid": 123, "host": "other-box.invalid"}),
        );
        let msg = LifecycleManager::foreign_owner(&s, &obj(json!({})));
        assert!(msg.contains("other-box.invalid"), "{msg}");
        assert!(msg.contains("123"), "{msg}");

        // Remote lock status reports foreign owner even when worker state is empty.
        s.state.insert("worker".into(), json!({}));
        let msg2 = LifecycleManager::foreign_owner(
            &s,
            &obj(json!({"sameHost": false, "pid": 456, "host": "peer-box.invalid"})),
        );
        assert!(msg2.contains("peer-box.invalid"), "{msg2}");
        assert!(msg2.contains("456"), "{msg2}");

        // Local host -> no foreign owner.
        assert_eq!(
            LifecycleManager::foreign_owner(&s, &obj(json!({"sameHost": true}))),
            ""
        );

        // remember_worker initializes spawnedAt once and preserves it across updates.
        LifecycleManager::remember_worker(
            &mut s,
            &obj(json!({"pid": 9001, "processStartTime": 55, "processCwd": "/p"})),
            "manual-start",
        );
        let first_spawned = s.state.obj_of("worker").f64_of("spawnedAt");
        assert!(first_spawned > 0.0);
        assert_eq!(s.state.str_of("launchSource"), "manual-start");
        let data_dir = fx.dir.join("worker/data");
        s.state["worker"]["dataDirectory"] = json!(data_dir);
        LifecycleManager::remember_worker(
            &mut s,
            &obj(json!({"pid": 9001, "processStartTime": 55, "processCwd": "/p"})),
            "",
        );
        assert_eq!(s.state.obj_of("worker").f64_of("spawnedAt"), first_spawned);
        assert_eq!(s.state.str_of("launchSource"), "manual-start");
        assert_eq!(s.state["worker"]["dataDirectory"], json!(data_dir));
        // A different process with the same numeric PID cannot inherit the path.
        LifecycleManager::remember_worker(
            &mut s,
            &obj(json!({"pid": 9001, "processStartTime": 56, "processCwd": "/p"})),
            "",
        );
        assert!(s.state["worker"]["dataDirectory"].is_null());

        // Boot grace boundaries.
        assert!(LifecycleManager::worker_within_boot_grace(&s));
        s.state.insert(
            "worker".into(),
            json!({"pid": 9001, "spawnedAt": now() - DEFAULT_BOOT_GRACE - 5.0}),
        );
        assert!(!LifecycleManager::worker_within_boot_grace(&s));
        assert!(!LifecycleManager::launcher_is_alive(&s));
    }
}
