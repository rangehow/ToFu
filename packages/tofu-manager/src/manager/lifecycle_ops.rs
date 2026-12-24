//! Public lifecycle operations (`start`, `stop`, `restart`, `status`) and worker termination.

use super::storage_selection::{
    installation_binding, select_storage, worker_installation_binding, StorageSelection,
};
use super::{
    env_from_value, env_value, merge, obj, value_text, Inner, LifecycleManager, Prepared,
    DEFAULT_WORKER_SHUTDOWN_HARD_SECS, RESTART_IN_PROGRESS, WORKER_TERMINATE_TIMEOUT_MARGIN,
};
use crate::certification;
use crate::envpolicy::{self, Env};
use crate::json::{Object, ObjectExt};
use crate::lockstatus::port_accepts;
use crate::mlog;
use crate::preparation::{self, Parts};
use crate::procfs::{self, hostname};
use crate::resource_policy::{persistent_data_path, Composition};
use crate::server_binary;
use crate::timing::{now, sleep, Deadline};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Default)]
pub(super) struct StartPreparation<'a> {
    pub(super) prepared: Option<Prepared>,
    pub(super) installation_binding: Option<&'a str>,
    pub(super) admitted_storage_selection: Option<&'a Value>,
}

struct BoundInstallLaunch {
    composition: Composition,
    selection: StorageSelection,
    data_directory: PathBuf,
}

const INSTALL_STORAGE_MISMATCH: &str =
    "storage selection differs from the source installation; use the same project storage settings for preparation and launch";

fn start_lock_conflict(directory: &Path, detail: &str) -> Object {
    obj(json!({
        "ok": false, "observed": "conflict", "alreadyRunning": false, "launcherPid": null,
        "message": format!("Cannot start from {} because {detail}", directory.display())
    }))
}

/// The identity of a restart this manager is performing.
///
/// It is published in the state record the engine reads (`lastRestart.restartId`),
/// so an attempt the restart settles names the restart that settled it instead of
/// leaving the settlement to be inferred from process evidence. Unique per
/// restart: the wall clock at request time plus this process.
fn restart_identity(requested_at: f64) -> String {
    format!("restart:{requested_at:.6}:{}", std::process::id())
}

impl LifecycleManager {
    // ── public lifecycle operations ────────────────────────────────────

    /// `_validated_server_environment`: project values, forwarded values, error.
    pub(super) fn validated_server_environment(
        &self,
        s: &Inner,
        server_env: Option<&Object>,
    ) -> (Option<Env>, Env, String) {
        let current_project = self.project_server_env();
        let project_error =
            envpolicy::production_environment_error(&self.project, &current_project);
        if !project_error.is_empty() {
            return (Some(current_project), Env::new(), project_error);
        }
        let (project_environment, candidate) = match server_env {
            None => (None, Self::server_env(s)),
            Some(forwarded) => {
                let unsafe_keys: Vec<&String> = forwarded
                    .keys()
                    .filter(|key| !self.server_env_keys.contains(*key))
                    .collect();
                if !unsafe_keys.is_empty() {
                    let mut names: Vec<String> = unsafe_keys.into_iter().cloned().collect();
                    names.sort();
                    return (
                        None,
                        Env::new(),
                        format!("unsupported serverEnv key(s): {}", names.join(", ")),
                    );
                }
                let mut candidate = current_project.clone();
                for (key, value) in forwarded {
                    if !value.is_null() && !value_text(value).is_empty() {
                        candidate.insert(key.clone(), value_text(value));
                    }
                }
                (Some(current_project), candidate)
            }
        };
        let error =
            envpolicy::production_environment_error(&self.project, &self.effective_env(&candidate));
        (project_environment, candidate, error)
    }

    pub fn start(
        &self,
        server_args: Option<&Value>,
        server_env: Option<&Value>,
        source: &str,
        explicit: bool,
    ) -> Object {
        let mut s = self.lock();
        self.start_locked(
            &mut s,
            server_args,
            server_env,
            source,
            explicit,
            StartPreparation::default(),
        )
    }

    pub(crate) fn start_installation(
        &self,
        server_args: Option<&Value>,
        server_env: Option<&Value>,
        source: &str,
        installation_binding: &str,
    ) -> Object {
        let mut s = self.lock();
        self.start_locked(
            &mut s,
            server_args,
            server_env,
            source,
            true,
            StartPreparation {
                prepared: None,
                installation_binding: Some(installation_binding),
                ..StartPreparation::default()
            },
        )
    }

    pub(super) fn start_locked(
        &self,
        s: &mut Inner,
        server_args: Option<&Value>,
        server_env: Option<&Value>,
        source: &str,
        explicit: bool,
        preparation: StartPreparation<'_>,
    ) -> Object {
        let mut prepared = preparation.prepared;
        if server_args.is_some_and(|args| !args.is_array()) {
            return obj(json!({"ok": false, "message": "serverArgs must be a JSON array"}));
        }
        if server_env.is_some_and(|env| !env.is_object()) {
            return obj(json!({"ok": false, "message": "serverEnv must be a JSON object"}));
        }
        let (project_environment, forwarded, environment_error) =
            self.validated_server_environment(s, server_env.and_then(Value::as_object));
        if !environment_error.is_empty() {
            return obj(json!({"ok": false, "message": environment_error}));
        }
        let current_data_dir = self.worker_data_directory(s);
        let status = crate::lockstatus::read_lock_status(&self.project, &current_data_dir);
        let worker_running = status.truthy("running");
        if !worker_running {
            let foreign_owner = Self::foreign_owner(s, &status);
            if !foreign_owner.is_empty() {
                return start_lock_conflict(&current_data_dir, &foreign_owner);
            }
        }
        let launcher_alive = !worker_running && Self::launcher_is_alive(s);
        let mut bound_install = None;
        let mut installation_worker_selection = None;
        if let Some(expected) = preparation.installation_binding {
            if worker_running || launcher_alive {
                let worker = Self::worker(s);
                let locked_worker_matches =
                    !worker_running || worker.get("pid") == status.get("pid");
                installation_worker_selection =
                    self.installation_worker_selection(s, &worker, expected);
                if !locked_worker_matches || installation_worker_selection.is_none() {
                    return obj(json!({"ok": false, "message": INSTALL_STORAGE_MISMATCH}));
                }
            } else {
                match self.bind_install_launch(&forwarded, self.port(s), expected) {
                    Ok(launch) => bound_install = Some(launch),
                    Err(error) => return obj(json!({"ok": false, "message": error})),
                }
            }
        }
        if worker_running {
            let identity_error = self.identity_error(s, &status);
            if identity_error.is_none() {
                self.reconcile_live_worker_port(s, &status);
            }
            let (conflict, foreign) = self.port_conflict(s, &status);
            if identity_error.is_some() || conflict {
                let error = identity_error.unwrap_or_else(|| {
                    format!("port {} also owned by pid(s) {:?}", self.port(s), foreign)
                });
                Self::set_observed(s, "conflict", &error);
                self.save_logged(s);
                return merge(
                    obj(
                        json!({"ok": false, "alreadyRunning": false, "launcherPid": null, "message": error}),
                    ),
                    self.status_locked(s, false),
                );
            }
            s.state.insert("desired".into(), json!("running"));
            if explicit {
                Self::clear_failure_budget(s);
            }
            let launch_source = if s.state.str_of("launchSource").is_empty() {
                "adopted".to_owned()
            } else {
                s.state.str_of("launchSource").to_owned()
            };
            Self::remember_worker(s, &status, &launch_source);
            Self::remember_installation_worker_selection(s, installation_worker_selection);
            let observed = if port_accepts(self.port(s)) {
                "running"
            } else {
                "starting"
            };
            Self::set_observed(s, observed, "");
            self.disable_legacy_guard();
            self.save_logged(s);
            let supplied = server_args
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
                || server_env
                    .and_then(Value::as_object)
                    .is_some_and(|e| !e.is_empty());
            let message = if supplied {
                "already running; supplied server options were ignored"
            } else {
                "already running"
            };
            return merge(
                obj(
                    json!({"ok": true, "alreadyRunning": true, "launcherPid": status.get("pid"), "message": message}),
                ),
                self.status_locked(s, false),
            );
        }
        let launch_data_dir = if launcher_alive {
            current_data_dir
        } else if let Some(launch) = &bound_install {
            launch.data_directory.clone()
        } else if let Some(prepared) = &prepared {
            persistent_data_path(&self.project, &prepared.environment)
        } else if explicit || server_env.is_some() {
            crate::datapaths::storage_data_directory(&self.project, &forwarded)
        } else {
            current_data_dir
        };
        let status = crate::lockstatus::read_lock_status(&self.project, &launch_data_dir);
        let foreign_owner = Self::foreign_owner(s, &status);
        if !foreign_owner.is_empty() {
            return start_lock_conflict(&launch_data_dir, &foreign_owner);
        }
        if let Some(pid) = status.i64_of("pid").filter(|_| status.truthy("running")) {
            if !launcher_alive || Some(pid) != Self::worker(s).i64_of("pid") {
                return start_lock_conflict(
                    &launch_data_dir,
                    &format!("pid {pid} already holds the instance lock"),
                );
            }
            if let Some(error) = self.identity_error(s, &status) {
                return start_lock_conflict(&launch_data_dir, &error);
            }
        }

        // A recorded launcher owns the admitted settings before it publishes
        // its lock. Validate and stage settings only for a new launch.
        let mut cold_launch = None;
        if !launcher_alive {
            let args = if let Some(args) = server_args.and_then(Value::as_array) {
                let cleaned: Vec<String> = args.iter().map(value_text).collect();
                if cleaned.len() > 32 || cleaned.iter().any(|arg| arg.len() > 4096) {
                    return obj(json!({"ok": false, "message": "serverArgs exceeds safety limit"}));
                }
                cleaned
            } else {
                Self::server_args(s)
            };
            let settings_supplied = server_args.is_some() || server_env.is_some();
            let port = if settings_supplied {
                envpolicy::server_port(&args, &self.effective_env(&forwarded))
            } else {
                self.port(s)
            };
            if prepared.is_none() {
                let (composition, selection) = if let Some(mut launch) = bound_install {
                    if !forwarded.contains_key("PORT") {
                        launch
                            .composition
                            .environment
                            .insert("PORT".into(), port.to_string());
                    }
                    (launch.composition, Some(launch.selection))
                } else {
                    let mut environment = forwarded.clone();
                    environment.insert(
                        "TOFU_DATA_DIR".into(),
                        launch_data_dir.to_string_lossy().into_owned(),
                    );
                    match self.composition(&environment, port) {
                        Ok(composition) => (composition, None),
                        Err(error) => return obj(json!({"ok": false, "message": error})),
                    }
                };
                let argv = match server_binary::worker_argv(&composition.environment, port, &args) {
                    Ok(argv) => argv,
                    Err(error) => return obj(json!({"ok": false, "message": error})),
                };
                cold_launch = Some((composition, argv, selection));
            }
            if server_args.is_some() {
                s.state.insert("serverArgs".into(), json!(args));
            }
            if server_env.is_some() {
                Self::set_server_environment(
                    s,
                    project_environment.unwrap_or_default(),
                    &forwarded,
                );
            }
            if settings_supplied {
                s.state.insert("port".into(), json!(port));
            }
        }
        let (conflict, foreign) = self.port_conflict(s, &status);
        if conflict {
            s.state.insert("desired".into(), json!("running"));
            let owner = if foreign.is_empty() {
                "an unknown process".to_owned()
            } else {
                format!("pid(s) {foreign:?}")
            };
            let message = format!("port {} owned by {owner}", self.port(s));
            Self::set_observed(s, "conflict", &message);
            self.save_logged(s);
            return merge(
                obj(
                    json!({"ok": false, "alreadyRunning": false, "launcherPid": null, "message": message}),
                ),
                self.status_locked(s, false),
            );
        }
        s.state.insert("desired".into(), json!("running"));
        if !launcher_alive {
            self.settle_departed_worker(s);
        }
        if launcher_alive {
            if explicit {
                Self::clear_failure_budget(s);
            }
            Self::remember_installation_worker_selection(s, installation_worker_selection);
            Self::set_observed(s, "starting", "");
            self.save_logged(s);
            let pid = Self::worker(s).get("pid").cloned().unwrap_or(Value::Null);
            return merge(
                obj(
                    json!({"ok": true, "alreadyRunning": true, "launcherPid": pid, "message": "startup already in progress"}),
                ),
                self.status_locked(s, false),
            );
        }
        let expected = preparation.admitted_storage_selection.or_else(|| {
            if explicit {
                None
            } else {
                Self::storage_selection_for_recovery(s)
            }
        });
        let select = |environment: &mut Env| {
            if explicit {
                self.prepare_storage_selection(environment, expected)
            } else {
                self.verify_recovery_storage_selection(environment, expected)
            }
        };
        let (selection, launch) = if let Some(prepared) = &mut prepared {
            (select(&mut prepared.environment), None)
        } else {
            let (mut composition, argv, selection) =
                cold_launch.expect("a new start without prepared inputs has a cold launch");
            let selection = selection.map_or_else(|| select(&mut composition.environment), Ok);
            (selection, Some((composition, argv)))
        };
        let selection = match selection {
            Ok(selection) => selection,
            Err(error) => return self.refuse_recovery_storage_selection(s, source, &error),
        };
        if explicit {
            Self::clear_failure_budget(s);
        }
        Self::remember_replacement_data_directory(s, &launch_data_dir);
        Self::remember_replacement_storage_selection(
            s,
            &selection.fingerprint,
            Some(selection.local_lease),
        );
        if selection.local_lease {
            let lease = self.wait_for_stopped_sidecar_release_at(&launch_data_dir);
            if self.storage_lease_blocks_worker(&lease) {
                Self::remember_blocked_replacement(s, source, &lease, prepared, explicit);
                let maintenance = self.defer_for_storage_lease(s, &lease, "");
                return merge(
                    obj(
                        json!({"ok": maintenance, "alreadyRunning": false, "launcherPid": null,
                               "waitingForMaintenance": maintenance, "blockedByStorageLease": true,
                               "message": Self::storage_blocker_message(&lease)}),
                    ),
                    self.status_locked(s, false),
                );
            }
        }
        let prepare_engine = explicit && prepared.is_none();
        self.spawn_with_composition(s, source, prepared, explicit, prepare_engine, launch)
    }

    fn bind_install_launch(
        &self,
        forwarded: &Env,
        port: u16,
        expected: &str,
    ) -> Result<BoundInstallLaunch, String> {
        let mut composition = self.composition(forwarded, port)?;
        let data_directory = persistent_data_path(&self.project, &composition.environment);
        let selection = select_storage(&self.project, &mut composition.environment)?;
        if installation_binding(&data_directory, &selection.fingerprint) != expected {
            return Err(INSTALL_STORAGE_MISMATCH.into());
        }
        Ok(BoundInstallLaunch {
            composition,
            selection,
            data_directory,
        })
    }

    fn set_server_environment(s: &mut Inner, project: Env, forwarded: &Env) {
        s.project_env = project;
        s.state.insert("serverEnv".into(), env_value(forwarded));
        let overrides = envpolicy::operator_overrides(forwarded, &s.project_env);
        s.state
            .insert("serverEnvOverrides".into(), env_value(&overrides));
        s.state.insert("environmentQuarantine".into(), json!({}));
    }

    pub(super) fn refresh_port(&self, s: &mut Inner) {
        let args = Self::server_args(s);
        let env = self.effective_env(&Self::server_env(s));
        s.state
            .insert("port".into(), json!(envpolicy::server_port(&args, &env)));
    }

    pub(super) fn worker_shutdown_hard_seconds(&self, s: &Inner) -> f64 {
        let server_env = Self::server_env(s);
        // Match tofu-server's parse_shutdown_budget_secs before adding the
        // termination margin. A NaN timeout would expire immediately.
        [
            server_env
                .get("TOFU_SHUTDOWN_HARD_SECS")
                .cloned()
                .unwrap_or_default(),
            std::env::var("TOFU_SHUTDOWN_HARD_SECS").unwrap_or_default(),
            s.project_env
                .get("TOFU_SHUTDOWN_HARD_SECS")
                .cloned()
                .unwrap_or_default(),
        ]
        .into_iter()
        .find(|value| !value.is_empty())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_WORKER_SHUTDOWN_HARD_SECS)
        .clamp(5.0, 300.0)
    }

    pub(super) fn log_terminated_worker_exit(status: &Object, elapsed: f64) -> String {
        let pid = status.i64_of("pid").unwrap_or(0);
        let observation =
            procfs::exit_observation(pid, status.i64_of("processStartTime").unwrap_or(0));
        if observation.get("exitCode") == Some(&json!(0)) {
            mlog!(
                Info,
                "worker pid={pid} exited cleanly {elapsed:.1}s after SIGTERM"
            );
            return "stopped cleanly".into();
        }
        if observation.is_empty() {
            mlog!(
                Info,
                "worker pid={pid} exited {elapsed:.1}s after SIGTERM; exit status unavailable (not an unreaped child of this Supervisor)"
            );
            return "stopped; exit status unavailable".into();
        }
        let outcome = match observation.get("exitCode") {
            Some(code) if !code.is_null() => format!("exit code {code}"),
            _ => format!(
                "signal {}",
                if observation.str_of("signalName").is_empty() {
                    value_text(&observation["signal"])
                } else {
                    observation.str_of("signalName").to_owned()
                }
            ),
        };
        mlog!(
            Warning,
            "worker pid={pid} exited {elapsed:.1}s after SIGTERM with {outcome}; its graceful shutdown did not complete cleanly"
        );
        format!("stopped with {outcome}")
    }

    pub(super) fn terminate(
        &self,
        s: &Inner,
        status: &Object,
        shutdown_hard_seconds: f64,
    ) -> (bool, bool, String) {
        let timeout = shutdown_hard_seconds + WORKER_TERMINATE_TIMEOUT_MARGIN;
        let Some(pid) = status.i64_of("pid").filter(|_| status.truthy("running")) else {
            return (true, false, "nothing running".into());
        };
        if let Some(error) = self.identity_error(s, status) {
            return (false, false, error);
        }
        #[cfg(unix)]
        {
            if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return (true, false, "already stopped".into());
                }
                return (false, false, format!("SIGTERM failed: {error}"));
            }
            let started = Instant::now();
            mlog!(
                Info,
                "worker pid={pid} SIGTERM sent; waiting up to {timeout:.1}s for graceful shutdown"
            );
            let deadline = Deadline::after(timeout);
            while !deadline.expired() {
                if !procfs::pid_is_alive(pid) {
                    return (
                        true,
                        false,
                        Self::log_terminated_worker_exit(status, started.elapsed().as_secs_f64()),
                    );
                }
                sleep(0.2);
            }
            mlog!(
                Warning,
                "worker pid={pid} still alive {:.1}s after SIGTERM; escalating to SIGKILL (worker shutdown sequence was pre-empted)",
                started.elapsed().as_secs_f64()
            );
            if unsafe { libc::kill(pid as i32, libc::SIGKILL) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return (true, false, "stopped cleanly".into());
                }
                return (false, false, format!("SIGKILL failed: {error}"));
            }
            let deadline = Deadline::after(2.0);
            while !deadline.expired() {
                if !procfs::pid_is_alive(pid) {
                    mlog!(
                        Info,
                        "worker pid={pid} exited after SIGKILL ({:.1}s after SIGTERM)",
                        started.elapsed().as_secs_f64()
                    );
                    return (true, true, "stopped with SIGKILL".into());
                }
                sleep(0.1);
            }
            (false, true, format!("pid {pid} survived SIGKILL"))
        }
        #[cfg(windows)]
        {
            if !procfs::pid_is_alive(pid) {
                return (true, false, "already stopped".into());
            }
            let started = Instant::now();
            // Closing the supervised worker's stdin pipe delivers a graceful
            // shutdown signal to `tofu-server` without requiring a console.
            let signaled = {
                let mut guard = self
                    .worker_control
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|(held_pid, _)| *held_pid == pid) {
                    *guard = None;
                    true
                } else {
                    false
                }
            };
            if signaled {
                mlog!(
                    Info,
                    "worker pid={pid} control pipe closed; waiting up to {timeout:.1}s for graceful shutdown"
                );
                let deadline = Deadline::after(timeout);
                while !deadline.expired() {
                    if !procfs::pid_is_alive(pid) {
                        return (
                            true,
                            false,
                            Self::log_terminated_worker_exit(
                                status,
                                started.elapsed().as_secs_f64(),
                            ),
                        );
                    }
                    sleep(0.2);
                }
                mlog!(
                    Warning,
                    "worker pid={pid} still alive {:.1}s after graceful close; terminating process",
                    started.elapsed().as_secs_f64()
                );
            }
            if !crate::win32::terminate_pid(pid as u32, 1) && !procfs::pid_is_alive(pid) {
                return (true, false, "stopped cleanly".into());
            }
            let deadline = Deadline::after(2.0);
            while !deadline.expired() {
                if !procfs::pid_is_alive(pid) {
                    mlog!(
                        Info,
                        "worker pid={pid} terminated ({:.1}s elapsed)",
                        started.elapsed().as_secs_f64()
                    );
                    return (true, true, "terminated".into());
                }
                sleep(0.1);
            }
            (false, true, format!("pid {pid} survived TerminateProcess"))
        }
    }

    pub fn stop(&self, source: &str) -> Object {
        let mut s = self.lock();
        let drain = self.worker_drain(&s);
        self.stop_locked(&mut s, source, false, drain)
    }

    pub(super) fn stop_locked(
        &self,
        s: &mut Inner,
        source: &str,
        keep_desired_running: bool,
        drain: (Object, f64),
    ) -> Object {
        self.stop_with_settings(s, source, keep_desired_running, drain, |_| {})
    }

    fn stop_with_settings(
        &self,
        s: &mut Inner,
        source: &str,
        keep_desired_running: bool,
        (mut status, shutdown_hard_seconds): (Object, f64),
        configure: impl FnOnce(&mut Inner),
    ) -> Object {
        let foreign_owner = if status.truthy("running") {
            String::new()
        } else {
            Self::foreign_owner(s, &status)
        };
        if !foreign_owner.is_empty() {
            Self::set_observed(s, "conflict", &foreign_owner);
            return merge(
                obj(
                    json!({"ok": false, "wasRunning": false, "exitCode": 1, "message": foreign_owner}),
                ),
                self.status_locked(s, false),
            );
        }
        if !status.truthy("running") {
            if let Some(remembered) = self.remembered_worker_status(s) {
                status = remembered;
            }
        }
        let was_running = status.truthy("running");
        if !was_running {
            self.settle_departed_worker(s);
        }
        let (desired, planned_reason, recovery) = if keep_desired_running {
            ("running", "restart", "manager-restart")
        } else {
            ("stopped", "manual", "")
        };
        let commit = self.persist_stop_intent(s, &status, planned_reason, recovery, |s| {
            if was_running {
                Self::remember_worker(s, &status, "");
            }
            configure(s);
            s.state.insert("desired".into(), json!(desired));
            s.state.insert("launchSource".into(), json!(source));
            if !keep_desired_running {
                s.state.insert("storageBlocker".into(), json!({}));
                s.state.insert("replacementRetry".into(), json!({}));
            }
        });
        if let Err(message) = commit {
            return merge(
                obj(
                    json!({"ok": false, "wasRunning": was_running, "exitCode": 1,
                           "stage": "state persistence", "message": message}),
                ),
                self.status_locked(s, false),
            );
        }
        if !keep_desired_running {
            s.replacement_inputs = None;
        }
        self.disable_legacy_guard();
        let (mut ok, killed, mut message) = self.terminate(s, &status, shutdown_hard_seconds);
        if ok && !keep_desired_running {
            if let Err(error) = self.stop_resident_services(s) {
                ok = false;
                message = format!("resident service shutdown incomplete: {error}");
            }
        }
        if ok {
            if was_running {
                let pid = status.i64_of("pid");
                let key = format!(
                    "manager:{}:{:.6}:{planned_reason}",
                    pid.map(|p| p.to_string()).unwrap_or_default(),
                    now()
                );
                self.record_planned_exit(s, planned_reason, pid, &key, recovery, None);
            }
            s.state.insert("storageBlocker".into(), json!({}));
            Self::set_observed(s, "stopped", "");
            s.state.insert("lastError".into(), json!(""));
        } else {
            s.state.insert("pendingWorkerExitIntent".into(), json!({}));
            Self::set_observed(s, "conflict", &message);
        }
        self.save_logged(s);
        let exit_code = if killed && ok {
            2
        } else if ok {
            0
        } else {
            1
        };
        merge(
            obj(
                json!({"ok": ok, "wasRunning": was_running, "exitCode": exit_code, "message": message}),
            ),
            self.status_locked(s, false),
        )
    }

    /// Publish the exit intent and any launch settings before signaling the worker.
    pub(super) fn persist_stop_intent(
        &self,
        s: &mut Inner,
        status: &Object,
        reason: &str,
        recovery: &str,
        configure: impl FnOnce(&mut Inner),
    ) -> Result<(), String> {
        let previous_state = s.state.clone();
        let previous_project_env = s.project_env.clone();
        configure(s);
        let running = status.truthy("running");
        let intent = if running {
            json!({"pid": status.get("pid"), "host": hostname(), "reason": reason,
                   "requestedAt": now(), "recoverySource": recovery})
        } else {
            json!({})
        };
        s.state.insert("pendingWorkerExitIntent".into(), intent);
        Self::set_observed(s, if running { "stopping" } else { "stopped" }, "");
        if let Err(error) = self.save(s) {
            s.state = previous_state;
            s.project_env = previous_project_env;
            let message = format!(
                "could not persist the stop intent to {}: {error}",
                self.state_path.display()
            );
            mlog!(Error, "{message}");
            return Err(message);
        }
        Ok(())
    }

    pub(super) fn worker_drain(&self, s: &Inner) -> (Object, f64) {
        (self.lock_status(s), self.worker_shutdown_hard_seconds(s))
    }

    // Stop persists replacement settings for recovery. Bind the lock and
    // shutdown budget to the worker that will actually receive the signal.
    pub(super) fn prepare_restart_drain(
        &self,
        s: &Inner,
        target: &Path,
    ) -> Result<(Object, f64), String> {
        let outgoing = self.worker_data_directory(s);
        let status = crate::lockstatus::read_lock_status(&self.project, &outgoing);
        if !status.truthy("running") {
            let foreign = Self::foreign_owner(s, &status);
            if !foreign.is_empty() {
                return Err(foreign);
            }
        }
        if target != outgoing {
            let lock = crate::lockstatus::read_lock_status(&self.project, target);
            let foreign = Self::foreign_owner(s, &lock);
            if !foreign.is_empty() {
                return Err(foreign);
            }
            if lock.truthy("running") {
                return Err("The replacement data directory already has a running worker".into());
            }
        }
        Ok((status, self.worker_shutdown_hard_seconds(s)))
    }

    /// Replace the application; storage follows only a prepared engine.
    ///
    /// Every refusal is decided before the old worker stops (the commit
    /// point); afterwards the manager always drives a replacement to serving.
    pub fn restart(
        &self,
        server_args: Option<&Value>,
        server_env: Option<&Value>,
        source: &str,
        requested_at: Option<f64>,
        engine_override: Option<&Value>,
    ) -> Object {
        self.restart_with_expected_and_quiesce(
            server_args,
            server_env,
            source,
            requested_at,
            engine_override,
            None,
            None,
        )
    }

    /// The active restart record when a restart is already in progress.
    ///
    /// Concurrent `/restart` callers answer `409` with this identity instead of
    /// starting a second restart or refusing with only prose: one restart owns
    /// the publish/re-exec/restart transition at a time, and every waiter can
    /// name which one it collided with.
    pub fn active_restart(&self) -> Option<Value> {
        let s = self.lock();
        let record = s.state.obj_of("lastRestart");
        RESTART_IN_PROGRESS
            .contains(&record.str_of("outcome"))
            .then_some(Value::Object(record))
    }

    fn busy_restart_refusal(&self) -> Object {
        let active = self.active_restart().unwrap_or(Value::Null);
        let restart_id = active
            .get("restartId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let message = if restart_id.is_empty() {
            "A worker restart is already in progress; wait for it to finish before retrying."
                .to_owned()
        } else {
            format!(
                "A worker restart is already in progress (restartId={restart_id}); wait for it to finish before retrying."
            )
        };
        mlog!(Warning, "{message}");
        obj(json!({
            "ok": false,
            "busy": true,
            "message": message,
            "activeRestartId": restart_id,
            "lastRestart": active,
        }))
    }

    /// Verify a pinned release request WITHOUT waiting for quiescence or
    /// stopping the serving worker: a digest/manifest/sibling mismatch refuses
    /// before the restart hold and the drain, never after a 120 s wait.
    pub fn precheck_pinned_restart(&self, expected_sha: &str) -> Result<(), String> {
        if !certification::is_sha256(expected_sha) {
            return Err("expectedBinarySha256 must be a lowercase SHA-256 digest".to_owned());
        }
        crate::runtime_binaries::prepare_pinned_release(&self.project, expected_sha).map(|_| ())
    }

    /// Refuse a restart before any drain/quiescence wait when its request cannot
    /// be served (for example a pinned-release digest mismatch): the serving
    /// worker is retained and the refusal names the stage and the reason.
    pub fn refuse_restart_precheck(&self, source: &str, stage: &str, message: &str) -> Object {
        let mut s = self.lock();
        s.state.insert(
            "lastRestart".into(),
            json!({"source": source, "outcome": "started",
                   "restartId": restart_identity(now()), "cause": "restart",
                   "startedAt": now(), "requestedAt": now(), "uncleanCloses": [],
                   "preparation": {"phase": stage, "elapsedSeconds": 0, "updatedAt": now()}}),
        );
        let mut refusal = self.refuse_restart(&mut s, stage, message, Object::new());
        refusal.insert("lastRestart".into(), json!(s.state.obj_of("lastRestart")));
        refusal
    }

    /// Persist the trigger-quiescence decision beside the restart record so a
    /// restart that force-settled live attempts (or proceeded unobserved) is
    /// readable after the fact from the durable state, not only from one HTTP
    /// response body.
    pub fn record_restart_quiescence(&self, quiesce: Value) {
        let mut s = self.lock();
        if let Some(Value::Object(record)) = s.state.get_mut("lastRestart") {
            record.insert("triggerQuiesce".into(), quiesce);
            self.save_logged(&mut s);
        }
    }

    /// Restart onto a published release pinned by `expected_binary_sha256`.
    ///
    /// A pinned restart resolves `data/releases/current` once, verifies the
    /// exact server digest, manifest and sibling binaries without consulting
    /// checkout HEAD or invoking cargo, and refuses frontend drift before the
    /// live worker is stopped.
    pub fn restart_with_expected(
        &self,
        server_args: Option<&Value>,
        server_env: Option<&Value>,
        source: &str,
        requested_at: Option<f64>,
        engine_override: Option<&Value>,
        expected_binary_sha256: Option<&str>,
    ) -> Object {
        self.restart_with_expected_and_quiesce(
            server_args,
            server_env,
            source,
            requested_at,
            engine_override,
            expected_binary_sha256,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn restart_with_expected_and_quiesce(
        &self,
        server_args: Option<&Value>,
        server_env: Option<&Value>,
        source: &str,
        requested_at: Option<f64>,
        engine_override: Option<&Value>,
        expected_binary_sha256: Option<&str>,
        trigger_quiesce: Option<Value>,
    ) -> Object {
        let Some(_preparation) =
            self.try_acquire_restart_preparation(expected_binary_sha256.is_some())
        else {
            return self.busy_restart_refusal();
        };
        let started = Instant::now();
        let (launch_env, preparation_args, configuration) = {
            let mut s = self.lock();
            s.trace_requested_at = requested_at;
            s.state.insert(
                "lastRestart".into(),
                json!({"source": source, "outcome": "started",
                       // The identity of the restart in progress. It is persisted
                       // here (below, before the old worker is stopped) because
                       // this is the manager's own restart record: the engine this
                       // restart stops reads it from `data/server-manager-state.json`
                       // beside its `--state-file` and names it in every attempt the
                       // stop settles (`tofu_core_rs::engine::stop_attribution`), so
                       // a Worker's record says which restart ended it instead of
                       // leaving the settlement to be guessed from process evidence.
                       // The engine only accepts it while `outcome` is one of
                       // `RESTART_IN_PROGRESS`.",
                       "restartId": restart_identity(now()),
                       "cause": "restart", "startedAt": now(),
                       "requestedAt": requested_at.unwrap_or_else(now), "uncleanCloses": [],
                       "preparation": {"phase": "checking", "elapsedSeconds": 0, "updatedAt": now()}}),
            );
            if let Some(quiesce) = trigger_quiesce.clone() {
                if let Some(Value::Object(record)) = s.state.get_mut("lastRestart") {
                    record.insert("triggerQuiesce".into(), quiesce);
                }
            }
            if server_args.is_some_and(|args| !args.is_array()) {
                return self.refuse_restart(
                    &mut s,
                    "validation",
                    "serverArgs must be a JSON array",
                    Object::new(),
                );
            }
            if let Some(raw) = expected_binary_sha256 {
                if !certification::is_sha256(raw) {
                    return self.refuse_restart(
                        &mut s,
                        "validation",
                        "expectedBinarySha256 must be a lowercase SHA-256 digest",
                        Object::new(),
                    );
                }
            }
            if server_env.is_some_and(|env| !env.is_object()) {
                return self.refuse_restart(
                    &mut s,
                    "validation",
                    "serverEnv must be a JSON object",
                    Object::new(),
                );
            }
            if server_args.is_none() && server_env.is_none() {
                let live = self.lock_status(&s);
                if live.truthy("running") && self.identity_error(&s, &live).is_none() {
                    self.reconcile_live_worker_port(&mut s, &live);
                }
            }
            let forwarded_value: Value = match server_env {
                Some(env) => env.clone(),
                None => {
                    let mut env = self.project_server_env();
                    env.extend(env_from_value(s.state.get("serverEnvOverrides")));
                    env_value(&env)
                }
            };
            let launch_args: Vec<String> = match server_args {
                Some(args) => args
                    .as_array()
                    .map(|items| items.iter().map(value_text).collect())
                    .unwrap_or_default(),
                None => s
                    .state
                    .get("serverArgs")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().map(value_text).collect())
                    .unwrap_or_default(),
            };
            if launch_args.len() > 32 || launch_args.iter().any(|arg| arg.len() > 4096) {
                return self.refuse_restart(
                    &mut s,
                    "validation",
                    "serverArgs exceeds safety limit",
                    Object::new(),
                );
            }
            let (project_environment, forwarded, environment_error) =
                self.validated_server_environment(&s, forwarded_value.as_object());
            if !environment_error.is_empty() {
                return self.refuse_restart(
                    &mut s,
                    "validation",
                    &environment_error,
                    Object::new(),
                );
            }
            let launch_port = if server_args.is_some() || server_env.is_some() {
                envpolicy::server_port(&launch_args, &self.effective_env(&forwarded))
            } else {
                self.port(&s)
            };
            (
                (forwarded, project_environment, launch_port),
                launch_args,
                self.restart_configuration(&s),
            )
        };
        let (forwarded, project_environment, launch_port) = launch_env;
        let validated_override = match engine_override {
            None => None,
            Some(payload) => match certification::parse_engine_override(payload) {
                Ok(payload) => Some(payload),
                Err(error) => {
                    let mut s = self.lock();
                    return self.refuse_restart(
                        &mut s,
                        "validation",
                        &format!("the uncertified engine override is malformed: {error}"),
                        Object::new(),
                    );
                }
            },
        };
        let composition = match self.composition(&forwarded, launch_port) {
            Ok(composition) => composition,
            Err(error) => {
                let mut s = self.lock();
                return self.refuse_restart(
                    &mut s,
                    "validation",
                    &format!("launch environment could not be composed: {error}"),
                    Object::new(),
                );
            }
        };
        // Retrying the same invalid command after draining cannot recover.
        if let Err(error) =
            server_binary::worker_argv(&composition.environment, launch_port, &preparation_args)
        {
            return self.refuse_restart(&mut self.lock(), "validation", &error, Object::new());
        }
        let mut preparation_environment = composition.environment;
        let storage_selection =
            match self.prepare_storage_selection(&mut preparation_environment, None) {
                Ok(selection) => selection,
                Err(error) => {
                    return self.refuse_restart(
                        &mut self.lock(),
                        "storage selection",
                        &error,
                        Object::new(),
                    )
                }
            };
        let admitted_storage_selection = json!(storage_selection.fingerprint);
        let operation = format!("manager {source} before shutdown");
        let preparation_started = Instant::now();
        self.record_restart_preparation("compiling", started);
        let runtime_result = match expected_binary_sha256 {
            Some(expected_sha) => {
                crate::runtime_binaries::prepare_pinned_release(&self.project, expected_sha)
            }
            None => crate::runtime_binaries::prepare(
                &self.project,
                &self.source_root,
                &preparation_environment,
            ),
        };
        let runtime = match runtime_result {
            Ok(runtime) => runtime,
            Err(error) => {
                return self.refuse_restart(
                    &mut self.lock(),
                    "server preparation",
                    &error,
                    Object::new(),
                );
            }
        };
        preparation_environment = runtime.apply(&preparation_environment);
        let server = runtime.server.clone();
        let server_prepared = Instant::now();
        self.record_restart_preparation("validating", started);
        let mut retention_reason = String::new();
        let engine = preparation::run_frontend_preflight(
            &self.project,
            &self.source_root,
            &mut preparation_environment,
            &operation,
            Parts::StorageEngine,
            validated_override.as_ref(),
        );
        let engine_decision = engine.engine_decision.clone();
        if !engine.ready {
            if engine_decision.str_of("decision") == "refused" || validated_override.is_some() {
                let message = if engine_decision.str_of("message").is_empty() {
                    engine.error.clone()
                } else {
                    engine_decision.str_of("message").to_owned()
                };
                return self.refuse_restart(
                    &mut self.lock(),
                    "storage engine",
                    &message,
                    obj(json!({"engineDecision": engine_decision})),
                );
            }
            retention_reason = format!("storage engine preparation failed: {}", engine.error)
                .chars()
                .take(1000)
                .collect();
        }
        let engine_prepared = Instant::now();
        let mut prepared = match self.prepare_resident_services(
            &preparation_environment,
            composition.execution_enabled,
            !retention_reason.is_empty(),
            Some(&runtime),
            Some(&engine),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                let mut s = self.lock();
                if !engine.ready {
                    return self.refuse_restart(
                        &mut s,
                        "storage engine preparation",
                        &format!("{}\n{error}", engine.error),
                        Object::new(),
                    );
                }
                return self.refuse_restart(
                    &mut s,
                    "resident preparation",
                    &format!("resident service preparation failed before shutdown: {error}"),
                    Object::new(),
                );
            }
        };
        if !retention_reason.is_empty() {
            mlog!(Warning, "storage engine preparation failed. Retaining the serving storage host while replacing the application: {}", engine.error);
        }
        let resident_prepared = Instant::now();
        prepared.server = Some(server.clone());
        prepared.runtime = Some(runtime.clone());
        mlog!(
            Info,
            "runtime generation {} selected (source={}, server={}, engine={}, sqlAuthority={}, storageEngine={})",
            runtime.generation,
            runtime.source_revision.as_deref().unwrap_or("pinned"),
            server.sha256,
            runtime.engine.sha256,
            runtime
                .sql_authority
                .as_ref()
                .map(|sql| sql.sha256.as_str())
                .unwrap_or("none"),
            prepared
                .storage_plan
                .as_ref()
                .and_then(|plan| plan.get("binarySha256"))
                .and_then(Value::as_str)
                .unwrap_or("retained"),
        );
        if retention_reason.is_empty() {
            if let Err(error) = self
                .storage
                .probe_generation(prepared.storage_plan.as_ref(), &prepared.environment)
            {
                let mut s = self.lock();
                return self.refuse_restart(
                    &mut s,
                    "storage probe",
                    &format!("the new storage engine did not start and answer on a disposable authority before shutdown: {error}"),
                    Object::new(),
                );
            }
        }
        let probe_prepared = Instant::now();
        self.record_restart_preparation("frontend", started);
        // Frontend publication goes last, after every other preparation
        // that can refuse the restart: publishing earlier would serve
        // the new bundle against the still-serving old worker for the
        // whole preparation window (and indefinitely if a later stage
        // refused). Here the skew window is only verify/persist/stop.
        let mut frontend_error = None;
        if expected_binary_sha256.is_some() {
            match Self::pinned_frontend_gate(&self.project, &runtime, &preparation_environment) {
                Ok(Some(detail)) => mlog!(Info, "{detail}"),
                Ok(None) => {
                    let frontend = preparation::run_frontend_preflight(
                        &self.project,
                        &self.source_root,
                        &mut preparation_environment,
                        &operation,
                        Parts::Frontend,
                        None,
                    );
                    if !frontend.ready {
                        frontend_error = Some(frontend.error);
                    }
                }
                Err(error) => frontend_error = Some(error),
            }
        } else {
            let frontend = preparation::run_frontend_preflight(
                &self.project,
                &self.source_root,
                &mut preparation_environment,
                &operation,
                Parts::Frontend,
                None,
            );
            if !frontend.ready {
                frontend_error = Some(frontend.error);
            }
        }
        let frontend_prepared = Instant::now();
        if let Some(error) = frontend_error {
            let mut s = self.lock();
            return self.refuse_restart(&mut s, "frontend preparation", &error, Object::new());
        }
        let mut s = self.lock();
        if configuration != self.restart_configuration(&s) {
            return self.refuse_restart(
                &mut s,
                "preparation",
                "Worker lifecycle changed during restart preparation; retry against current state.",
                Object::new(),
            );
        }
        if let Err(error) = self
            .prepare_storage_selection(&mut prepared.environment, Some(&admitted_storage_selection))
        {
            return self.refuse_restart(&mut s, "storage selection", &error, Object::new());
        }
        let mut refusal =
            envpolicy::production_environment_error(&self.project, &prepared.environment);
        if refusal.is_empty() {
            refusal = self.resident_replacement_refusal(&prepared);
        }
        if !refusal.is_empty() {
            return self.refuse_restart(&mut s, "admission", &refusal, Object::new());
        }
        if let Err(error) = runtime.verify() {
            return self.refuse_restart(&mut s, "server preparation", &error, Object::new());
        }
        if let Some(plan) = prepared
            .storage_plan
            .as_ref()
            .filter(|_| retention_reason.is_empty())
        {
            if let Err(error) = crate::resident::verify_storage_binary(plan) {
                return self.refuse_restart(&mut s, "storage engine", &error, Object::new());
            }
        }
        if runtime.server.binary != server.binary || runtime.server.sha256 != server.sha256 {
            if let Err(error) = server.verify() {
                return self.refuse_restart(&mut s, "server preparation", &error, Object::new());
            }
        }
        let verified = Instant::now();
        Self::set_restart_preparation(&mut s, "prepared", started.elapsed().as_secs());
        mlog!(
            Info,
            "restart preparation: server {:.1}s, storage-engine {:.1}s, resident {:.1}s, storage-probe {:.1}s, frontend {:.1}s, verify {:.1}s",
            server_prepared
                .duration_since(preparation_started)
                .as_secs_f64(),
            engine_prepared
                .duration_since(server_prepared)
                .as_secs_f64(),
            resident_prepared
                .duration_since(engine_prepared)
                .as_secs_f64(),
            probe_prepared
                .duration_since(resident_prepared)
                .as_secs_f64(),
            frontend_prepared
                .duration_since(probe_prepared)
                .as_secs_f64(),
            verified.duration_since(frontend_prepared).as_secs_f64(),
        );
        let target_data_dir = persistent_data_path(&self.project, &prepared.environment);
        let drain = match self.prepare_restart_drain(&s, &target_data_dir) {
            Ok(drain) => drain,
            Err(error) => return self.refuse_restart(&mut s, "admission", &error, Object::new()),
        };
        let outgoing_lease_dir = if drain.0.truthy("running") || Self::launcher_is_alive(&s) {
            self.local_storage_lease_directory(&s)
        } else {
            None
        };
        let stop_started = Instant::now();
        let stopped = self.stop_with_settings(&mut s, source, true, drain, |s| {
            if server_args.is_some() {
                s.state.insert("serverArgs".into(), json!(preparation_args));
            }
            let retention = if retention_reason.is_empty() {
                json!({})
            } else {
                json!({"reason": retention_reason, "since": now(),
                       "engineSha256": prepared.storage_plan.as_ref().and_then(|p| p.get("binarySha256")).and_then(Value::as_str).unwrap_or("")})
            };
            s.state.insert("storageRetention".into(), retention);
            if let Some(Value::Object(record)) = s.state.get_mut("lastRestart") {
                record.insert("serverBinarySha256".into(), json!(server.sha256));
                record.insert("serverSourceRevision".into(), json!(server.source_revision));
                record.insert("runtimeGeneration".into(), json!(runtime.generation));
                record.insert("engineBinarySha256".into(), json!(runtime.engine.sha256));
                record.insert(
                    "sqlAuthorityBinarySha256".into(),
                    json!(runtime
                        .sql_authority
                        .as_ref()
                        .map(|sql| sql.sha256.as_str())),
                );
                record.insert(
                    "storageBinarySha256".into(),
                    json!(prepared
                        .storage_plan
                        .as_ref()
                        .and_then(|plan| plan.get("binarySha256"))
                        .and_then(Value::as_str)),
                );
                if !retention_reason.is_empty() {
                    record.insert("storageRetained".into(), json!(retention_reason));
                }
                if !engine_decision.is_empty() {
                    record.insert(
                        "engineDecision".into(),
                        json!({"decision": engine_decision.get("decision"), "message": engine_decision.get("message")}),
                    );
                }
            }
            Self::set_server_environment(s, project_environment.unwrap_or_default(), &forwarded);
            self.refresh_port(s);
            Self::remember_replacement_data_directory(s, &target_data_dir);
            Self::remember_replacement_storage_selection(
                s,
                &storage_selection.fingerprint,
                Some(storage_selection.local_lease),
            );
        });
        let stop_finished = Instant::now();
        if !stopped.truthy("ok") {
            let message = if stopped.str_of("message").is_empty() {
                "stop refused".to_owned()
            } else {
                stopped.str_of("message").to_owned()
            };
            if stopped.str_of("stage") == "state persistence" {
                let mut refused =
                    self.refuse_restart(&mut s, "state persistence", &message, stopped);
                refused.insert("lastRestart".into(), json!(s.state.obj_of("lastRestart")));
                return refused;
            }
            mlog!(
                Error,
                "worker restart failed at stop stage after {:.1}s{}: {message}",
                started.elapsed().as_secs_f64(),
                Self::trace_total_suffix(&s)
            );
            self.settle_restart(&mut s, "refused", &message, obj(json!({"stage": "stop"})));
            self.save_logged(&mut s);
            return stopped;
        }
        mlog!(
            Info,
            "restart drain: {:.1}s (worker shutdown)",
            stop_finished.duration_since(stop_started).as_secs_f64()
        );
        if let Some(directory) = outgoing_lease_dir {
            self.wait_for_stopped_sidecar_release_at(&directory);
        }
        Self::remember_replacement_data_directory(&mut s, &target_data_dir);
        Self::remember_replacement_storage_selection(
            &mut s,
            &storage_selection.fingerprint,
            Some(storage_selection.local_lease),
        );
        let args = s.state.get("serverArgs").cloned().unwrap_or(json!([]));
        let env = s.state.get("serverEnv").cloned().unwrap_or(json!({}));
        let mut result = self.start_locked(
            &mut s,
            Some(&args),
            Some(&env),
            source,
            true,
            StartPreparation {
                prepared: Some(prepared),
                admitted_storage_selection: Some(&admitted_storage_selection),
                ..StartPreparation::default()
            },
        );
        let outcome = self.settle_restart_start_outcome(&mut s, &result);
        let elapsed = started.elapsed().as_secs_f64();
        if outcome == "spawned" {
            let closes: String = s
                .state
                .obj_of("lastRestart")
                .get("uncleanCloses")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|close| {
                            format!(
                                "; recovered {} after an unclean close",
                                close.get("service").and_then(Value::as_str).unwrap_or("")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            mlog!(
                Info,
                "worker restart replacement spawned in {elapsed:.1}s{}{closes}",
                Self::trace_total_suffix(&s)
            );
        } else if RESTART_IN_PROGRESS.contains(&outcome.as_str()) {
            mlog!(
                Error,
                "worker restart replacement pending after {elapsed:.1}s{}; the manager completes it automatically: {}",
                Self::trace_total_suffix(&s),
                result.str_of("message")
            );
        } else {
            mlog!(
                Error,
                "worker restart failed at start stage after {elapsed:.1}s{}: {}",
                Self::trace_total_suffix(&s),
                result.str_of("message")
            );
        }
        if s.state.truthy("storageRetention") {
            result.insert(
                "storageRetention".into(),
                s.state
                    .get("storageRetention")
                    .cloned()
                    .unwrap_or(json!({})),
            );
        }
        if !engine_decision.is_empty() {
            result.insert("engineDecision".into(), Value::Object(engine_decision));
        }
        // Spawn and retry replies can be assembled before the restart is settled.
        if let Some(record) = s.state.get("lastRestart") {
            result.insert("lastRestart".into(), record.clone());
        }
        result
    }

    /// Decide the frontend preparation for a digest-pinned release.
    ///
    /// `Ok(Some(detail))` skips `prepare-frontend` because the manifest recorded
    /// in the slot's deploy receipt matches the bundle on disk; `Ok(None)` runs
    /// the normal preflight when the receipt records no frontend digest and the
    /// pinned release is the checkout HEAD; `Err` refuses before the live
    /// worker stops.
    fn pinned_frontend_gate(
        project: &Path,
        runtime: &crate::runtime_binaries::PreparedRuntime,
        environment: &Env,
    ) -> Result<Option<String>, String> {
        let slot_dir = runtime.server.binary.parent().ok_or_else(|| {
            format!(
                "Pinned release server {} has no release slot directory",
                runtime.server.binary.display()
            )
        })?;
        if let Some(expected) = crate::deploy_receipt::read_frontend_manifest_sha(slot_dir) {
            let manifest = project.join("static/vite/manifest.json");
            let metadata = std::fs::symlink_metadata(&manifest).map_err(|error| {
                format!(
                    "Pinned release frontend manifest {} is unavailable: {error}",
                    manifest.display()
                )
            })?;
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(format!(
                    "Pinned release frontend manifest {} is not a regular file",
                    manifest.display()
                ));
            }
            let actual = certification::sha256_file(&manifest).map_err(|error| {
                format!(
                    "Cannot fingerprint pinned release frontend manifest {}: {error}",
                    manifest.display()
                )
            })?;
            if actual == expected {
                return Ok(Some(format!(
                    "pinned release frontend manifest {} matches deploy receipt ({}); skipping prepare-frontend",
                    manifest.display(),
                    actual
                )));
            }
            return Err(format!(
                "Pinned release frontend manifest {} hashes to {actual}, but the deploy receipt records {expected}; refusing to rebuild the pinned release frontend",
                manifest.display()
            ));
        }
        let head = crate::runtime_binaries::git_revision(project, environment)?;
        match (head.as_deref(), runtime.source_revision.as_deref()) {
            (Some(head), Some(revision)) if head == revision => Ok(None),
            (head, revision) => Err(format!(
                "Pinned release records no frontend manifest digest and its source revision {} does not match checkout HEAD {}; refusing to rebuild the checkout frontend against the pinned binary",
                revision.unwrap_or("unknown"),
                head.unwrap_or("unknown")
            )),
        }
    }

    fn settle_restart_start_outcome(&self, s: &mut Inner, result: &Object) -> String {
        let mut outcome = s.state.obj_of("lastRestart").str_of("outcome").to_owned();
        if outcome == "started" {
            outcome = if result.truthy("alreadyRunning") {
                "spawned"
            } else if s.state.str_of("desired") == "running" {
                "deferred"
            } else {
                "refused"
            }
            .to_owned();
            let message = result.str_of("message").to_owned();
            let worker = Self::worker(s);
            let mut fields = obj(json!({"stage": "start"}));
            if outcome == "spawned" {
                fields.insert("workerPid".into(), json!(worker.get("pid")));
                fields.insert(
                    "workerProcessStartTime".into(),
                    json!(worker.get("processStartTime")),
                );
            }
            self.settle_restart(s, &outcome, &message, fields);
            self.save_logged(s);
        }
        // `retire_storage_slots` retains the digest recorded in the active
        // `self.storage.record()` plan rather than the candidate `prepared`
        // plan, so normalizing `started` + `alreadyRunning` first retires
        // leaked/unlaunched staged slots without removing the active slot.
        if outcome == "spawned" {
            let record = self.storage.record();
            let serving = record.obj_of("plan");
            if record.str_of("state") == "ready" && serving.contains_key("deploymentBinary") {
                crate::runtime_binaries::retire_storage_slots(
                    &self.project,
                    serving.str_of("binarySha256"),
                );
            }
        }
        outcome
    }

    pub fn status(&self, probe_health: bool) -> Object {
        let mut s = self.lock();
        self.status_locked(&mut s, probe_health)
    }

    pub(super) fn status_locked(&self, s: &mut Inner, probe_health: bool) -> Object {
        let worker_data_dir = self.worker_data_directory(s);
        let low = crate::lockstatus::read_lock_status(&self.project, &worker_data_dir);
        let (conflict, foreign) = self.port_conflict(s, &low);
        let worker = Self::worker(s);
        let recent = self.recent_failure_times(s, now()).len() as i64;
        let desired = s.state.str_of("desired").to_owned();
        let launcher_alive = Self::launcher_is_alive(s);
        let mut observed = if s.state.str_of("observed").is_empty() {
            "stopped".to_owned()
        } else {
            s.state.str_of("observed").to_owned()
        };
        let mut storage_lease = Object::new();
        if desired == "running" && !low.truthy("running") && !launcher_alive {
            let candidate = self.active_storage_lease(s);
            if self.storage_lease_blocks_worker(&candidate) {
                storage_lease = candidate;
            }
        }
        let identity_error = if low.truthy("running") {
            self.identity_error(s, &low)
        } else {
            None
        };
        let foreign_owner = if desired == "running" && !low.truthy("running") && !launcher_alive {
            Self::foreign_owner(s, &low)
        } else {
            String::new()
        };
        if conflict || identity_error.is_some() || !foreign_owner.is_empty() {
            observed = "conflict".into();
        } else if low.truthy("running") {
            observed = if desired == "stopped" {
                "stopping".into()
            } else if port_accepts(self.port(s)) {
                "running".into()
            } else {
                "starting".into()
            };
        } else if desired == "stopped" {
            observed = "stopped".into();
        } else if launcher_alive {
            observed = if Self::worker_within_boot_grace(s) {
                "starting".into()
            } else {
                "degraded".into()
            };
        } else if !storage_lease.is_empty() {
            observed = if storage_lease.str_of("kind") == "offline_maintenance" {
                "maintenance".into()
            } else {
                "conflict".into()
            };
        } else if recent >= self.max_failures {
            observed = "crashloop".into();
        }
        let mut probe = Object::new();
        let (mut liveness, mut ready) = (Value::Null, Value::Null);
        if probe_health && low.truthy("running") && !conflict {
            probe = self.http_probe(s, low.i64_of("pid").unwrap_or(0));
            let live = probe.get("liveness") == Some(&json!(true));
            let is_ready = probe.get("ready") == Some(&json!(true));
            liveness = json!(live);
            ready = json!(is_ready);
            if live && is_ready && observed == "starting" {
                observed = "running".into();
            }
            if !(live && is_ready) && observed == "running" {
                observed = "degraded".into();
            }
        }
        let mut last_error = if foreign_owner.is_empty() {
            s.state.str_of("lastError").to_owned()
        } else {
            foreign_owner.clone()
        };
        // Surface an immediate child exit during cold boot without waiting for
        // the next 5s reconcile tick so desktop launchers fail fast with exact
        // exit status instead of spinning silently in `starting`.
        let mut live_exit_observation = s.state.obj_of("lastWorkerProcessExit");
        if !low.truthy("running") && desired == "running" {
            let expected_pid = worker.i64_of("pid").unwrap_or(0);
            if let Some(child) = s
                .worker_process
                .as_mut()
                .filter(|child| expected_pid == 0 || child.id() as i64 == expected_pid)
            {
                if let Ok(Some(exit_status)) = child.try_wait() {
                    let code = exit_status.code();
                    live_exit_observation = obj(json!({
                        "pid": child.id(),
                        "processStartTime": worker.get("processStartTime"),
                        "source": "status_try_wait",
                        "exitCode": code,
                    }));
                    s.state.insert(
                        "lastWorkerProcessExit".into(),
                        Value::Object(live_exit_observation.clone()),
                    );
                    if last_error.is_empty() {
                        last_error = match code {
                            Some(c) => {
                                format!("worker process exited during startup (exit code {c})")
                            }
                            None => {
                                "worker process terminated unexpectedly during startup".to_owned()
                            }
                        };
                    }
                    if observed == "starting" {
                        observed = "degraded".into();
                    }
                }
            }
        }
        if liveness == json!(true) && ready == json!(true) {
            last_error.clear();
        } else if !probe.is_empty() {
            last_error = if liveness == json!(true) {
                value_text(probe.get("readinessError").unwrap_or(&Value::Null))
            } else if probe.truthy("livenessError") {
                probe.str_of("livenessError").to_owned()
            } else {
                last_error
            };
            if liveness == json!(true) {
                let verdict = self.native_storage_verdict();
                if !verdict.is_empty() {
                    last_error = format!("{last_error}; {verdict}");
                }
            }
        }
        let execution_record = self.execution.record();
        let execution_error = if desired == "running" {
            self.execution
                .readiness_error(&execution_record, &s.state.obj_of("executionRecovery"))
        } else {
            String::new()
        };
        if !execution_error.is_empty() {
            ready = json!(false);
            last_error = execution_error.clone();
            if !matches!(observed.as_str(), "conflict" | "stopping" | "crashloop") {
                observed = "degraded".into();
            }
        }
        let pick = |record: &Object, keys: &[&str]| -> Value {
            let picked: Object = record
                .iter()
                .filter(|(key, _)| keys.contains(&key.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if picked.is_empty() {
                Value::Null
            } else {
                Value::Object(picked)
            }
        };
        let storage_record = self.storage.record();
        let budget = self.worker_resource_budget_snapshot(low.i64_of("pid"));
        let mut last_restart = s.state.obj_of("lastRestart");
        if last_restart.str_of("outcome") == "started" {
            let now_ts = now();
            let elapsed = last_restart
                .get("startedAt")
                .and_then(Value::as_f64)
                .map(|started_at| (now_ts - started_at).max(0.0) as u64)
                .unwrap_or(0);
            if let Some(Value::Object(prep)) = last_restart.get_mut("preparation") {
                prep.insert("elapsedSeconds".into(), json!(elapsed));
                prep.insert("updatedAt".into(), json!(now_ts));
            }
        }
        let worker_storage_binding = if ready == json!(true)
            && liveness == json!(true)
            && probe.truthy("storageReady")
            && !conflict
            && identity_error.is_none()
            && low
                .i64_of("pid")
                .is_some_and(|pid| worker.i64_of("pid") == Some(pid))
        {
            worker_installation_binding(&worker)
        } else {
            None
        };
        let fields = json!({
            "desired": s.state.get("desired"), "observed": observed, "port": self.port(s),
            "health": liveness, "liveness": liveness, "ready": ready,
            "probeScheme": probe.get("scheme"), "livenessError": probe.str_of("livenessError"),
            "readinessError": if execution_error.is_empty() { probe.str_of("readinessError").to_owned() } else { execution_error.clone() },
            "readinessState": probe.get("readinessState"),
            "readinessBlocker": s.state.str_of("readinessBlocker"),
            "storageReady": probe.get("storageReady"), "storageState": probe.get("storageState"),
            "storageError": probe.get("storageError"),
            "workerStorageBindingSha256": worker_storage_binding,
            "storageLease": if storage_lease.is_empty() { Value::Null } else { Value::Object(storage_lease) },
            "nativeStorageService": pick(&storage_record, &["state", "pid", "nativePid", "serviceId", "error"]),
            "executionService": pick(&execution_record, &["state", "pid", "serviceId", "implementation", "error"]),
            "owner": "tofu-manager", "managerPid": std::process::id(),
            "managerImplementation": "rust",
            "resourceBudgetPolicyVersion": self.resource_budget_policy_version,
            "workerResourceBudget": budget, "worker": worker,
            "restartCount": s.state.i64_of("restartCount").unwrap_or(0),
            "workerFailureCount": s.state.i64_of("workerFailureCount").unwrap_or(0),
            "plannedExitCount": s.state.i64_of("plannedExitCount").unwrap_or(0),
            "exitAccountingSince": s.state.f64_of("exitAccountingSince"),
            "lastWorkerExitAt": s.state.f64_of("lastWorkerExitAt"),
            "lastWorkerExitKind": s.state.str_of("lastWorkerExitKind"),
            "lastWorkerExitReason": s.state.str_of("lastWorkerExitReason"),
            "consecutiveFailures": s.state.i64_of("consecutiveFailures").unwrap_or(0),
            "recentFailureCount": recent, "failureWindowSeconds": self.failure_window, "maxFailures": self.max_failures,
            "lastFailureAt": s.state.f64_of("lastFailureAt"), "lastFailureReason": s.state.str_of("lastFailureReason"),
            "lastExitCause": s.state.str_of("lastExitCause"),
            "lastWorkerProcessExit": live_exit_observation,
            "lastCgroupOomDelta": s.state.i64_of("lastCgroupOomDelta").unwrap_or(0),
            "cgroupOomKillCount": s.state.get("lastCgroupOomKillCount"),
            "workerBytecodeCache": s.state.obj_of("workerBytecodeCache"), "workerRuntime": s.state.obj_of("workerRuntime"),
            "runtimeSuspect": s.state.obj_of("runtimeSuspect"), "lastRecoveredAt": s.state.f64_of("lastRecoveredAt"),
            "lastRecoverySeconds": s.state.get("lastRecoverySeconds"), "nextRetryAt": s.state.f64_of("nextRetryAt"),
            "lastRestart": last_restart, "storageRetention": s.state.obj_of("storageRetention"),
            "prewarm": s.state.obj_of("prewarm"),
            "lastError": last_error, "environmentQuarantine": s.state.obj_of("environmentQuarantine"),
            "launchSource": s.state.str_of("launchSource"), "serverArgs": s.state.get("serverArgs").cloned().unwrap_or(json!([])),
            "serverEnv": s.state.obj_of("serverEnv"), "foreignListenerPids": foreign,
            "workerDataDir": worker_data_dir.to_string_lossy(),
            "workerLog": self.worker_log.to_string_lossy(),
            "managerLog": self.logs_dir.join("server-manager.log").to_string_lossy(),
            "stateFile": self.state_path.to_string_lossy(),
            // Publishing and verification are two steps, so a release that is
            // merely published must say so here instead of looking confirmed.
            // The manager passes ITSELF as the serving image: a projection that
            // cannot name the process answering it is free to describe a release
            // nobody is serving.
            "releaseVerification": crate::deploy_receipt::evaluate_with(
                &self.project,
                Some(crate::self_image::SelfImage::current()),
            )
            .status_projection(),
        });
        merge(low, obj(fields))
    }
}

#[cfg(test)]
mod restart_identity_tests {
    use super::restart_identity;

    /// The identity a restart publishes is unique per restart and stable for one,
    /// so the engine that this restart stops can name it.
    #[test]
    fn each_restart_carries_its_own_identity() {
        let first = restart_identity(1_700_000_000.25);
        let second = restart_identity(1_700_000_001.25);
        assert!(first.starts_with("restart:"), "{first}");
        assert_ne!(first, second);
        assert_eq!(
            first,
            restart_identity(1_700_000_000.25),
            "one restart keeps one identity"
        );
    }

    #[cfg(unix)]
    #[test]
    fn settle_restart_start_outcome_retires_unused_slots_only_for_ready_serving_slot() {
        use super::{obj, LifecycleManager};
        use crate::json::ObjectExt;
        use serde_json::json;

        let raw_dir = std::env::temp_dir().join(format!(
            "tofu-lifecycle-retire-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&raw_dir);
        std::fs::create_dir_all(raw_dir.join("data")).unwrap();
        std::fs::write(raw_dir.join("data/.keep"), "").unwrap();
        std::fs::write(raw_dir.join(".env"), "TOFU_DATA_LAYOUT=intree\n").unwrap();
        let dir = std::fs::canonicalize(&raw_dir).unwrap();
        let mgr = LifecycleManager::new(&dir, dir.clone()).unwrap();

        let deployment = dir.join("target/release/tofu-db");
        crate::write_executable(&deployment, "#!/bin/sh\necho old\n");
        let old_sha = crate::certification::sha256_file(&deployment).unwrap();
        let old_slot =
            crate::runtime_binaries::stage_storage_binary(&dir, &deployment, &old_sha).unwrap();

        crate::write_executable(&deployment, "#!/bin/sh\necho new\n");
        let new_sha = crate::certification::sha256_file(&deployment).unwrap();
        let new_slot =
            crate::runtime_binaries::stage_storage_binary(&dir, &deployment, &new_sha).unwrap();

        let write_storage_record = |state: &str, binary: &std::path::Path, sha: &str| {
            crate::json::write_private_atomic(
                &mgr.storage.state_path,
                &json!({
                    "format": mgr.storage.record_format(),
                    "projectPath": mgr.project.to_string_lossy(),
                    "connectionFile": mgr.storage.connection_path().to_string_lossy(),
                    "state": state,
                    "plan": {
                        "binary": binary,
                        "deploymentBinary": deployment,
                        "binarySha256": sha,
                    },
                }),
            )
            .unwrap();
        };

        // 1. When `started` + `alreadyRunning` adopts an already-running worker still
        //    backed by `old_sha`, the active `old_sha` slot stays while unused `new_sha` is retired.
        write_storage_record("ready", &old_slot, &old_sha);
        {
            let mut s = mgr.lock();
            s.state.insert(
                "worker".into(),
                json!({"pid": 2002, "processStartTime": 120}),
            );
            s.state.insert(
                "lastRestart".into(),
                json!({"source": "deploy", "outcome": "started"}),
            );
            let outcome = mgr.settle_restart_start_outcome(
                &mut s,
                &obj(json!({"ok": true, "alreadyRunning": true, "message": "already running"})),
            );
            assert_eq!(outcome, "spawned");
            assert_eq!(s.state.obj_of("lastRestart").str_of("outcome"), "spawned");
            assert_eq!(s.state["lastRestart"]["workerPid"], 2002);
            assert_eq!(s.state["lastRestart"]["workerProcessStartTime"], 120);
        }
        assert!(old_slot.exists(), "active serving slot must be preserved");
        assert!(
            !new_slot.exists(),
            "unused staged slot must be retired after alreadyRunning normalizes to spawned"
        );

        // 2. When `new_sha` is the active ready serving slot, `old_sha` is retired instead.
        let new_slot =
            crate::runtime_binaries::stage_storage_binary(&dir, &deployment, &new_sha).unwrap();
        write_storage_record("ready", &new_slot, &new_sha);
        {
            let mut s = mgr.lock();
            s.state.insert(
                "lastRestart".into(),
                json!({"source": "deploy", "outcome": "started"}),
            );
            let outcome = mgr.settle_restart_start_outcome(
                &mut s,
                &obj(json!({"ok": true, "alreadyRunning": true, "message": "already running"})),
            );
            assert_eq!(outcome, "spawned");
        }
        assert!(new_slot.exists(), "active new slot must be preserved");
        assert!(!old_slot.exists(), "obsolete old slot must be retired");

        // 3. Non-ready storage record (e.g. draining) must not retire any slot.
        let stale_src = dir.join("target/release/tofu-db-stale");
        crate::write_executable(&stale_src, "#!/bin/sh\necho stale\n");
        let stale_sha = crate::certification::sha256_file(&stale_src).unwrap();
        let stale_slot =
            crate::runtime_binaries::stage_storage_binary(&dir, &stale_src, &stale_sha).unwrap();
        write_storage_record("draining", &new_slot, &new_sha);
        {
            let mut s = mgr.lock();
            s.state.insert(
                "lastRestart".into(),
                json!({"source": "deploy", "outcome": "started"}),
            );
            let outcome = mgr.settle_restart_start_outcome(
                &mut s,
                &obj(json!({"ok": true, "alreadyRunning": true, "message": "already running"})),
            );
            assert_eq!(outcome, "spawned");
        }
        assert!(
            stale_slot.exists(),
            "non-ready storage record must not trigger slot retirement"
        );

        // 4. Deferred normalization (alreadyRunning = false) must not retire any slot.
        write_storage_record("ready", &new_slot, &new_sha);
        {
            let mut s = mgr.lock();
            s.state.insert("desired".into(), json!("running"));
            s.state.insert(
                "lastRestart".into(),
                json!({"source": "deploy", "outcome": "started"}),
            );
            let outcome = mgr.settle_restart_start_outcome(
                &mut s,
                &obj(json!({"ok": false, "alreadyRunning": false, "message": "deferred"})),
            );
            assert_eq!(outcome, "deferred");
        }
        assert!(
            stale_slot.exists(),
            "deferred restart must preserve staged slots for retry"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod pinned_release_restart_tests {
    use super::LifecycleManager;
    use crate::json::{read_object, ObjectExt};
    use serde_json::{json, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;

    struct Fixture {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
        server_sha: String,
        frontend_marker: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.dir.exists() {
                let _ = fs::remove_dir_all(&self.dir);
            }
        }
    }

    fn fixture<F: FnOnce(&str) -> Value>(label: &str, receipt: F) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "tofu-lifecycle-pinned-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("data")).unwrap();
        fs::write(dir.join("data/.keep"), "").unwrap();
        let listen = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listen.local_addr().unwrap().port();
        drop(listen);
        fs::write(
            dir.join("external.json"),
            json!({"port": 18443, "ownerId": 1, "tenantId": 1, "token": "a".repeat(32)})
                .to_string(),
        )
        .unwrap();

        let slot = dir.join("data/releases/slot-old");
        crate::write_executable(&slot.join("tofu-server"), "#!/bin/sh\nexit 7\n");
        crate::write_executable(&slot.join("tofu-engine"), "#!/bin/sh\nexit 0\n");
        crate::write_executable(&slot.join("tofu-sql-authority"), "#!/bin/sh\nexit 0\n");
        let server_sha = crate::certification::sha256_file(&slot.join("tofu-server")).unwrap();
        let revision = "1".repeat(40);
        fs::write(
            slot.join("manifest.json"),
            json!({"sourceRevision": revision, "sha256": server_sha}).to_string(),
        )
        .unwrap();
        let frontend = dir.join("static/vite/manifest.json");
        fs::create_dir_all(frontend.parent().unwrap()).unwrap();
        fs::write(
            &frontend,
            json!({"main.js": {"file": "main.js", "isEntry": true}}).to_string(),
        )
        .unwrap();
        let frontend_sha = crate::certification::sha256_file(&frontend).unwrap();
        fs::write(
            slot.join("deploy-receipt.json"),
            receipt(&frontend_sha).to_string(),
        )
        .unwrap();
        std::os::unix::fs::symlink("slot-old", dir.join("data/releases/current")).unwrap();

        let frontend_marker = dir.join("prepare-frontend-invoked");
        let tofu = dir.join("bin/tofu");
        crate::write_executable(
            &tofu,
            &format!(
                "#!/bin/sh\ncase \" $* \" in\n  *\" prepare-frontend \"*) printf '%s\\n' \"$*\" >> '{}'; exit 1 ;;\nesac\nexit 0\n",
                frontend_marker.display()
            ),
        );
        fs::write(
            dir.join(".env"),
            format!(
                "TOFU_DATA_LAYOUT=intree\nTOFU_STORAGE_CONNECTION_FILE=external.json\nPORT={port}\nTOFU_CLI_BINARY={}\n",
                tofu.display()
            ),
        )
        .unwrap();

        // A git checkout whose HEAD differs from the release manifest's revision.
        fs::write(dir.join("README.md"), "checkout head\n").unwrap();
        for arguments in [
            vec!["init", "-q"],
            vec!["add", "README.md"],
            vec![
                "-c",
                "user.name=Tofu Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            let output = Command::new("git")
                .current_dir(&dir)
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let mgr = LifecycleManager::new(&dir, dir.clone()).unwrap();
        Fixture {
            dir,
            mgr,
            server_sha,
            frontend_marker,
        }
    }

    #[test]
    fn pinned_restart_skips_prepare_frontend_when_disk_matches_receipt() {
        let fx = fixture(
            "skip-frontend",
            |manifest_sha| json!({"frontend": {"manifestSha256": manifest_sha}}),
        );
        let result = fx.mgr.restart_with_expected(
            None,
            None,
            "release-server",
            None,
            None,
            Some(&fx.server_sha),
        );
        assert!(result.truthy("ok"), "{result:?}");
        assert!(
            !fx.frontend_marker.exists(),
            "prepare-frontend must be skipped for a pinned release whose disk manifest matches its receipt"
        );
        let state = read_object(&fx.mgr.state_path);
        assert_eq!(state["workerRuntime"]["binarySha256"], json!(fx.server_sha));
        assert_eq!(state["lastRestart"]["outcome"], "spawned");
        let mut child = fx.mgr.lock().worker_process.take();
        if let Some(child) = child.as_mut() {
            let _ = child.wait();
        }
    }

    #[test]
    fn pinned_restart_refuses_when_disk_frontend_manifest_differs_from_receipt() {
        let fx = fixture(
            "mismatch",
            |_| json!({"frontend": {"manifestSha256": "b".repeat(64)}}),
        );
        let result = fx.mgr.restart_with_expected(
            None,
            None,
            "release-server",
            None,
            None,
            Some(&fx.server_sha),
        );
        assert!(!result.truthy("ok"), "{result:?}");
        assert!(
            result.str_of("message").contains("deploy receipt"),
            "{result:?}"
        );
        assert!(
            !fx.frontend_marker.exists(),
            "prepare-frontend must not overwrite a mismatched pinned bundle"
        );
        let state = read_object(&fx.mgr.state_path);
        assert_eq!(state["lastRestart"]["outcome"], "refused");
        assert_eq!(state["lastRestart"]["stage"], "frontend preparation");
    }

    #[test]
    fn pinned_restart_refuses_without_frontend_digest_when_release_revision_is_not_head() {
        let fx = fixture("no-frontend-digest", |_| json!({}));
        let result = fx.mgr.restart_with_expected(
            None,
            None,
            "release-server",
            None,
            None,
            Some(&fx.server_sha),
        );
        assert!(!result.truthy("ok"), "{result:?}");
        assert!(
            result.str_of("message").contains("HEAD"),
            "the refusal must name the HEAD mismatch: {result:?}"
        );
        assert!(
            !fx.frontend_marker.exists(),
            "prepare-frontend must not rebuild a checkout frontend against an older pinned binary"
        );
        let state = read_object(&fx.mgr.state_path);
        assert_eq!(state["lastRestart"]["stage"], "frontend preparation");
    }

    #[test]
    fn pinned_restart_refuses_a_malformed_expected_digest_at_validation() {
        let fx = fixture(
            "invalid-digest",
            |manifest_sha| json!({"frontend": {"manifestSha256": manifest_sha}}),
        );
        let result = fx.mgr.restart_with_expected(
            None,
            None,
            "release-server",
            None,
            None,
            Some("NOT-A-DIGEST"),
        );
        assert!(!result.truthy("ok"), "{result:?}");
        let state = read_object(&fx.mgr.state_path);
        assert_eq!(state["lastRestart"]["outcome"], "refused");
        assert_eq!(state["lastRestart"]["stage"], "validation");
    }

    #[test]
    fn pinned_precheck_refuses_a_mismatched_digest_without_recording_a_restart() {
        let fx = fixture(
            "precheck-mismatch",
            |manifest_sha| json!({"frontend": {"manifestSha256": manifest_sha}}),
        );
        let wrong = "c".repeat(64);
        let error = fx.mgr.precheck_pinned_restart(&wrong).unwrap_err();
        assert!(error.contains("Pinned release server"), "{error}");
        assert!(error.contains(&fx.server_sha), "{error}");
        assert!(error.contains(&wrong), "{error}");
        assert!(error.contains("refusing to restart"), "{error}");
        // The precheck decides before any restart record is opened or any
        // drain/hold begins: no lastRestart was written.
        let state = read_object(&fx.mgr.state_path);
        assert!(
            state.get("lastRestart").is_none(),
            "precheck must not start a restart record: {state:?}"
        );
        // The matching digest passes the same precheck.
        assert!(fx.mgr.precheck_pinned_restart(&fx.server_sha).is_ok());
    }

    #[test]
    fn concurrent_restart_returns_the_active_restart_identity_instead_of_starting_another() {
        let fx = fixture(
            "busy",
            |manifest_sha| json!({"frontend": {"manifestSha256": manifest_sha}}),
        );
        {
            let mut s = fx.mgr.lock();
            s.state.insert(
                "lastRestart".into(),
                json!({
                    "source": "release-server",
                    "outcome": "started",
                    "restartId": "restart:1700000000.000000:4242",
                    "startedAt": 1700000000.0,
                }),
            );
        }
        let guard = fx.mgr.acquire_restart_preparation();
        let result = fx
            .mgr
            .restart_with_expected(None, None, "http", None, None, None);
        assert!(!result.truthy("ok"), "{result:?}");
        assert!(result.truthy("busy"), "{result:?}");
        assert_eq!(
            result["activeRestartId"],
            json!("restart:1700000000.000000:4242"),
            "{result:?}"
        );
        assert_eq!(
            result["lastRestart"]["restartId"],
            json!("restart:1700000000.000000:4242"),
            "{result:?}"
        );
        drop(guard);
    }
}
