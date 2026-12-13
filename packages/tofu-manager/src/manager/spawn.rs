//! Serving worker generation spawn and initial front-door attachment.

use super::{merge, obj, value_text, Inner, LifecycleManager, Prepared, SpawnError};
use crate::envpolicy;
use crate::front_door::{self, FrontDoorChild, FrontDoorSpec};
use crate::json::{Object, ObjectExt};
use crate::mlog;
use crate::preparation::{self, Parts};
use crate::procfs::{self, hostname};
use crate::server_binary;
use crate::timing::now;
use serde_json::{json, Value};

impl LifecycleManager {
    // ── spawn ──────────────────────────────────────────────────────────

    pub(super) fn spawn(
        &self,
        s: &mut Inner,
        source: &str,
        prepared: Option<Prepared>,
        reset_failed_storage: bool,
        prepare_engine: bool,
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
        let server_env = Self::server_env(s);
        let port = self.port(s);
        let composition = match self.composition(&server_env, port) {
            Ok(composition) => composition,
            Err(error) => {
                return self.replacement_failed(
                    s,
                    source,
                    &format!("launch environment could not be composed: {error}"),
                    prepared,
                    reset_failed_storage,
                )
            }
        };
        let mut env = prepared
            .as_ref()
            .map(|p| p.environment.clone())
            .unwrap_or_else(|| composition.environment.clone());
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
        let _ = std::fs::create_dir_all(&self.logs_dir);
        self.maintain_process_logs(s, true);
        let _ = std::fs::create_dir_all(&self.data_dir);
        self.disable_legacy_guard();
        let retain_storage = prepared.is_none() && self.storage_retention_active(s);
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
        if prepared.is_none() {
            let parts = if prepare_engine && !retain_storage {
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
        }
        let retry_inputs = prepared.clone();
        let prepared = match prepared {
            Some(prepared) => prepared,
            None => match self.prepare_resident_services(
                &env,
                composition.execution_enabled,
                retain_storage,
                runtime.as_ref(),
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
        let env = match self.ensure_resident_services(s, &prepared, reset_failed_storage) {
            Ok(env) => env,
            Err(SpawnError::StorageLeaseStillHeld(lease)) => {
                let maintenance = lease.str_of("kind") == "offline_maintenance";
                if retry_inputs.is_some() {
                    s.state.insert(
                        "replacementRetry".into(),
                        json!({"source": source, "resetFailed": reset_failed_storage, "failedAt": now(),
                               "error": format!("storage authority lease is still held by pid {}", value_text(lease.get("pid").unwrap_or(&Value::Null)))}),
                    );
                    s.replacement_inputs = retry_inputs;
                }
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
        let mut env = env;
        let front_door_spec =
            match FrontDoorSpec::from_env(&self.project, &self.source_root, port, &env) {
                None => None,
                Some(Ok(spec)) => {
                    front_door::configure_worker_env(&spec, &mut env);
                    Some(spec)
                }
                Some(Err(error)) => {
                    return self.replacement_failed(
                        s,
                        source,
                        &format!("front door configuration invalid: {error}"),
                        retry_inputs,
                        reset_failed_storage,
                    );
                }
            };
        // The serving process is the Rust composition. Python runtime-replica
        // and bytecode-cache preparation belonged to the retired interpreter
        // worker; report that truth instead of preparing a runtime nobody runs.
        s.state.insert("workerBytecodeCache".into(), json!({}));
        let args: Vec<String> = s
            .state
            .get("serverArgs")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(value_text).collect())
            .unwrap_or_default();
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
        let listen = server_binary::listen(
            env.get("BIND_HOST").map(String::as_str),
            self.port(s),
            &args,
        );
        let argv = match server_binary::serve_argv(&listen, &args) {
            Ok(argv) => argv,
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
            .stdin(std::process::Stdio::null())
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
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = match command.spawn() {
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
        s.state.insert(
            "worker".into(),
            json!({"pid": pid, "host": hostname(), "processStartTime": procfs::start_ticks(pid),
                   "processCwd": self.project.to_string_lossy(), "spawnedAt": now()}),
        );
        self.stop_front_door(s);
        if let Some(spec) = front_door_spec {
            match FrontDoorChild::spawn(
                spec,
                &self.project,
                &self.front_door_log,
                front_door::FRONT_DOOR_READY_TIMEOUT_SECS,
            ) {
                Ok(front_door) => {
                    mlog!(
                        Info,
                        "front door spawned pid={} listen={} upstream={} source={source}",
                        front_door.pid,
                        front_door.spec.listen,
                        front_door.spec.upstream
                    );
                    s.state
                        .insert("frontDoor".into(), front_door.state_record());
                    s.front_door = Some(front_door);
                }
                Err(error) => {
                    if let Some(mut child) = s.worker_process.take() {
                        let wpid = child.id() as libc::pid_t;
                        unsafe {
                            libc::killpg(wpid, libc::SIGTERM);
                            libc::kill(wpid, libc::SIGTERM);
                        }
                        let _ = child.wait();
                    }
                    s.state.remove("frontDoor");
                    return self.replacement_failed(
                        s,
                        source,
                        &format!("front door failed to start: {error}"),
                        retry_inputs,
                        reset_failed_storage,
                    );
                }
            }
        }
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
            obj(json!({"workerPid": pid})),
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
