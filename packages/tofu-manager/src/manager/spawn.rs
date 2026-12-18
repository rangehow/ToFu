//! Serving worker generation spawn.

use super::{merge, obj, value_text, Inner, LifecycleManager, Prepared, SpawnError};
use crate::envpolicy;
use crate::json::{Object, ObjectExt};
use crate::mlog;
use crate::preparation::{self, Parts};
use crate::procfs::{self, hostname};
use crate::resource_policy::Composition;
use crate::server_binary;
use crate::timing::now;
use serde_json::{json, Value};

fn retain_prepared_storage_plan(plan: &Value) -> bool {
    if plan.get("deploymentBinary").is_some() {
        return true;
    }
    plan.get("backend")
        .and_then(Value::as_str)
        .unwrap_or("tofudb")
        == "tofudb"
        && plan
            .get("binary")
            .and_then(Value::as_str)
            .is_some_and(|binary| !binary.is_empty())
        && plan
            .get("binarySha256")
            .and_then(Value::as_str)
            .is_some_and(crate::certification::is_sha256)
}

impl LifecycleManager {
    // ── spawn ──────────────────────────────────────────────────────────

    /// Both lease checks can defer a replacement. Preserve a prepared plan
    /// when one exists so retry does not resolve mutable build outputs again.
    pub(super) fn remember_blocked_replacement(
        s: &mut Inner,
        source: &str,
        lease: &Object,
        prepared: Option<Prepared>,
        reset_failed: bool,
    ) {
        let retry = merge(
            s.state.obj_of("replacementRetry"),
            obj(
                json!({"source": source, "resetFailed": reset_failed, "failedAt": now(),
                       "error": format!("storage authority lease is still held by pid {}", value_text(lease.get("pid").unwrap_or(&Value::Null)))}),
            ),
        );
        s.state
            .insert("replacementRetry".into(), Value::Object(retry));
        if prepared.is_some() {
            s.replacement_inputs = prepared;
        }
    }

    pub(super) fn spawn(
        &self,
        s: &mut Inner,
        source: &str,
        prepared: Option<Prepared>,
        reset_failed_storage: bool,
        prepare_engine: bool,
    ) -> Object {
        self.spawn_with_composition(
            s,
            source,
            prepared,
            reset_failed_storage,
            prepare_engine,
            None,
        )
    }

    pub(super) fn spawn_with_composition(
        &self,
        s: &mut Inner,
        source: &str,
        prepared: Option<Prepared>,
        reset_failed_storage: bool,
        prepare_engine: bool,
        launch: Option<(Composition, Vec<String>)>,
    ) -> Object {
        s.state.insert("pendingRecoverySource".into(), json!(""));
        s.state.insert("pendingWorkerExitIntent".into(), json!({}));
        let mut prepared = prepared;
        let mut reset_failed_storage = reset_failed_storage;
        let retry = s.state.obj_of("replacementRetry");
        if !retry.is_empty() && prepared.is_none() {
            reset_failed_storage = reset_failed_storage || retry.truthy("resetFailed");
            prepared = s.replacement_inputs.clone();
        }
        let port = self.port(s);
        let (mut env, execution_enabled, argv) = if let Some(prepared) = &prepared {
            (prepared.environment.clone(), false, None)
        } else {
            let launch = launch.map_or_else(
                || {
                    self.composition(&Self::server_env_for_recovery(s), port)
                        .map(|composition| (composition, None))
                },
                |(composition, argv)| Ok((composition, Some(argv))),
            );
            match launch {
                Ok((composition, argv)) => {
                    (composition.environment, composition.execution_enabled, argv)
                }
                Err(error) => {
                    return self.replacement_failed(
                        s,
                        source,
                        &format!("launch environment could not be composed: {error}"),
                        None,
                        reset_failed_storage,
                    );
                }
            }
        };
        let environment_error = envpolicy::production_environment_error(&self.project, &env);
        if !environment_error.is_empty() {
            s.state.insert("desired".into(), json!("stopped"));
            s.state.insert(
                "environmentQuarantine".into(),
                json!({"detectedAt": now(), "reason": environment_error, "discardedKeys": []}),
            );
            Self::set_observed(s, "stopped", &environment_error);
            self.save_logged(s);
            mlog!(Error, "{environment_error}; worker spawn was blocked");
            return obj(json!({"ok": false, "message": environment_error}));
        }
        let data_dir = crate::resource_policy::persistent_data_path(&self.project, &env);
        Self::remember_replacement_data_directory(s, &data_dir);
        let storage_selection = match self
            .verify_recovery_storage_selection(&mut env, Self::storage_selection_for_recovery(s))
        {
            Ok(selection) => selection,
            Err(error) => return self.refuse_recovery_storage_selection(s, source, &error),
        };
        Self::remember_replacement_storage_selection(
            s,
            &storage_selection.fingerprint,
            Some(storage_selection.local_lease),
        );
        if prepared.is_none() && storage_selection.local_lease {
            if let Err(error) = self.storage.check_cold_storage_authority(&env, &data_dir) {
                return self.refuse_recovery_storage_selection(s, source, &error);
            }
        }
        // Automatic recovery and prepared replacements can also reach spawn
        // without an admitted cold-start command. Validate before resident work.
        let argv = match argv.map_or_else(
            || server_binary::worker_argv(&env, port, &Self::server_args(s)),
            Ok,
        ) {
            Ok(argv) => argv,
            Err(error) => {
                return self.replacement_failed(s, source, &error, prepared, reset_failed_storage)
            }
        };
        let _ = std::fs::create_dir_all(&self.logs_dir);
        self.maintain_process_logs(s, true);
        let _ = std::fs::create_dir_all(&self.data_dir);
        self.disable_legacy_guard();
        let mut runtime = prepared
            .as_ref()
            .and_then(|prepared| prepared.runtime.clone());
        if prepared.is_none() {
            match crate::runtime_binaries::prepare(&self.project, &self.source_root, &env) {
                Ok(selected) => {
                    env = selected.apply(&env);
                    runtime = Some(selected);
                }
                Err(error) => {
                    let message =
                        format!("worker spawn refused during runtime preparation: {error}");
                    Self::set_observed(s, "crashloop", &message);
                    self.save_logged(s);
                    mlog!(Error, "{message}");
                    return obj(json!({"ok": false, "message": message}));
                }
            }
        }
        let had_storage_retention = prepared.is_none() && s.state.truthy("storageRetention");
        let retain_storage = had_storage_retention && self.storage_retention_active(s, &env);
        let mut engine_preflight = None;
        if prepared.is_none() {
            // Explicit replacements and invalidated retention both need storage
            // admission before rediscovering the engine.
            let parts = if !retain_storage
                && (prepare_engine || retry.truthy("resetFailed") || had_storage_retention)
            {
                Parts::All
            } else {
                Parts::Frontend
            };
            let preflight = preparation::run_frontend_preflight(
                &self.project,
                &self.source_root,
                &mut env,
                &format!("manager {source}"),
                parts,
                None,
            );
            if !preflight.ready {
                let message = format!(
                    "worker spawn refused during artifact preparation: {}",
                    preflight.error
                );
                Self::set_observed(s, "crashloop", &message);
                self.save_logged(s);
                mlog!(Error, "{message}");
                return obj(json!({"ok": false, "message": message}));
            }
            if parts == Parts::All {
                engine_preflight = Some(preflight);
            }
        }
        let retry_inputs = prepared.clone();
        let prepared = match prepared {
            Some(mut prepared) => {
                prepared.environment = env;
                prepared
            }
            None => match self.prepare_resident_services(
                &env,
                execution_enabled,
                retain_storage,
                runtime.as_ref(),
                engine_preflight.as_ref(),
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    return self.replacement_failed(
                        s,
                        source,
                        &format!("resident service preparation failed: {error}"),
                        retry_inputs,
                        reset_failed_storage,
                    )
                }
            },
        };
        let retry_inputs = retry_inputs.or_else(|| {
            let plan = prepared.storage_plan.as_ref()?;
            retain_prepared_storage_plan(plan).then(|| prepared.clone())
        });
        let env = match self.ensure_resident_services(s, &prepared, reset_failed_storage) {
            Ok(env) => env,
            Err(SpawnError::StorageLeaseStillHeld(lease)) => {
                let maintenance = lease.str_of("kind") == "offline_maintenance";
                Self::remember_blocked_replacement(
                    s,
                    source,
                    &lease,
                    retry_inputs,
                    reset_failed_storage,
                );
                let message = Self::storage_blocker_message(&lease);
                self.settle_restart(s, "deferred", &message, Object::new());
                self.defer_for_storage_lease(s, &lease, source);
                self.save_logged(s);
                let status = self.status_locked(s, false);
                return merge(
                    obj(
                        json!({"ok": maintenance, "message": message, "waitingForMaintenance": maintenance, "blockedByStorageLease": true}),
                    ),
                    status,
                );
            }
            Err(SpawnError::Failed(error)) => {
                return self.replacement_failed(
                    s,
                    source,
                    &format!("resident service preparation failed: {error}"),
                    retry_inputs,
                    reset_failed_storage,
                )
            }
        };
        // The serving process is the Rust composition. Python runtime-replica
        // and bytecode-cache preparation belonged to the retired interpreter
        // worker; report that truth instead of preparing a runtime nobody runs.
        s.state.insert("workerBytecodeCache".into(), json!({}));
        let prepared_server = prepared.server.as_ref();
        let selected = if let Some(server) = prepared_server {
            server.verify().map(|()| server.binary.clone())
        } else {
            server_binary::discover(&self.project, &self.source_root, &env).ok_or_else(|| {
                format!(
                    "Rust serving binary 'tofu-server' not found; build it with: {}",
                    server_binary::BUILD_HINT
                )
            })
        };
        let server_bin = match selected {
            Ok(binary) => binary,
            Err(error) => {
                return self.replacement_failed(
                    s,
                    source,
                    &error,
                    retry_inputs,
                    reset_failed_storage,
                )
            }
        };
        // The serving binary is chosen by discovery (the published release
        // wins). Say out loud when that release never finished verifying, so a
        // deploy killed between publish and smoke cannot pass as a confirmed
        // one merely because the restart door started it.
        let release_trust = crate::deploy_receipt::evaluate_with(
            &self.project,
            Some(crate::self_image::SelfImage::current()),
        );
        if let Some(warning) = release_trust.warning() {
            mlog!(Warning, "{warning}");
        }
        s.state.insert("workerRuntime".into(), json!({
            "implementation": "rust", "entrypoint": "tofu-server", "replica": false,
            "python": null,
            "reason": "the serving worker is the Rust tofu-server composition; no Python runtime replica or bytecode cache is prepared",
            "binaryPath": server_bin,
            "binarySha256": prepared_server.map(|server| &server.sha256),
            "sourceRevision": prepared_server.and_then(|server| server.source_revision.as_deref()),
            "releaseVerification": release_trust.status_projection(),
        }));
        let log = match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.worker_log)
        {
            Ok(log) => log,
            Err(error) => {
                return self.replacement_failed(
                    s,
                    source,
                    &format!("cannot open worker log: {error}"),
                    retry_inputs,
                    reset_failed_storage,
                )
            }
        };
        let mut command = std::process::Command::new(&server_bin);
        command
            .args(&argv)
            .current_dir(&self.project)
            .env_clear()
            .envs(&env)
            .stdin(if cfg!(windows) {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::from(match log.try_clone() {
                Ok(clone) => clone,
                Err(error) => {
                    return self.replacement_failed(
                        s,
                        source,
                        &format!("cannot open worker log: {error}"),
                        retry_inputs,
                        reset_failed_storage,
                    )
                }
            }))
            .stderr(std::process::Stdio::from(log));
        crate::win32::configure_background_command(&mut command);
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        #[allow(unused_mut)]
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return self.replacement_failed(
                    s,
                    source,
                    &format!("spawn failed: {error}"),
                    retry_inputs,
                    reset_failed_storage,
                )
            }
        };
        let pid = child.id() as i64;
        #[cfg(windows)]
        {
            crate::win32::assign_to_process_job(&child);
            *self
                .worker_control
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = child.stdin.take().map(|stdin| (pid, stdin));
        }
        if let Some(mut previous) = s.worker_process.replace(child) {
            let returncode = match previous.try_wait() {
                Ok(Some(status)) => format!(
                    "returncode {}",
                    status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                ),
                _ => "still running".into(),
            };
            mlog!(Warning, "worker pid={} ({returncode}) was replaced by generation pid={pid} before its exit was recorded", previous.id());
        }
        let process_start_time = procfs::start_ticks(pid);
        s.state.insert(
            "worker".into(),
            json!({"pid": pid, "host": hostname(), "processStartTime": process_start_time,
                   "processCwd": self.project.to_string_lossy(), "spawnedAt": now(),
                   "dataDirectory": data_dir.to_string_lossy(), "storageSelectionSha256": storage_selection.fingerprint,
                   "localStorageLease": storage_selection.local_lease}),
        );
        s.state.remove("frontDoor");
        s.state.insert("workerReadyLoggedAt".into(), json!(0.0));
        s.state.insert("launchSource".into(), json!(source));
        s.state.insert("lastError".into(), json!(""));
        s.state.insert("storageBlocker".into(), json!({}));
        s.state.insert("replacementRetry".into(), json!({}));
        s.replacement_inputs = None;
        self.settle_restart(
            s,
            "spawned",
            &format!("worker pid={pid} spawned (source={source})"),
            obj(json!({"workerPid": pid, "workerProcessStartTime": process_start_time})),
        );
        Self::set_observed(s, "starting", "");
        self.save_logged(s);
        mlog!(
            Info,
            "worker spawned pid={pid} source={source}{}; boot progress follows in {}",
            Self::trace_total_suffix(s),
            self.worker_log.display()
        );
        obj(
            json!({"ok": true, "alreadyRunning": false, "launcherPid": pid, "message": "started; poll /status for readiness"}),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::envpolicy::Env;
    use crate::manager::lifecycle_ops::StartPreparation;
    use crate::server_binary::PreparedServer;
    use std::fs::OpenOptions;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct ScratchManager {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
    }

    #[test]
    fn installer_storage_mismatch_leaves_the_supervisor_stopped() {
        let fx = ScratchManager::new("installer-storage-mismatch");
        for connection in ["manager.json", "installer.json"] {
            std::fs::write(
                fx.dir.join(connection),
                json!({"port": 18443, "ownerId": 1, "token": "a".repeat(32)}).to_string(),
            )
            .unwrap();
        }
        std::fs::write(
            fx.dir.join(".env"),
            "TOFU_DATA_LAYOUT=intree\nTOFU_STORAGE_CONNECTION_FILE=manager.json\n",
        )
        .unwrap();
        let before = fx.mgr.state_snapshot();
        for (data, connection) in [
            (fx.dir.join("data"), "installer.json"),
            (fx.dir.join("separate/data"), "manager.json"),
        ] {
            let mut installer = Env::from([
                ("TOFU_DATA_DIR".into(), data.to_string_lossy().into_owned()),
                ("TOFU_STORAGE_CONNECTION_FILE".into(), connection.into()),
            ]);
            let binding = crate::manager::bind_install_storage(&fx.dir, &mut installer).unwrap();
            let result = fx.mgr.start_installation(
                Some(&json!(["--port", "15642"])),
                Some(&json!({"TOFU_DATA_DIR": fx.dir.join("data")})),
                "source-install",
                &binding,
            );
            assert_eq!(result["ok"], false);
            assert!(result
                .str_of("message")
                .contains("storage selection differs"));
            assert_eq!(fx.mgr.state_snapshot(), before);
        }
    }

    #[test]
    fn installer_upgrades_the_proven_legacy_selection_of_an_admitted_launcher() {
        use crate::manager::storage_selection::select_storage;
        use sha2::{Digest, Sha256};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        let fx = ScratchManager::new("installer-legacy-selection");
        std::fs::write(
            fx.dir.join(".env"),
            "TOFU_DATA_LAYOUT=intree\nTOFU_PERSONAL_STORAGE_BACKEND=tofudb\n",
        )
        .unwrap();
        let mut environment =
            Env::from([("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into())]);
        let binding = crate::manager::bind_install_storage(&fx.dir, &mut environment).unwrap();
        let selection = select_storage(&fx.dir, &mut environment).unwrap();
        let legacy = hex::encode(Sha256::digest(
            br#"{"version":1,"backend":"tofudb","connectionFile":null,"owner":1,"tenant":1}"#,
        ));
        assert_ne!(selection.fingerprint, legacy);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut launcher = Command::new("sh")
            .args(["-c", "read _", "tofu-server"])
            .current_dir(&fx.dir)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i64::from(launcher.id());
        {
            let mut s = fx.mgr.lock();
            s.state.insert("port".into(), json!(port));
            s.state.insert(
                "worker".into(),
                json!({
                    "pid": pid, "host": hostname(), "processStartTime": procfs::start_ticks(pid),
                    "dataDirectory": fx.dir.join("data"), "storageSelectionSha256": legacy,
                }),
            );
        }
        let result = fx
            .mgr
            .start_installation(None, None, "source-install", &binding);
        drop(launcher.stdin.take());
        launcher.wait().unwrap();
        assert!(result.truthy("alreadyRunning"), "{result:?}");
        assert_eq!(result["launcherPid"], pid);
        assert_eq!(
            fx.mgr.state_snapshot()["worker"]["storageSelectionSha256"],
            selection.fingerprint
        );
    }

    #[test]
    fn cold_start_refuses_bad_worker_options_before_admitting_launch_settings() {
        let fx = ScratchManager::new("cold-worker-options");
        std::fs::write(
            fx.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_SERVER_BINARY={}\n",
                fx.dir.join("missing-server").display()
            ),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        drop(listener);
        let before = fx.mgr.state_snapshot();
        let mut installer = Env::from([(
            "TOFU_DATA_DIR".into(),
            fx.dir.join("data").to_string_lossy().into_owned(),
        )]);
        let binding = crate::manager::bind_install_storage(&fx.dir, &mut installer).unwrap();
        for (args, env, expected) in [
            (
                json!(["--listen", "127.0.0.1:0"]),
                json!({"PORT": port}),
                "managed workers require a fixed port",
            ),
            (
                json!(["--unknown-option"]),
                json!({"PORT": port}),
                "unsupported server argument: --unknown-option",
            ),
            (
                json!([]),
                json!({"PORT": port, "TOFU_TLS": "true"}),
                "TOFU_TLS requests HTTPS",
            ),
        ] {
            let result = fx.mgr.start(Some(&args), Some(&env), "manual-start", true);
            assert_eq!(result["ok"], false);
            assert!(result.str_of("message").contains(expected), "{result:?}");
            assert_eq!(fx.mgr.state_snapshot(), before);
            let result =
                fx.mgr
                    .start_installation(Some(&args), Some(&env), "source-install", &binding);
            assert_eq!(result["ok"], false);
            assert!(result.str_of("message").contains(expected), "{result:?}");
            assert_eq!(fx.mgr.state_snapshot(), before);
        }
    }

    #[test]
    fn cold_start_checks_the_selected_tofudb_control_before_runtime_preparation() {
        let fx = ScratchManager::new("cold-local-authority");
        let selected = fx.dir.join("selected/data");
        let authority = selected.join("tofudb-authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::create_dir_all(fx.dir.join("contracts")).unwrap();
        std::fs::write(
            fx.dir.join("contracts/native_storage_connection_v2.json"),
            "{}",
        )
        .unwrap();
        std::fs::write(fx.dir.join(".env"), format!(
            "TOFU_DATA_LAYOUT=intree\nTOFU_PERSONAL_STORAGE_BACKEND=tofudb\nTOFU_SERVER_BINARY={}\n",
            fx.dir.join("missing-server").display(),
        )).unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        drop(listener);
        let forwarded = json!({"TOFU_DATA_DIR": selected, "PORT": port});

        let control = authority.join("CONTROL");
        for (contents, expected) in [
            (None, "CONTROL file is missing"),
            (Some(""), "CONTROL must be a nonempty regular file"),
        ] {
            if let Some(contents) = contents {
                std::fs::write(&control, contents).unwrap();
            }
            let result = fx.mgr.start(None, Some(&forwarded), "manual-start", true);
            assert_eq!(result["ok"], false);
            assert!(result.str_of("message").contains(expected), "{result:?}");
            assert!(result
                .str_of("message")
                .contains(control.to_string_lossy().as_ref()));
            let state = fx.mgr.state_snapshot();
            assert_eq!(state["observed"], "conflict");
            assert_eq!(state["consecutiveFailures"], 0);
            assert!(state.obj_of("worker").is_empty());
            assert!(!selected.join("projections").exists());
        }

        // Admission only checks the file shape. The engine owns its durable contents.
        std::fs::write(control, "opaque control bytes").unwrap();
        let result = fx.mgr.start(None, Some(&forwarded), "manual-start", true);
        assert!(
            result.str_of("message").contains("missing-server"),
            "{result:?}"
        );
    }

    #[test]
    fn external_storage_selection_binds_scope_across_document_refreshes() {
        use crate::manager::storage_selection::select_storage;

        let project = ScratchManager::new("external-scope");
        let path = project.dir.as_path().join("authority.json");
        let selection = |document: Value| {
            std::fs::write(&path, document.to_string()).unwrap();
            let mut environment = Env::from([
                (
                    "TOFU_STORAGE_CONNECTION_FILE".into(),
                    "authority.json".into(),
                ),
                ("TOFUDB_OWNER_ID".into(), "7".into()),
            ]);
            select_storage(project.dir.as_path(), &mut environment)
                .unwrap()
                .fingerprint
        };
        let admitted = selection(json!({
            "port": 18443, "tenantId": 1, "token": "a".repeat(32),
        }));
        let refreshed = selection(json!({
            "host": "::1", "port": 18444, "owner_user_id": 7, "tenant_id": 1,
            "backend": "tofudb", "protocol": "storage.v2", "token": "b".repeat(32),
        }));
        assert_eq!(refreshed, admitted);

        let changed_tenant = selection(json!({
            "port": 18444, "ownerId": 7, "tenantId": 2, "token": "b".repeat(32),
        }));
        assert_ne!(changed_tenant, admitted, "external tenant changed");

        let without_tenant = selection(json!({
            "port": 18444, "ownerId": 7, "token": "b".repeat(32),
        }));
        let changed_backend = selection(json!({
            "port": 18444, "ownerId": 7,
            "backend": "sqlite", "protocol": "storage.v1", "token": "b".repeat(32),
        }));
        assert_ne!(changed_backend, without_tenant, "external backend changed");
    }

    #[test]
    fn recovery_rejects_a_changed_external_scope_after_manager_reload() {
        let project = ScratchManager::new("recover-external-scope");
        std::fs::write(
            project.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_PROCESS_ROLE=api\nTOFUDB_OWNER_ID=7\nTOFU_STORAGE_CONNECTION_FILE=authority.json\nTOFU_SERVER_BINARY={}\n",
                project.dir.join("missing-server").display(),
            ),
        )
        .unwrap();
        let write_connection = |tenant, port, token: &str| {
            std::fs::write(
                project.dir.join("authority.json"),
                json!({"port": port, "tenantId": tenant, "token": token.repeat(32)}).to_string(),
            )
            .unwrap();
        };
        write_connection(1, 18443, "a");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let initial = project.mgr.start(
            None,
            Some(&json!({"PORT": port.to_string()})),
            "manual-start",
            true,
        );
        assert!(
            initial.str_of("message").contains("runtime preparation"),
            "{initial:?}"
        );
        let fingerprint =
            project.mgr.state_snapshot()["replacementRetry"]["storageSelectionSha256"].clone();
        assert!(fingerprint
            .as_str()
            .is_some_and(crate::certification::is_sha256));

        write_connection(2, 18444, "b");
        let resumed = LifecycleManager::new(&project.dir, project.dir.clone()).unwrap();
        let recovery = resumed.start(None, None, "automatic-recovery", false);
        assert!(
            recovery
                .str_of("message")
                .contains("storage authority selection changed"),
            "{recovery:?}"
        );
        let parked = resumed.state_snapshot();
        assert_eq!(parked["observed"], "conflict");
        assert_eq!(parked["consecutiveFailures"], 0);
        assert_eq!(
            parked["replacementRetry"]["storageSelectionSha256"],
            fingerprint
        );

        write_connection(1, 18445, "c");
        let refreshed = resumed.start(None, None, "automatic-recovery", false);
        assert!(
            refreshed.str_of("message").contains("runtime preparation"),
            "{refreshed:?}"
        );
        assert_eq!(
            resumed.state_snapshot()["replacementRetry"]["storageSelectionSha256"],
            fingerprint
        );

        write_connection(2, 18444, "b");
        {
            let mut state = resumed.lock();
            let environment = resumed
                .verified_recovery_worker_environment(&state)
                .unwrap_err();
            assert!(environment.contains("storage authority selection changed"));
            let prepared = Prepared {
                environment: Env::from([
                    (
                        "TOFU_STORAGE_CONNECTION_FILE".into(),
                        "authority.json".into(),
                    ),
                    ("TOFUDB_OWNER_ID".into(), "7".into()),
                ]),
                storage_plan: None,
                execution_plan: None,
                server: None,
                runtime: None,
            };
            let result = resumed.start_locked(
                &mut state,
                None,
                None,
                "prepared-restart",
                true,
                StartPreparation {
                    prepared: Some(prepared),
                    admitted_storage_selection: Some(&fingerprint),
                    ..StartPreparation::default()
                },
            );
            assert!(
                result
                    .str_of("message")
                    .contains("storage authority selection changed"),
                "{result:?}"
            );
            assert_eq!(
                state.state["replacementRetry"]["storageSelectionSha256"],
                fingerprint
            );
        }
        let explicit = resumed.start(None, None, "manual-start", true);
        assert!(
            explicit.str_of("message").contains("runtime preparation"),
            "{explicit:?}"
        );
        assert_ne!(
            resumed.state_snapshot()["replacementRetry"]["storageSelectionSha256"],
            fingerprint
        );
    }

    #[test]
    fn cold_start_validates_an_external_connection_before_runtime_preparation() {
        let fx = ScratchManager::new("invalid-external-connection");
        let connection = fx.dir.join("authority.json");
        std::fs::write(
            fx.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_PROCESS_ROLE=api\nTOFUDB_OWNER_ID=1\n\
                 TOFU_STORAGE_CONNECTION_FILE=authority.json\nTOFU_SERVER_BINARY={}\n",
                fx.dir.join("missing-server").display()
            ),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let overrides = json!({"PORT": port.to_string()});
        let other_owner = json!({"port": port, "ownerId": 2, "token": "a".repeat(32)});
        let short_token = json!({"port": port, "ownerId": 1, "token": "short"});

        for (document, expected) in [
            (None, "failed reading storage config"),
            (Some("{".into()), "invalid storage config JSON"),
            (
                Some(json!({"port": port, "ownerId": "1", "token": "a".repeat(32)}).to_string()),
                "requires positive owner_user_id/ownerId",
            ),
            (
                Some(json!({"port": port, "ownerId": 1, "tenant_id": 2, "tenantId": 3, "token": "a".repeat(32)}).to_string()),
                "tenant fields disagree",
            ),
            (Some(other_owner.to_string()), "owner does not match"),
            (
                Some(short_token.to_string()),
                "secret must contain 32..256 bytes",
            ),
        ] {
            if let Some(document) = document {
                std::fs::write(&connection, document).unwrap();
            }
            let result = fx.mgr.start(None, Some(&overrides), "manual-start", true);
            assert_eq!(result["ok"], false);
            assert!(result.str_of("message").contains(expected), "{result:?}");
            let state = fx.mgr.state_snapshot();
            assert_eq!(state["observed"], "conflict");
            assert_eq!(state["consecutiveFailures"], 0);
            assert!(state.obj_of("worker").is_empty());
        }
    }

    #[test]
    fn cold_start_refuses_foreign_instance_locks_before_staging_launch_settings() {
        let fx = ScratchManager::new("start-foreign-lock");
        let target = fx.dir.join("selected/data");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            fx.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_SERVER_BINARY={}\n",
                fx.dir.join("missing-server").display()
            ),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let overrides = json!({"TOFU_DATA_DIR": target, "PORT": port.to_string()});
        let before = fx.mgr.state_snapshot();

        for directory in [fx.dir.join("data"), target] {
            let lock = directory.join(".server.lock");
            std::fs::write(&lock, "123@another-host.invalid\n").unwrap();
            let result = fx.mgr.start(None, Some(&overrides), "manual-start", true);
            assert_eq!(result["ok"], false);
            assert_eq!(
                result.get("observed"),
                Some(&json!("conflict")),
                "{result:?}"
            );
            assert!(result.str_of("message").contains("another-host.invalid"));
            assert_eq!(fx.mgr.state_snapshot(), before);
            std::fs::remove_file(lock).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cold_start_refuses_a_live_worker_in_the_new_data_directory() {
        use std::process::{Command, Stdio};

        let fx = ScratchManager::new("start-occupied-data");
        let target = fx.dir.join("selected/data");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            fx.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_SERVER_BINARY={}\n",
                fx.dir.join("missing-server").display()
            ),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut worker = Command::new("sh")
            .args(["-c", "read _", "tofu-server"])
            .current_dir(&fx.dir)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = worker.id();
        std::fs::write(
            target.join(".server.lock"),
            format!("{pid}@{}\n", hostname()),
        )
        .unwrap();
        let overrides = json!({"TOFU_DATA_DIR": target, "PORT": port.to_string()});
        let before = fx.mgr.state_snapshot();
        let result = fx.mgr.start(None, Some(&overrides), "manual-start", true);
        let mut installer_env = Env::from([(
            "TOFU_DATA_DIR".into(),
            target.to_string_lossy().into_owned(),
        )]);
        let binding = crate::manager::bind_install_storage(&fx.dir, &mut installer_env).unwrap();
        let installation =
            fx.mgr
                .start_installation(None, Some(&overrides), "source-install", &binding);
        drop(worker.stdin.take());
        worker.wait().unwrap();

        for refusal in [result, installation] {
            assert_eq!(refusal["ok"], false);
            assert_eq!(
                refusal.get("observed"),
                Some(&json!("conflict")),
                "{refusal:?}"
            );
            assert!(refusal.str_of("message").contains(&format!("pid {pid}")));
        }
        assert_eq!(fx.mgr.state_snapshot(), before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn duplicate_start_preserves_the_admitted_configuration_before_the_instance_lock() {
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        let fx = ScratchManager::new("duplicate-start");
        let reserved = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let original_port = reserved.local_addr().unwrap().port();
        let other_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let other_port = other_listener.local_addr().unwrap().port();
        drop(reserved);
        let original_data = fx.dir.join("data");
        let storage_selection = "a".repeat(64);
        let original_args = json!(["--port", original_port.to_string()]);
        let original_env = json!({"TOFU_DATA_DIR": original_data});

        // The first generation is alive but blocked before publishing its lock.
        let mut launcher = Command::new("sh")
            .args(["-c", "read _", "tofu-server"])
            .current_dir(&fx.dir)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i64::from(launcher.id());
        {
            let mut s = fx.mgr.lock();
            s.state.insert("desired".into(), json!("running"));
            s.state.insert("observed".into(), json!("starting"));
            s.state.insert("port".into(), json!(original_port));
            s.state.insert("serverArgs".into(), original_args.clone());
            s.state.insert("serverEnv".into(), original_env.clone());
            s.state
                .insert("serverEnvOverrides".into(), original_env.clone());
            s.state.insert("worker".into(), json!({
                "pid": pid, "host": hostname(), "processStartTime": procfs::start_ticks(pid).unwrap(),
                "spawnedAt": now(), "dataDirectory": original_data,
                "storageSelectionSha256": storage_selection,
            }));
        }

        let result = fx.mgr.start(
            Some(&json!(["--port", other_port.to_string()])),
            Some(&json!({"TOFU_DATA_DIR": fx.dir.join("other/data")})),
            "duplicate-start",
            true,
        );
        let original_listener = TcpListener::bind(("127.0.0.1", original_port)).unwrap();
        let conflict = fx.mgr.start(None, None, "duplicate-start", true);
        drop(launcher.stdin.take());
        launcher.wait().unwrap();

        assert_eq!(result["ok"], true, "{result:?}");
        assert_eq!(result["alreadyRunning"], true);
        assert_eq!(result["launcherPid"], pid);
        assert_eq!(result["port"], original_port);
        let stored = crate::json::read_object(&fx.mgr.state_path);
        assert_eq!(stored["serverArgs"], original_args);
        assert_eq!(stored["serverEnv"], original_env);
        assert_eq!(stored["serverEnvOverrides"], original_env);
        assert_eq!(stored["worker"]["dataDirectory"], json!(original_data));
        assert_eq!(
            stored["worker"]["storageSelectionSha256"],
            storage_selection
        );
        assert_eq!(conflict["ok"], false);
        assert_eq!(conflict["observed"], "conflict");
        assert_eq!(
            conflict["port"],
            original_listener.local_addr().unwrap().port()
        );
    }

    impl ScratchManager {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-spawn-{label}-{}-{:?}",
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

    fn write_stub_server(dir: &std::path::Path, name: &str, body: &str) -> PreparedServer {
        let binary = dir.join(name);
        crate::write_executable(&binary, body);
        let sha256 = crate::certification::sha256_file(&binary).expect("hash stub server");
        PreparedServer {
            binary,
            sha256,
            source_revision: Some("rev-test-1".into()),
            fingerprints_path: dir.join("data/fingerprints.json"),
        }
    }

    #[test]
    fn spawn_blocks_and_quarantines_production_environment_violations() {
        let fx = ScratchManager::new("prod-guard");
        let mut s = fx.mgr.lock();
        s.state.insert("desired".into(), json!("running"));

        let mut bad_env = Env::new();
        bad_env.insert("PYTEST_CURRENT_TEST".into(), "tests/test_bad.py::t".into());
        let prepared = Prepared {
            environment: bad_env,
            storage_plan: None,
            execution_plan: None,
            server: None,
            runtime: None,
        };

        let result = fx.mgr.spawn(&mut s, "manual", Some(prepared), false, false);
        assert!(!result.truthy("ok"));
        assert!(
            result
                .str_of("message")
                .contains("inherited pytest context (PYTEST_CURRENT_TEST)"),
            "unexpected message: {result:?}"
        );
        assert_eq!(s.state.str_of("desired"), "stopped");
        assert_eq!(s.state.str_of("observed"), "stopped");
        assert!(s.state["environmentQuarantine"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("PYTEST_CURRENT_TEST"));
        assert!(s.worker_process.is_none());
    }

    #[test]
    fn restart_shutdown_budget_matches_the_serving_worker() {
        let fx = ScratchManager::new("shutdown-budget");
        let mut s = fx.mgr.lock();
        // tofu-server reserves the last two seconds of this budget for runtime shutdown.
        for (raw, expected) in [
            ("NaN", 30.0),
            ("inf", 30.0),
            ("-inf", 30.0),
            ("0", 30.0),
            ("-5", 30.0),
            ("invalid", 30.0),
            ("1", 5.0),
            (" 12.5 ", 12.5),
            ("600", 300.0),
        ] {
            s.state
                .insert("serverEnv".into(), json!({"TOFU_SHUTDOWN_HARD_SECS": raw}));
            assert_eq!(fx.mgr.worker_shutdown_hard_seconds(&s), expected, "{raw}");
        }
    }

    #[test]
    fn restart_does_not_lose_foreign_lock_when_data_directory_changes() {
        let fx = ScratchManager::new("restart-lock");
        let mut s = fx.mgr.lock();
        let old = fx.dir.join("data");
        let new = fx.dir.join("replacement/data");
        std::fs::create_dir_all(&new).unwrap();
        s.state
            .insert("serverEnv".into(), json!({"TOFU_DATA_DIR": new}));
        s.state.insert(
            "worker".into(),
            json!({"dataDirectory": old, "host": hostname()}),
        );
        for dir in [&old, &new] {
            let lock = dir.join(".server.lock");
            std::fs::write(&lock, "1@another-host").unwrap();
            let error = fx.mgr.prepare_restart_drain(&s, &new).unwrap_err();
            assert!(error.contains("another-host"), "{error}");
            assert_eq!(fx.mgr.worker_data_directory(&s), old);
            std::fs::remove_file(lock).unwrap();
        }
        assert!(fx.mgr.prepare_restart_drain(&s, &new).is_ok());
    }

    #[test]
    fn restart_drains_with_the_outgoing_workers_shutdown_budget() {
        let fx = ScratchManager::new("restart-drain");
        let mut s = fx.mgr.lock();
        let key = "TOFU_SHUTDOWN_HARD_SECS";
        s.state.insert("serverEnv".into(), json!({(key): "90"}));
        let target = fx.dir.join("replacement/data");
        std::fs::write(fx.dir.join(".env"), format!("{key}=5\n")).unwrap();

        let (_, drain_seconds) = fx.mgr.prepare_restart_drain(&s, &target).unwrap();
        assert_eq!(drain_seconds, 90.0);
        s.state.insert("serverEnv".into(), json!({(key): "5"}));

        // A later project setting applies to the next generation.
        std::fs::write(fx.dir.join(".env"), format!("{key}=120\n")).unwrap();
        let (_, drain_seconds) = fx.mgr.prepare_restart_drain(&s, &target).unwrap();
        assert_eq!(drain_seconds, 5.0);
    }

    #[test]
    fn restart_refuses_invalid_worker_arguments_before_runtime_preparation() {
        let fx = ScratchManager::new("restart-args");
        // A missing pin makes reaching runtime preparation observable without
        // discovering or launching any installed binaries.
        std::fs::write(
            fx.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_SERVER_BINARY={}/missing-server\n\
                 TOFU_FRONT_LISTEN=\nTOFU_FRONT_UPSTREAM=standalone\n",
                fx.dir.display()
            ),
        )
        .unwrap();
        {
            let mut s = fx.mgr.lock();
            s.state.insert("desired".into(), json!("running"));
            s.state.insert("observed".into(), json!("running"));
            s.state.insert("serverArgs".into(), json!(["--no-tls"]));
            s.state.insert("consecutiveFailures".into(), json!(2));
        }
        for (args, reason) in [
            (json!(["--certfile", "cert.pem"]), "requests TLS"),
            (json!(["--unknown"]), "unsupported server argument"),
            (json!(["--listen"]), "--listen requires a value"),
            (json!(["--listen", "bad-address"]), "socket address"),
            (json!(["--listen", "127.0.0.1:0"]), "fixed port"),
            (json!(["--host=bad-address"]), "socket address"),
        ] {
            let result = fx.mgr.restart(Some(&args), None, "test", None, None);
            let state = crate::json::read_object(&fx.mgr.state_path);
            assert!(!result.truthy("ok"));
            assert!(result.str_of("message").contains(reason), "{result:?}");
            assert_eq!(state["lastRestart"]["outcome"], "refused");
            assert_eq!(state["lastRestart"]["stage"], "validation");
            assert_eq!(state["observed"], "running");
            assert_eq!(state["serverArgs"], json!(["--no-tls"]));
            assert_eq!(state["consecutiveFailures"], 2);
            assert!(!state.truthy("replacementRetry"));
        }

        for (name, value) in [
            ("PORT", "0"),
            ("TOFU_TLS", " HtTpS "),
            ("TLS_CERTFILE", "cert.pem"),
            ("TLS_KEYFILE", "key.pem"),
        ] {
            let env = json!({(name): value});
            let result = fx.mgr.restart(None, Some(&env), "test", None, None);
            let state = crate::json::read_object(&fx.mgr.state_path);
            assert!(!result.truthy("ok"));
            assert!(result.str_of("message").contains(name), "{result:?}");
            assert_eq!(state["lastRestart"]["stage"], "validation");
            assert_eq!(state["observed"], "running");
            assert!(state["serverEnv"].get(name).is_none());
            assert_eq!(state["consecutiveFailures"], 2);
            assert!(!state.truthy("replacementRetry"));
        }

        // An explicit native listener overrides the legacy host.
        let args = json!(["--host=bad-address", "--listen", "[::1]:18765"]);
        let result = fx.mgr.restart(Some(&args), None, "test", None, None);
        assert!(
            result.str_of("message").contains("missing-server"),
            "{result:?}"
        );
    }

    #[test]
    fn spawn_refuses_tampered_prepared_server_and_invalid_server_args_via_retry_budget() {
        let fx = ScratchManager::new("tampered-and-args");
        let mut s = fx.mgr.lock();

        // 1. Tampered digest on PreparedServer -> replacement_failed (retrying, failure accounted).
        let mut tampered = write_stub_server(&fx.dir, "tampered-server", "#!/bin/sh\nexit 0\n");
        tampered.sha256 = "0".repeat(64);
        let prepared = Prepared {
            environment: Env::new(),
            storage_plan: None,
            execution_plan: None,
            server: Some(tampered),
            runtime: None,
        };
        let res = fx
            .mgr
            .spawn(&mut s, "restart", Some(prepared), false, false);
        assert!(res.truthy("retrying"));
        assert!(
            res.str_of("message")
                .contains("Prepared server executable changed"),
            "unexpected message: {res:?}"
        );
        assert_eq!(s.state.i64_of("consecutiveFailures"), Some(1));
        assert_eq!(s.state.str_of("lastExitCause"), "replacement_start_failed");
        assert!(s.worker_process.is_none());

        // 2. Valid PreparedServer with unsupported TLS flag -> refused by serve_argv.
        let valid = write_stub_server(&fx.dir, "valid-server", "#!/bin/sh\nexit 0\n");
        s.state.insert(
            "serverArgs".into(),
            json!(["--certfile", "/etc/ssl/cert.pem"]),
        );
        let prepared_tls = Prepared {
            environment: Env::new(),
            storage_plan: None,
            execution_plan: None,
            server: Some(valid),
            runtime: None,
        };
        let tls_res = fx
            .mgr
            .spawn(&mut s, "restart", Some(prepared_tls), false, false);
        assert!(tls_res.truthy("retrying"));
        assert!(
            tls_res.str_of("message").contains("--certfile"),
            "unexpected tls message: {tls_res:?}"
        );
        assert_eq!(s.state.i64_of("consecutiveFailures"), Some(2));
        assert!(s.worker_process.is_none());
    }

    #[test]
    fn external_connection_start_ignores_local_lease_and_preserves_retry_identity() {
        let fx = ScratchManager::new("external-connection-local-lease");
        let original = fx.dir.join("original.json");
        std::fs::write(
            &original,
            json!({"port": 18443, "ownerId": 1, "token": "a".repeat(32)}).to_string(),
        )
        .unwrap();
        let data = fx.dir.join("data");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(data.join(".storage-sidecar.lock"))
            .unwrap();
        lock_file.lock().unwrap();
        std::fs::write(
            data.join(".storage-sidecar-lease.json"),
            json!({"owner_kind": "offline_maintenance", "host": hostname()}).to_string(),
        )
        .unwrap();
        let listen = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listen.local_addr().unwrap().port();
        drop(listen);

        // A managed sidecar from an earlier launch can have a stopped record.
        crate::json::write_private_atomic(
            &fx.mgr.storage.state_path,
            &json!({
                "format": fx.mgr.storage.record_format(),
                "projectPath": fx.mgr.project.to_string_lossy(),
                "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
                "state": "stopped",
                "plan": {"engine": "old"},
            }),
        )
        .unwrap();

        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(port));
        let mut env = fx.mgr.worker_environment(&Env::new(), port).unwrap();
        env.insert(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            original.to_string_lossy().into_owned(),
        );
        let prepared = Prepared {
            environment: env,
            storage_plan: None,
            execution_plan: None,
            server: Some(write_stub_server(
                &fx.dir,
                "tofu-server",
                "#!/bin/sh\nexit 7\n",
            )),
            runtime: None,
        };
        let start = fx.mgr.start_locked(
            &mut s,
            None,
            None,
            "manual-start",
            true,
            StartPreparation {
                prepared: Some(prepared),
                ..StartPreparation::default()
            },
        );
        assert!(start.i64_of("launcherPid").is_some(), "{start:?}");
        assert!(!start.truthy("waitingForMaintenance"), "{start:?}");
        assert_eq!(fx.mgr.storage.record()["state"], "stopped");
        assert_eq!(s.state["worker"]["localStorageLease"], false);
        let mut child = s.worker_process.take().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
        drop(s);
        assert!(fx.mgr.status(false)["storageLease"].is_null());
        assert!(crate::lockstatus::read_storage_lease_status(&data).truthy("held"));

        // The worker's external selector survives manager reload and crash recovery.
        std::fs::write(
            fx.dir.join(".env"),
            "TOFU_DATA_LAYOUT=intree\nTOFU_PERSONAL_STORAGE_BACKEND=sqlite\n",
        )
        .unwrap();
        let resumed = LifecycleManager::new(&fx.dir, fx.dir.clone()).unwrap();
        {
            let mut s = resumed.lock();
            resumed.account_worker_failure(&mut s, "unexpected_exit", "", None);
            assert_eq!(s.state["replacementRetry"]["localStorageLease"], false);
            s.state
                .insert("pendingRecoverySource".into(), json!("automatic-recovery"));
        }
        resumed.reconcile();
        let status = resumed.status(false);
        assert_eq!(status["observed"], "conflict", "{status:?}");
        assert!(status
            .str_of("lastError")
            .contains("storage authority selection changed"));
        assert!(status["storageLease"].is_null());
        assert!(crate::lockstatus::read_storage_lease_status(&data).truthy("held"));
        lock_file.unlock().unwrap();
    }

    #[test]
    fn spawn_defers_when_storage_lease_is_held_and_settles_restart_deferred() {
        let fx = ScratchManager::new("lease-defer");
        let mut s = fx.mgr.lock();
        s.state.insert(
            "lastRestart".into(),
            json!({"source": "deploy", "outcome": "started"}),
        );

        let storage_dir = fx.mgr.storage_data_dir(&s);
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");
        crate::json::write_private_atomic(
            &fx.mgr.storage.state_path,
            &json!({
                "format": fx.mgr.storage.record_format(),
                "projectPath": fx.mgr.project.to_string_lossy(),
                "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
                "state": "stopped",
                "plan": {"engine": "old"},
            }),
        )
        .expect("write old storage record");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(storage_dir.join(".storage-sidecar.lock"))
            .expect("open storage lock");
        lock_file.lock().expect("acquire flock");
        std::fs::write(
            storage_dir.join(".storage-sidecar-lease.json"),
            json!({
                "owner_kind": "offline_maintenance",
                "owner_label": "SQLite deep clean",
                "host": hostname(),
            })
            .to_string(),
        )
        .expect("write lease stamp");

        let prepared = Prepared {
            environment: Env::new(),
            storage_plan: Some(json!({"engine": "new"})),
            execution_plan: None,
            server: None,
            runtime: None,
        };
        let res = fx.mgr.spawn(&mut s, "deploy", Some(prepared), false, false);
        assert!(res.truthy("ok"));
        assert!(res.truthy("waitingForMaintenance"));
        assert!(res.truthy("blockedByStorageLease"));
        assert_eq!(s.state.str_of("observed"), "maintenance");
        assert_eq!(s.state["lastRestart"]["outcome"], "deferred");
        assert_eq!(
            s.replacement_inputs.as_ref().unwrap().storage_plan,
            Some(json!({"engine": "new"}))
        );
        assert!(s.worker_process.is_none());
        lock_file.unlock().expect("unlock flock explicitly");
        drop(lock_file);
    }

    #[test]
    fn spawn_retains_prepared_retry_inputs_for_external_tofudb_when_lease_held() {
        let fx = ScratchManager::new("external-lease-defer");
        let authority = fx.dir.join("data/tofudb-authority");
        std::fs::create_dir_all(&authority).expect("create authority dir");
        std::fs::write(authority.join("CONTROL"), "fixture control").unwrap();
        std::fs::create_dir_all(fx.dir.join("contracts")).expect("create contracts dir");
        std::fs::write(
            fx.dir.join("contracts/native_storage_connection_v2.json"),
            "{}",
        )
        .expect("write connection contract");

        // Place tofu-db outside target/ so prepare_rust_storage_plan emits an external plan
        // without `deploymentBinary`.
        let external_db = fx.dir.join("external/tofu-db");
        crate::write_executable(&external_db, "#!/bin/sh\nexit 0\n");
        let db_sha = crate::certification::sha256_file(&external_db).expect("hash external db");

        let cli = fx.dir.join("external/tofu");
        let decision = json!({"decision": "current", "deployedBinarySha256": db_sha});
        crate::write_executable(
            &cli,
            &format!("#!/bin/sh\necho 'TOFU_ENGINE_DECISION {decision}'\n"),
        );
        let server = fx.dir.join("external/tofu-server");
        crate::write_executable(&server, "#!/bin/sh\nexit 0\n");
        let engine = fx.dir.join("external/tofu-engine");
        crate::write_executable(&engine, "#!/bin/sh\nexit 0\n");

        std::fs::write(
            fx.dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\n\
                 TOFU_PERSONAL_STORAGE_BACKEND=tofudb\n\
                 TOFUDB_BIN={}\n\
                 TOFU_CLI_BINARY={}\n\
                 TOFU_SERVER_BINARY={}\n\
                 TOFU_CORE_RS_BIN={}\n",
                external_db.display(),
                cli.display(),
                server.display(),
                engine.display(),
            ),
        )
        .expect("write .env");

        let mut s = fx.mgr.lock();
        s.state.insert(
            "lastRestart".into(),
            json!({"source": "manual-start", "outcome": "started"}),
        );
        let storage_dir = fx.mgr.storage_data_dir(&s);
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");
        crate::json::write_private_atomic(
            &fx.mgr.storage.state_path,
            &json!({
                "format": fx.mgr.storage.record_format(),
                "projectPath": fx.mgr.project.to_string_lossy(),
                "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
                "state": "stopped",
                "plan": {"engine": "old"},
            }),
        )
        .expect("write old storage record");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(storage_dir.join(".storage-sidecar.lock"))
            .expect("open storage lock");
        lock_file.lock().expect("acquire flock");
        std::fs::write(
            storage_dir.join(".storage-sidecar-lease.json"),
            json!({
                "owner_kind": "offline_maintenance",
                "owner_label": "external backup",
                "host": hostname(),
            })
            .to_string(),
        )
        .expect("write lease stamp");

        // Cold Parts::All start (prepared = None, reset_failed_storage = true, prepare_engine = true).
        let res = fx.mgr.spawn(&mut s, "manual-start", None, true, true);
        assert!(res.truthy("blockedByStorageLease"), "{res:?}");
        assert_eq!(s.state["lastRestart"]["outcome"], "deferred");
        let retry = s.state.obj_of("replacementRetry");
        assert!(
            !retry.is_empty(),
            "expected replacementRetry to be recorded for external tofu-db: {s_state:?}",
            s_state = s.state
        );
        assert_eq!(retry.get("resetFailed"), Some(&json!(true)));
        let saved = s
            .replacement_inputs
            .as_ref()
            .expect("expected prepared retry_inputs to be retained for external tofu-db");
        let saved_plan = saved
            .storage_plan
            .as_ref()
            .expect("expected storage_plan on retained retry_inputs");
        assert!(
            saved_plan.get("deploymentBinary").is_none(),
            "external plan must not synthesize deploymentBinary: {saved_plan:?}"
        );
        assert_eq!(saved_plan["binarySha256"], db_sha);
        assert!(retain_prepared_storage_plan(saved_plan));
        assert!(retain_prepared_storage_plan(&json!({
            "deploymentBinary": "/tmp/managed/tofu-db",
            "binary": "/tmp/staged/tofu-db",
            "binarySha256": db_sha,
        })));
        assert!(!retain_prepared_storage_plan(&json!({
            "backend": "sqlite",
            "binary": "/tmp/tofu-sql-authority",
            "binarySha256": db_sha,
        })));
        assert!(!retain_prepared_storage_plan(&json!({
            "binary": "",
            "binarySha256": db_sha,
        })));
        assert!(!retain_prepared_storage_plan(&json!({
            "binary": "/tmp/tofu-db",
            "binarySha256": "not-a-sha256",
        })));

        lock_file.unlock().expect("unlock flock explicitly");
        drop(lock_file);
    }

    #[test]
    fn spawn_launches_verified_server_with_expected_argv_env_and_records_runtime_state() {
        let fx = ScratchManager::new("launch");
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(18765));
        s.state.insert(
            "lastRestart".into(),
            json!({"source": "manual-start", "outcome": "started"}),
        );

        let dump_path = fx.dir.join("spawned-env.txt");
        let script = format!(
            "#!/bin/sh\n\
             printf 'ARGV=%s\\n' \"$*\" > '{dump}.tmp'\n\
             printf 'PORT=%s\\n' \"$PORT\" >> '{dump}.tmp'\n\
             printf 'WORKER=%s\\n' \"$TOFU_SERVER_WORKER\" >> '{dump}.tmp'\n\
             printf 'MANAGED=%s\\n' \"$TOFU_MANAGED_BY\" >> '{dump}.tmp'\n\
             printf 'PROJECT=%s\\n' \"$TOFU_PROJECT_PATH\" >> '{dump}.tmp'\n\
             printf 'DATA=%s\\n' \"$TOFU_DATA_DIR\" >> '{dump}.tmp'\n\
             mv '{dump}.tmp' '{dump}'\n\
             exit 0\n",
            dump = dump_path.display()
        );
        let server = write_stub_server(&fx.dir, "tofu-server", &script);
        let expected_sha = server.sha256.clone();

        let mut env = fx
            .mgr
            .worker_environment(&Env::new(), 18765)
            .expect("compose worker env");
        env.insert("BIND_HOST".into(), "127.0.0.1".into());
        let worker_data_dir = fx.dir.join("selected/data");
        env.insert(
            "TOFU_DATA_DIR".into(),
            worker_data_dir.to_string_lossy().into_owned(),
        );
        let prepared = Prepared {
            environment: env,
            storage_plan: None,
            execution_plan: None,
            server: Some(server),
            runtime: None,
        };
        let res = fx
            .mgr
            .spawn(&mut s, "manual-start", Some(prepared), false, false);
        assert!(res.truthy("ok"), "{res:?}");
        assert!(!res.truthy("alreadyRunning"));
        let pid = res.i64_of("launcherPid").expect("launcherPid returned");
        assert!(pid > 0);
        assert_eq!(s.state["worker"]["pid"], json!(pid));
        assert_eq!(s.state["worker"]["dataDirectory"], json!(worker_data_dir));
        assert!(s.state.obj_of("replacementRetry").is_empty());
        assert_eq!(fx.mgr.worker_data_directory(&s), worker_data_dir);
        assert_eq!(s.state.str_of("observed"), "starting");
        assert_eq!(s.state.str_of("launchSource"), "manual-start");
        assert_eq!(s.state["lastRestart"]["outcome"], "spawned");
        assert_eq!(s.state["lastRestart"]["workerPid"], json!(pid));
        assert_eq!(s.state["workerRuntime"]["implementation"], "rust");
        assert_eq!(s.state["workerRuntime"]["entrypoint"], "tofu-server");
        assert_eq!(s.state["workerRuntime"]["binarySha256"], expected_sha);
        assert_eq!(s.state["workerRuntime"]["sourceRevision"], "rev-test-1");

        // Reap the stub child deterministically so it finishes writing the atomic dump file.
        let mut child = s.worker_process.take().expect("worker_process stored");
        let status = child.wait().expect("reap stub server");
        assert!(status.success(), "stub server exited with {status}");

        let dumped = std::fs::read_to_string(&dump_path).expect("read spawned env dump");
        let lines: Vec<&str> = dumped.lines().collect();
        assert_eq!(lines[0], "ARGV=serve --listen 127.0.0.1:18765");
        assert_eq!(lines[1], "PORT=18765");
        assert_eq!(lines[2], "WORKER=1");
        assert_eq!(lines[3], "MANAGED=supervisor");
        assert_eq!(lines[4], format!("PROJECT={}", fx.mgr.project.display()));
        assert_eq!(lines[5], format!("DATA={}", worker_data_dir.display()));
    }
}
