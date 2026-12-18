//! Resident storage and execution service coordination.

use super::storage_selection::configured_scope_id;
use super::{Inner, LifecycleManager, Prepared, SpawnError, RETAINED_ENGINE_ENVIRONMENT};
use crate::envpolicy::Env;
use crate::json::ObjectExt;
use crate::mlog;
use crate::native_engine;
use crate::resident::{ServiceError, NATIVE_SERVICE_STOP_SECONDS};
use crate::resource_policy::{configured_storage_connection, deployment_storage_backend};
use serde_json::{json, Value};
use tofu_contracts::MANAGED_EXECUTION_STATE_FILE_ENV;

impl LifecycleManager {
    // ── resident services ──────────────────────────────────────────────

    pub(super) fn storage_retention_active(&self, s: &mut Inner, environment: &Env) -> bool {
        if !s.state.truthy("storageRetention") {
            return false;
        }
        let Some(plan) = self.storage.retained_plan() else {
            mlog!(Warning, "retained storage host is no longer ready; the next launch prepares the current storage generation");
            s.state.insert("storageRetention".into(), json!({}));
            return false;
        };
        let refusal = self.retained_engine_refusal(&plan, environment);
        if !refusal.is_empty() {
            mlog!(Warning, "retained storage host can no longer serve this source; the next launch prepares the current storage generation: {refusal}");
            s.state.insert("storageRetention".into(), json!({}));
            return false;
        }
        true
    }

    fn retained_engine_refusal(&self, plan: &Value, environment: &Env) -> String {
        if configured_storage_connection(environment).is_some() {
            return "this launch uses an externally supplied storage connection".into();
        }
        let selected_dir = crate::resource_policy::persistent_data_path(&self.project, environment);
        let retained_dir = plan
            .get("dataRoot")
            .and_then(Value::as_str)
            .map(std::path::Path::new);
        if retained_dir != Some(selected_dir.as_path()) {
            return format!(
                "the retained storage host is not bound to the selected data directory {}",
                selected_dir.display()
            );
        }
        let backend = match deployment_storage_backend(&self.project, environment) {
            Ok(backend) => backend,
            Err(error) => return error,
        };
        if plan
            .get("backend")
            .and_then(Value::as_str)
            .unwrap_or("tofudb")
            != backend
        {
            return format!("the retained storage host uses a different backend than {backend}");
        }
        let scope_matches = |key, field| {
            configured_scope_id(environment, key).is_ok_and(|expected| match plan.get(field) {
                Some(value) => value.as_u64() == Some(expected),
                None => expected == 1,
            })
        };
        if !scope_matches("TOFUDB_OWNER_ID", "ownerId")
            || (backend == "tofudb" && !scope_matches("TOFUDB_TENANT_ID", "tenantId"))
        {
            return "the retained storage host uses a different owner or tenant".into();
        }
        let source = native_engine::engine_source_root(&self.project, environment);
        native_engine::retention_refusal_for_source(&self.project, &source, plan)
    }

    /// Prepare every generation before replacing any serving process.
    pub(super) fn prepare_resident_services(
        &self,
        environment: &Env,
        execution_enabled: bool,
        retain_storage: bool,
        runtime: Option<&crate::runtime_binaries::PreparedRuntime>,
        engine_preflight: Option<&crate::preparation::Preflight>,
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
            let refusal = self.retained_engine_refusal(&plan, &env);
            if !refusal.is_empty() {
                return Err(refusal);
            }
            if let Some(sha) = plan
                .get("binarySha256")
                .and_then(Value::as_str)
                .filter(|sha| !sha.is_empty())
            {
                env.insert(RETAINED_ENGINE_ENVIRONMENT.into(), sha.to_owned());
            }
            Some(plan)
        } else {
            let plan = self.storage.prepare(&env)?;
            if let (Some(preflight), Some(plan)) = (engine_preflight, &plan) {
                preflight.verify_storage_plan(plan)?;
            }
            plan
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
            if configured_storage_connection(&execution_env).is_none() {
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
        // This path is a launch binding issued by this manager, never forwarded.
        env.remove(MANAGED_EXECUTION_STATE_FILE_ENV);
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
        }
        if let Some(plan) = &prepared.storage_plan {
            if storage_changes {
                let data_dir = crate::resource_policy::persistent_data_path(&self.project, &env);
                let lease = self.wait_for_stopped_sidecar_release_at(&data_dir);
                if self.storage_lease_blocks_worker(&lease) {
                    return Err(SpawnError::StorageLeaseStillHeld(lease));
                }
            }
            let connection = self.storage.ensure(plan, &env).map_err(failed)?;
            env.insert("TOFU_STORAGE_CONNECTION_FILE".into(), connection);
        }
        if let Some(plan) = &prepared.execution_plan {
            let state_file = self.execution.ensure(plan, &env).map_err(failed)?;
            env.insert("TOFU_PROCESS_ROLE".into(), "api".into());
            env.insert(MANAGED_EXECUTION_STATE_FILE_ENV.into(), state_file);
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
    fn worker_without_a_manager_resident_does_not_inherit_a_state_file_binding() {
        let fx = ScratchManager::new("no-execution-control");
        let prepared = Prepared {
            environment: Env::from([
                ("TOFU_PROCESS_ROLE".into(), "api".into()),
                (
                    MANAGED_EXECUTION_STATE_FILE_ENV.into(),
                    "/foreign/execution-service.json".into(),
                ),
            ]),
            storage_plan: None,
            execution_plan: None,
            server: None,
            runtime: None,
        };
        let mut state = fx.mgr.lock();
        let Ok(env) = fx
            .mgr
            .ensure_resident_services(&mut state, &prepared, false)
        else {
            panic!("preparation without resident hosts must succeed");
        };
        assert_eq!(
            env.get("TOFU_PROCESS_ROLE").map(String::as_str),
            Some("api")
        );
        assert!(!env.contains_key(MANAGED_EXECUTION_STATE_FILE_ENV));
    }

    #[test]
    fn storage_retention_active_clears_stale_state_when_no_ready_host_exists() {
        let fx = ScratchManager::new("retention");
        let mut s = fx.mgr.lock();

        // Empty retention is inactive.
        assert!(!fx.mgr.storage_retention_active(&mut s, &Env::new()));

        // Stale retention with no live storage host clears itself and returns false.
        s.state.insert(
            "storageRetention".into(),
            json!({"reason": "previous prep failed", "engineSha256": "deadbeef"}),
        );
        assert!(!fx.mgr.storage_retention_active(&mut s, &Env::new()));
        assert!(s.state.obj_of("storageRetention").is_empty());
    }

    #[test]
    fn external_selection_allows_refreshing_the_connection_document() {
        use sha2::Digest;

        let fx = ScratchManager::new("connection-refresh");
        let file = fx.dir.join("connection.json");
        std::fs::write(
            &file,
            json!({"port": 18443, "tenantId": 1, "token": "a".repeat(32)}).to_string(),
        )
        .unwrap();
        let mut env = Env::from([(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            "connection.json".into(),
        )]);
        assert!(fx
            .mgr
            .verify_recovery_storage_selection(&mut env, None)
            .unwrap_err()
            .contains("no admitted scope"));
        let selection = fx.mgr.prepare_storage_selection(&mut env, None).unwrap();
        assert!(!selection.local_lease);
        let admitted = json!(selection.fingerprint);
        let old_path_only = json!(hex::encode(sha2::Sha256::digest(
            json!({"backend": null, "connectionFile": file, "owner": 1, "tenant": null, "version": 1})
                .to_string().as_bytes()
        )));
        assert!(fx
            .mgr
            .verify_recovery_storage_selection(&mut env, Some(&old_path_only))
            .is_err());
        std::fs::write(
            &file,
            json!({"port": 18444, "ownerId": 1, "tenantId": 1, "token": "b".repeat(32)})
                .to_string(),
        )
        .unwrap();
        env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), "sqlite".into());
        let refreshed = fx
            .mgr
            .verify_recovery_storage_selection(&mut env, Some(&admitted))
            .unwrap();
        assert!(!refreshed.local_lease);
        assert_eq!(admitted, json!(refreshed.fingerprint));
        env.insert(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            "replacement.json".into(),
        );
        assert!(fx
            .mgr
            .prepare_storage_selection(&mut env, Some(&admitted))
            .is_err());
    }

    #[test]
    fn prepare_resident_services_refuses_missing_retained_host_and_unshared_execution() {
        let fx = ScratchManager::new("prepare-refuse");
        let runtime = dummy_runtime(&fx.dir);
        let env = Env::new();

        // Retaining storage without a ready host fails closed.
        let retain_err = fx
            .mgr
            .prepare_resident_services(&env, false, true, Some(&runtime), None)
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
            .prepare_resident_services(&no_storage_env, true, false, Some(&runtime), None)
            .unwrap_err();
        assert_eq!(
            exec_err,
            "Independent execution requires a shared storage endpoint"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cold_storage_plan_keeps_per_user_data_beside_checkout_control_files() {
        let fx = ScratchManager::new("cold-auto-layout");
        let intree = fx.dir.join("data");
        std::fs::remove_file(intree.join(".keep")).unwrap();
        std::fs::write(intree.join(crate::manager::MANAGER_STATE_FILE), "{}").unwrap();
        std::fs::write(intree.join(crate::datapaths::FRONTEND_BUILD_LOCK_FILE), "").unwrap();
        let per_user = fx.dir.join("per-user");
        let data_root = per_user.join("Tofu/data");
        let authority = data_root.join("tofudb-authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("CONTROL"), "existing store").unwrap();
        std::fs::create_dir(fx.dir.join("contracts")).unwrap();
        std::fs::write(
            fx.dir.join("contracts/native_storage_connection_v2.json"),
            "{}",
        )
        .unwrap();
        let engine = fx.dir.join("target/release/tofu-db");
        crate::write_executable(&engine, "#!/bin/sh\nexit 0\n");

        let server_env = Env::from([
            ("TOFU_DATA_DIR".into(), String::new()),
            ("TOFU_DATA_LAYOUT".into(), "auto".into()),
            (
                "XDG_DATA_HOME".into(),
                per_user.to_string_lossy().into_owned(),
            ),
            ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into()),
        ]);
        let prepared_env = fx.mgr.worker_environment(&server_env, 15000).unwrap();
        let runtime = dummy_runtime(&fx.dir);
        let prepared = fx
            .mgr
            .prepare_resident_services(&prepared_env, false, false, Some(&runtime), None)
            .unwrap();
        let storage = prepared.storage_plan.unwrap();
        assert_eq!(storage["dataRoot"], json!(data_root));
        assert_eq!(storage["dataDirectory"], json!(authority));
        assert_eq!(
            std::fs::read(authority.join("CONTROL")).unwrap(),
            b"existing store"
        );
        assert!(!intree.join("tofudb-authority").exists());
    }

    #[cfg(unix)]
    #[test]
    fn retained_storage_requires_the_selected_runtime_snapshot_contract() {
        use std::fs;

        let fx = ScratchManager::new("retained-contract");
        let source = fx.dir.join("snapshot");
        fs::create_dir_all(source.join("packages/tofu-db")).unwrap();
        fs::write(
            source.join("packages/tofu-db/Cargo.toml"),
            "[package]\nname = \"tofu-db\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(source.join("contracts")).unwrap();
        for contract in native_engine::APPLICATION_STORAGE_CONTRACTS {
            fs::write(source.join(contract), "{}").unwrap();
        }
        let mut runtime = dummy_runtime(&fx.dir);
        runtime.source_root = Some(source.clone());

        let engine = fx.dir.join("target/release/tofu-db");
        crate::write_executable(
            &engine,
            r#"#!/bin/bash
exec -a "$0" /bin/bash -c '
  echo "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":12345}"
  while read -r line; do :; done
' "$@"
"#,
        );
        let digest = crate::certification::sha256_file(&engine).unwrap();
        let plan = json!({
            "implementation": "rust",
            "backend": "tofudb",
            "binary": engine,
            "binarySha256": digest,
            "dataRoot": fx.dir.join("data"),
            "dataDirectory": fx.dir.join("data/tofudb-authority"),
        });
        let environment = Env::new();
        fx.mgr.storage.ensure(&plan, &environment).unwrap();
        let prepare = || {
            fx.mgr
                .prepare_resident_services(&environment, false, true, Some(&runtime), None)
        };
        let missing = prepare();
        fs::write(
            engine.with_file_name("build.json"),
            json!({
                "binary_sha256": digest,
                "storage_contract_sha256": native_engine::storage_contract_sha256(&source).unwrap(),
            })
            .to_string(),
        )
        .unwrap();
        let compatible = prepare();
        let effective_environment = runtime.apply(&environment);
        let mut state = fx.mgr.lock();
        state
            .state
            .insert("storageRetention".into(), json!({"reason": "retained"}));
        let active_before_drift = fx
            .mgr
            .storage_retention_active(&mut state, &effective_environment);
        let mut replacement_environment = effective_environment.clone();
        replacement_environment.insert(
            "TOFU_DATA_DIR".into(),
            fx.dir
                .join("replacement/data")
                .to_string_lossy()
                .into_owned(),
        );
        let replacement = fx.mgr.prepare_resident_services(
            &replacement_environment,
            false,
            true,
            Some(&runtime),
            None,
        );
        assert!(replacement.unwrap_err().contains("selected data directory"));
        let mut different_backend = effective_environment.clone();
        different_backend.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), "sqlite".into());
        let refusal = fx.mgr.retained_engine_refusal(&plan, &different_backend);
        assert!(refusal.contains("different backend"), "{refusal}");
        let mut different_owner = effective_environment.clone();
        different_owner.insert("TOFUDB_OWNER_ID".into(), "2".into());
        let refusal = fx.mgr.retained_engine_refusal(&plan, &different_owner);
        assert!(refusal.contains("different owner or tenant"), "{refusal}");
        let mut external_environment = effective_environment.clone();
        external_environment.insert(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            "external.json".into(),
        );
        let active_with_external = fx
            .mgr
            .storage_retention_active(&mut state, &external_environment);
        assert!(state.state.obj_of("storageRetention").is_empty());
        let external_plan = fx.mgr.prepare_resident_services(
            &external_environment,
            false,
            false,
            Some(&runtime),
            None,
        );
        state
            .state
            .insert("storageRetention".into(), json!({"reason": "retained"}));
        fs::write(source.join("contracts/tofudb_ir_v1.json"), "{\"v\":2}").unwrap();
        let mismatch = prepare();
        let active_after_drift = fx
            .mgr
            .storage_retention_active(&mut state, &effective_environment);
        assert!(fx.mgr.storage.retained_plan().is_some());
        fx.mgr.storage.stop(2.0, false).unwrap();

        assert!(missing
            .unwrap_err()
            .contains("whose storage contract is not recorded"));
        assert_eq!(compatible.unwrap().storage_plan, Some(plan));
        assert!(active_before_drift);
        assert!(!active_with_external);
        let external_plan = external_plan.unwrap();
        assert!(external_plan.storage_plan.is_none());
        assert_eq!(
            configured_storage_connection(&external_plan.environment),
            Some("external.json")
        );
        assert!(!active_after_drift);
        assert!(state.state.obj_of("storageRetention").is_empty());
        assert!(mismatch
            .unwrap_err()
            .contains("this source needs storage contract"));
    }

    #[test]
    #[cfg(unix)]
    fn storage_preflight_binds_cold_and_restart_plans_across_file_replacement() {
        use crate::preparation::{run_frontend_preflight, Parts};
        use std::fs;

        let fx = ScratchManager::new("preflight-drift");
        let runtime = dummy_runtime(&fx.dir);
        let authority = fx.dir.join("data/tofudb-authority");
        fs::create_dir_all(&authority).unwrap();
        fs::write(authority.join("CONTROL"), "fixture control").unwrap();
        fs::create_dir_all(fx.dir.join("contracts")).unwrap();
        fs::write(
            fx.dir.join("contracts/native_storage_connection_v2.json"),
            "{}",
        )
        .unwrap();
        let cli = fx.dir.join("tofu");
        let engine = fx.dir.join("target/release/tofu-db");
        let mut env = Env::from([
            ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into()),
            ("TOFU_DATA_LAYOUT".into(), "intree".into()),
            ("TOFU_CLI_BINARY".into(), cli.to_string_lossy().into_owned()),
        ]);
        for (parts, legacy) in [
            (Parts::All, false),
            (Parts::StorageEngine, false),
            (Parts::StorageEngine, true),
        ] {
            crate::write_executable(&engine, "#!/bin/sh\nexit 0\n");
            let sha = crate::certification::sha256_file(&engine).unwrap();
            let decision = if legacy {
                json!({"decision": "kept"})
            } else {
                json!({"decision": "current", "deployedBinarySha256": sha})
            };
            crate::write_executable(
                &cli,
                &format!("#!/bin/sh\necho 'TOFU_ENGINE_DECISION {decision}'\n"),
            );
            let preflight = run_frontend_preflight(&fx.dir, &fx.dir, &mut env, "test", parts, None);
            assert!(preflight.ready, "{}", preflight.error);
            assert_eq!(Value::Object(preflight.engine_decision.clone()), decision);
            let prepare = || {
                fx.mgr.prepare_resident_services(
                    &env,
                    false,
                    false,
                    Some(&runtime),
                    Some(&preflight),
                )
            };
            let plan = prepare().unwrap().storage_plan.unwrap();
            assert_eq!(plan["binarySha256"], sha);
            assert_eq!(prepare().unwrap().storage_plan.as_ref(), Some(&plan));
            let other = engine.with_extension("new");
            crate::write_executable(&other, "#!/bin/sh\nexit 1\n");
            fs::rename(other, &engine).unwrap();
            let error = prepare().unwrap_err();
            assert!(error.contains("changed during preflight"), "{error}");
        }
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
    fn note_unclean_close_attributes_only_in_progress_restarts() {
        let fx = ScratchManager::new("unclean-close-restarts");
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
    }
}
