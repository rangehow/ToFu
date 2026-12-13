//! Resident storage/execution service coordination and optional front-door child lifecycle.

use super::{Inner, LifecycleManager, Prepared, SpawnError, RETAINED_ENGINE_ENVIRONMENT};
use crate::envpolicy::{self, Env};
use crate::front_door::{self, FrontDoorChild, FrontDoorSpec};
use crate::json::ObjectExt;
use crate::mlog;
use crate::native_engine;
use crate::resident::{ServiceError, NATIVE_SERVICE_STOP_SECONDS};
use serde_json::{json, Value};

impl LifecycleManager {
    // ── resident services ──────────────────────────────────────────────

    pub(super) fn storage_retention_active(&self, s: &mut Inner) -> bool {
        if !s.state.truthy("storageRetention") {
            return false;
        }
        let Some(plan) = self.storage.retained_plan() else {
            mlog!(Warning, "retained storage host is no longer ready; the next launch prepares the current storage generation");
            s.state.insert("storageRetention".into(), json!({}));
            return false;
        };
        let refusal = self.retained_engine_refusal(&plan);
        if !refusal.is_empty() {
            mlog!(Warning, "retained storage host can no longer serve this source; the next launch prepares the current storage generation: {refusal}");
            s.state.insert("storageRetention".into(), json!({}));
            return false;
        }
        true
    }

    pub(super) fn retained_engine_refusal(&self, plan: &Value) -> String {
        native_engine::retention_refusal(&self.project, plan)
    }

    /// Prepare every generation before replacing any serving process.
    pub(super) fn prepare_resident_services(
        &self,
        environment: &Env,
        execution_enabled: bool,
        retain_storage: bool,
        runtime: Option<&crate::runtime_binaries::PreparedRuntime>,
    ) -> Result<Prepared, String> {
        let runtime = match runtime {
            Some(runtime) => runtime.clone(),
            None => {
                crate::runtime_binaries::prepare(&self.project, &self.source_root, environment)?
            }
        };
        let mut env = runtime.apply(environment);
        env.remove(RETAINED_ENGINE_ENVIRONMENT);
        let storage_plan = if retain_storage {
            let plan = self
                .storage
                .retained_plan()
                .ok_or("no ready storage host of this manager can be retained")?;
            if let Some(sha) = plan
                .get("binarySha256")
                .and_then(Value::as_str)
                .filter(|sha| !sha.is_empty())
            {
                env.insert(RETAINED_ENGINE_ENVIRONMENT.into(), sha.to_owned());
            }
            Some(plan)
        } else {
            self.storage.prepare(&env)?
        };
        let mut execution_plan = None;
        if execution_enabled {
            let mut execution_env = env.clone();
            if storage_plan.is_some() {
                execution_env.insert(
                    "TOFU_STORAGE_CONNECTION_FILE".into(),
                    self.storage.result_path(),
                );
            }
            if execution_env
                .get("TOFU_STORAGE_CONNECTION_FILE")
                .map(String::is_empty)
                .unwrap_or(true)
            {
                return Err("Independent execution requires a shared storage endpoint".into());
            }
            execution_plan = self.execution.prepare(&execution_env)?;
        }
        Ok(Prepared {
            environment: env,
            storage_plan,
            execution_plan,
            server: Some(runtime.server.clone()),
            runtime: Some(runtime),
        })
    }

    /// Reuse unchanged execution; replace dependencies only after joined drain.
    pub(super) fn ensure_resident_services(
        &self,
        s: &mut Inner,
        prepared: &Prepared,
        reset_failed: bool,
    ) -> Result<Env, SpawnError> {
        let mut env = prepared.environment.clone();
        let storage_changes = self
            .storage
            .needs_replacement(prepared.storage_plan.as_ref(), reset_failed);
        let execution_changes = self
            .execution
            .needs_replacement(prepared.execution_plan.as_ref(), reset_failed);
        let failed = |error: ServiceError| SpawnError::Failed(error.to_string());
        if storage_changes || execution_changes {
            let retired = self
                .execution
                .stop(NATIVE_SERVICE_STOP_SECONDS, reset_failed)
                .map_err(|error| {
                    SpawnError::Failed(format!("execution shutdown failed: {error}"))
                })?;
            if !retired.is_empty() {
                mlog!(Warning, "explicit restart replaced an execution host that exited after an unclean close: {retired}");
                Self::note_unclean_close(s, "execution", &retired);
            }
        }
        if storage_changes {
            let retired = self
                .storage
                .stop(NATIVE_SERVICE_STOP_SECONDS, reset_failed)
                .map_err(failed)?;
            if !retired.is_empty() {
                mlog!(
                    Warning,
                    "explicit restart replaced a native storage host whose close was not confirmed: {retired}; its successor opens the storage authority through crash recovery"
                );
                Self::note_unclean_close(s, "native storage", &retired);
            }
            let lease = self.wait_for_stopped_sidecar_release(s);
            if self.storage_lease_blocks_worker(&lease) {
                return Err(SpawnError::StorageLeaseStillHeld(lease));
            }
        }
        if let Some(plan) = &prepared.storage_plan {
            let connection = self.storage.ensure(plan, &env).map_err(failed)?;
            env.insert("TOFU_STORAGE_CONNECTION_FILE".into(), connection);
        }
        if let Some(plan) = &prepared.execution_plan {
            self.execution.ensure(plan, &env).map_err(failed)?;
            env.insert("TOFU_PROCESS_ROLE".into(), "api".into());
        }
        Ok(env)
    }

    pub(super) fn stop_resident_services(&self, s: &mut Inner) -> Result<(), String> {
        self.execution
            .stop(NATIVE_SERVICE_STOP_SECONDS, false)
            .map_err(|e| e.to_string())?;
        self.storage
            .stop(NATIVE_SERVICE_STOP_SECONDS, false)
            .map_err(|e| e.to_string())?;
        s.state.insert("storageRetention".into(), json!({}));
        Ok(())
    }

    pub(super) fn resident_replacement_refusal(&self, prepared: &Prepared) -> String {
        let storage_changes = self
            .storage
            .needs_replacement(prepared.storage_plan.as_ref(), true);
        let execution_changes = self
            .execution
            .needs_replacement(prepared.execution_plan.as_ref(), true);
        let refusal = self.execution.replacement_refusal(
            prepared.execution_plan.as_ref(),
            storage_changes || execution_changes,
        );
        if !refusal.is_empty() {
            return refusal;
        }
        self.storage
            .replacement_refusal(prepared.storage_plan.as_ref(), storage_changes)
    }

    // ── optional front-door child lifecycle (TOFU_FRONT_LISTEN) ───────

    pub(super) fn current_front_door_env(&self, s: &Inner) -> Env {
        let mut env = envpolicy::process_environment();
        env.extend(self.read_project_dotenv());
        env.extend(Self::server_env(s));
        let storage_conn = self.storage.record().str_of("connectionFile").to_owned();
        if !storage_conn.is_empty()
            && !env
                .get("TOFU_STORAGE_CONNECTION_FILE")
                .is_some_and(|value| !value.trim().is_empty())
        {
            env.insert("TOFU_STORAGE_CONNECTION_FILE".into(), storage_conn);
        }
        env
    }

    pub(super) fn front_door_configured(&self, s: &Inner) -> bool {
        let env = self.current_front_door_env(s);
        env.get("TOFU_FRONT_LISTEN")
            .is_some_and(|value| !value.trim().is_empty())
    }

    pub(super) fn stop_front_door(&self, s: &mut Inner) {
        if let Some(mut child) = s.front_door.take() {
            let pid = child.pid;
            let listen = child.spec.listen;
            if let Err(error) = child.stop(front_door::FRONT_DOOR_STOP_GRACE_SECS) {
                mlog!(Warning, "front door pid={pid} stop warning: {error}");
            } else {
                mlog!(Info, "front door pid={pid} on {listen} stopped cleanly");
            }
        }
        let remembered = s.state.obj_of("frontDoor");
        if !remembered.is_empty() {
            front_door::stop_remembered(&remembered, front_door::FRONT_DOOR_STOP_GRACE_SECS);
            s.state.remove("frontDoor");
        }
    }

    pub(super) fn reconcile_front_door(&self, s: &mut Inner) -> String {
        let env = self.current_front_door_env(s);
        let port = self.port(s);
        match FrontDoorSpec::from_env(&self.project, &self.source_root, port, &env) {
            None => {
                self.stop_front_door(s);
                String::new()
            }
            Some(Err(error)) => error,
            Some(Ok(spec)) => {
                if let Some(child) = s.front_door.as_mut() {
                    if child.is_alive() && child.spec == spec {
                        return match child.probe() {
                            Ok(_) => String::new(),
                            Err(error) => format!("front door health probe failed: {error}"),
                        };
                    }
                    mlog!(
                        Warning,
                        "front door pid={} exited or changed configuration; replacing on {}",
                        child.pid,
                        spec.listen
                    );
                }
                self.stop_front_door(s);
                match FrontDoorChild::spawn(
                    spec,
                    &self.project,
                    &self.front_door_log,
                    front_door::FRONT_DOOR_READY_TIMEOUT_SECS,
                ) {
                    Ok(child) => {
                        mlog!(
                            Info,
                            "front door spawned pid={} listen={} upstream={}",
                            child.pid,
                            child.spec.listen,
                            child.spec.upstream
                        );
                        s.state.insert("frontDoor".into(), child.state_record());
                        s.front_door = Some(child);
                        String::new()
                    }
                    Err(error) => format!("front door recovery failed: {error}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_binaries::{PreparedBinary, PreparedRuntime};
    use crate::server_binary::PreparedServer;
    use std::fs::OpenOptions;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct ScratchManager {
        dir: PathBuf,
        mgr: Arc<LifecycleManager>,
    }

    impl ScratchManager {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-services-{label}-{}-{:?}",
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

    fn dummy_runtime(dir: &std::path::Path) -> PreparedRuntime {
        PreparedRuntime {
            server: PreparedServer {
                binary: dir.join("tofu-server"),
                sha256: "a".repeat(64),
                source_revision: None,
                fingerprints_path: dir.join("data/fingerprints.json"),
            },
            engine: PreparedBinary {
                name: "tofu-engine",
                binary: dir.join("tofu-engine"),
                sha256: "b".repeat(64),
            },
            sql_authority: None,
            source_revision: None,
            source_root: None,
            generation: "gen-test".into(),
        }
    }

    #[test]
    fn storage_retention_active_clears_stale_state_when_no_ready_host_exists() {
        let fx = ScratchManager::new("retention");
        let mut s = fx.mgr.lock();

        // Empty retention is inactive.
        assert!(!fx.mgr.storage_retention_active(&mut s));

        // Stale retention with no live storage host clears itself and returns false.
        s.state.insert(
            "storageRetention".into(),
            json!({"reason": "previous prep failed", "engineSha256": "deadbeef"}),
        );
        assert!(!fx.mgr.storage_retention_active(&mut s));
        assert!(s.state.obj_of("storageRetention").is_empty());
    }

    #[test]
    fn prepare_resident_services_refuses_missing_retained_host_and_unshared_execution() {
        let fx = ScratchManager::new("prepare-refuse");
        let runtime = dummy_runtime(&fx.dir);
        let env = Env::new();

        // Retaining storage without a ready host fails closed.
        let retain_err = fx
            .mgr
            .prepare_resident_services(&env, false, true, Some(&runtime))
            .unwrap_err();
        assert_eq!(
            retain_err,
            "no ready storage host of this manager can be retained"
        );

        // Enabling execution when storage is external/disabled and no connection file exists fails closed.
        let mut no_storage_env = Env::new();
        no_storage_env.insert("TOFU_STORAGE_BACKEND".into(), "postgres".into());
        no_storage_env.insert("DATABASE_URL".into(), "postgres://localhost/test".into());
        let exec_err = fx
            .mgr
            .prepare_resident_services(&no_storage_env, true, false, Some(&runtime))
            .unwrap_err();
        assert_eq!(
            exec_err,
            "Independent execution requires a shared storage endpoint"
        );
    }

    #[test]
    fn ensure_resident_services_defers_on_foreign_storage_lease_and_stop_clears_retention() {
        let fx = ScratchManager::new("lease-and-stop");
        let mut s = fx.mgr.lock();

        // Seed a storage record whose plan differs from prepared so storage_changes == true,
        // and hold the OS flock on .storage-sidecar.lock with an offline_maintenance stamp.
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
        lock_file.lock().expect("acquire exclusive flock");
        std::fs::write(
            storage_dir.join(".storage-sidecar-lease.json"),
            json!({
                "owner_kind": "offline_maintenance",
                "owner_label": "SQLite deep clean",
                "host": crate::procfs::hostname(),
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
        let err = fx
            .mgr
            .ensure_resident_services(&mut s, &prepared, false)
            .unwrap_err();
        match err {
            SpawnError::StorageLeaseStillHeld(lease) => {
                assert!(lease.truthy("held"));
                assert_eq!(lease.str_of("kind"), "offline_maintenance");
                assert_eq!(lease.str_of("label"), "SQLite deep clean");
            }
            SpawnError::Failed(other) => {
                panic!("expected StorageLeaseStillHeld, got Failed({other})")
            }
        }
        lock_file.unlock().expect("unlock flock explicitly");
        drop(lock_file);

        // stop_resident_services succeeds when idle and clears storageRetention.
        s.state
            .insert("storageRetention".into(), json!({"reason": "retained"}));
        assert_eq!(fx.mgr.stop_resident_services(&mut s), Ok(()));
        assert!(s.state.obj_of("storageRetention").is_empty());
    }

    #[test]
    fn note_unclean_close_attributes_only_in_progress_restarts_and_front_door_env_composes() {
        let fx = ScratchManager::new("unclean-and-front-door");
        let mut s = fx.mgr.lock();

        // In-progress restart records unclean closes.
        s.state.insert(
            "lastRestart".into(),
            json!({"source": "deploy", "outcome": "started"}),
        );
        LifecycleManager::note_unclean_close(&mut s, "execution", "sigkill fallback");
        LifecycleManager::note_unclean_close(&mut s, "native storage", "pipe eof");
        let closes = s.state["lastRestart"]["uncleanCloses"]
            .as_array()
            .expect("uncleanCloses array");
        assert_eq!(closes.len(), 2);
        assert_eq!(closes[0]["service"], "execution");
        assert_eq!(closes[0]["detail"], "sigkill fallback");
        assert_eq!(closes[1]["service"], "native storage");

        // Settled restart ignores subsequent unclean-close notes.
        s.state["lastRestart"]["outcome"] = json!("completed");
        LifecycleManager::note_unclean_close(&mut s, "execution", "ignored");
        assert_eq!(
            s.state["lastRestart"]["uncleanCloses"]
                .as_array()
                .expect("still 2")
                .len(),
            2
        );

        // Front-door env inherits connectionFile from storage record only when unset.
        crate::json::write_private_atomic(
            &fx.mgr.storage.state_path,
            &json!({
                "format": fx.mgr.storage.record_format(),
                "projectPath": fx.mgr.project.to_string_lossy(),
                "connectionFile": fx.mgr.storage.connection_path().to_string_lossy(),
                "state": "ready",
            }),
        )
        .expect("write storage record");
        assert!(!fx.mgr.front_door_configured(&s));
        let env_inherited = fx.mgr.current_front_door_env(&s);
        assert_eq!(
            env_inherited
                .get("TOFU_STORAGE_CONNECTION_FILE")
                .map(String::as_str),
            Some(fx.mgr.storage.connection_path().to_string_lossy().as_ref())
        );

        // Malformed TOFU_FRONT_LISTEN surfaces explicit error from reconcile_front_door.
        s.state.insert(
            "serverEnv".into(),
            json!({
                "TOFU_FRONT_LISTEN": "bad-addr",
                "TOFU_STORAGE_CONNECTION_FILE": "/explicit/conn.json",
            }),
        );
        assert!(fx.mgr.front_door_configured(&s));
        let env_explicit = fx.mgr.current_front_door_env(&s);
        assert_eq!(
            env_explicit
                .get("TOFU_STORAGE_CONNECTION_FILE")
                .map(String::as_str),
            Some("/explicit/conn.json")
        );
        let fd_err = fx.mgr.reconcile_front_door(&mut s);
        assert!(
            fd_err.contains("TOFU_FRONT_LISTEN"),
            "expected TOFU_FRONT_LISTEN error, got: {fd_err}"
        );

        // Clearing TOFU_FRONT_LISTEN clears remembered frontDoor record.
        s.state.insert("serverEnv".into(), json!({}));
        s.state
            .insert("frontDoor".into(), json!({"pid": 999_999_999}));
        assert_eq!(fx.mgr.reconcile_front_door(&mut s), "");
        assert!(s.state.get("frontDoor").is_none());
    }
}
