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
