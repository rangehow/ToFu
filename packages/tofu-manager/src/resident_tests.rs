use super::*;
use crate::write_executable;
use std::sync::atomic::{AtomicU64, Ordering};

fn temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let id = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("tofu-resident-{label}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn explicit_env_validates_and_selects_the_native_binary() {
    let root = temp_dir("explicit-env");
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let bin = root.join("bin/tofu-engine");
    write_executable(&bin, "#!/bin/sh\nexit 0\n");

    let mut env = Env::new();
    env.insert(
        EXECUTION_ENGINE_BIN_ENV.into(),
        bin.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_execution_runtime(&project, None, &env).unwrap(),
        std::fs::canonicalize(&bin).unwrap()
    );

    let non_exec = root.join("not-executable");
    std::fs::write(&non_exec, "not a binary").unwrap();
    env.insert(
        EXECUTION_ENGINE_BIN_ENV.into(),
        non_exec.to_string_lossy().into_owned(),
    );
    let err = resolve_execution_runtime(&project, None, &env).unwrap_err();
    assert!(err.contains(EXECUTION_ENGINE_BIN_ENV), "{err}");

    env.insert(
        EXECUTION_ENGINE_BIN_ENV.into(),
        root.join("missing-bin").to_string_lossy().into_owned(),
    );
    let err = resolve_execution_runtime(&project, None, &env).unwrap_err();
    assert!(err.contains(EXECUTION_ENGINE_BIN_ENV), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn explicit_sql_authority_env_selects_the_prepared_generation() {
    let root = temp_dir("sql-authority-env");
    let project = root.join("project");
    std::fs::create_dir_all(project.join("target/release")).unwrap();
    let local = project.join("target/release/tofu-sql-authority");
    write_executable(&local, "#!/bin/sh\nexit 0\n");
    let prepared = root.join("generation/tofu-sql-authority");
    write_executable(&prepared, "#!/bin/sh\nexit 0\n");

    let mut env = Env::new();
    env.insert(
        "TOFU_SQL_AUTHORITY_BIN".into(),
        prepared.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_sql_authority(&project, &env).unwrap(),
        std::fs::canonicalize(&prepared).unwrap()
    );

    env.insert(
        "TOFU_SQL_AUTHORITY_BIN".into(),
        root.join("missing").to_string_lossy().into_owned(),
    );
    let error = resolve_sql_authority(&project, &env).unwrap_err();
    assert!(error.contains("TOFU_SQL_AUTHORITY_BIN"), "{error}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn new_service_id_produces_unique_uuidv4_hex() {
    let first = new_service_id().unwrap();
    let second = new_service_id().unwrap();
    assert_eq!(first.len(), 32);
    assert_eq!(second.len(), 32);
    assert_ne!(first, second);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(&first[12..13], "4");
    assert!(matches!(&first[16..17], "8" | "9" | "a" | "b"));
}

#[test]
fn auto_discovery_uses_native_execution_for_each_storage_backend() {
    let root = temp_dir("auto-discover");
    let source = root.join("source");
    let source_bin = source.join("target/release/tofu-engine");
    write_executable(&source_bin, "#!/bin/sh\nexit 0\n");

    let mut env = Env::new();
    env.insert("PATH".into(), String::new());

    let project = root.join("project");
    for backend in ["tofudb", "sqlite", "postgres"] {
        env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), backend.into());
        assert_eq!(
            resolve_execution_runtime(&project, Some(&source), &env).unwrap(),
            std::fs::canonicalize(&source_bin).unwrap(),
            "{backend}"
        );
    }

    // Project-local release binary takes precedence over source_root.
    let local_bin = project.join("target/release/tofu-engine");
    write_executable(&local_bin, "#!/bin/sh\nexit 0\n");
    assert_eq!(
        resolve_execution_runtime(&project, Some(&source), &env).unwrap(),
        std::fs::canonicalize(&local_bin).unwrap()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ensure_refuses_legacy_and_incomplete_launch_plans() {
    let project = temp_dir("invalid-launch-plan");
    let service = ResidentService::new(Kind::Execution, &project);
    let legacy = json!({"implementation": "python", "python": "python3"});
    let error = service.ensure(&legacy, &Env::new()).unwrap_err();
    assert!(error
        .to_string()
        .contains("must select a native Rust binary"));
    let incomplete = json!({"implementation": "rust"});
    let error = service.ensure(&incomplete, &Env::new()).unwrap_err();
    assert!(error.to_string().contains("plan has no binary"));
    assert!(!service.state_path.exists());
    assert!(!service.lock_path.exists());
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn external_storage_readiness_uses_its_selected_connection_document() {
    let project = temp_dir("external-storage");
    std::fs::create_dir_all(project.join("data")).unwrap();
    let managed = ResidentService::new(Kind::Storage, &project);
    write_private_atomic(
        &managed.state_path,
        &json!({
            "format": managed.record_format(),
            "projectPath": project,
            "state": "failed",
            "error": "fixture"
        }),
    )
    .unwrap();
    let external = project.join("data/sql-storage-connection.json");
    write_private_atomic(&external, &json!({"port": 14567})).unwrap();
    write_private_atomic(&managed.connection_path(), &json!({"port": 14568})).unwrap();
    write_executable(&project.join("tofu-engine"), "#!/bin/sh\nexit 0\n");
    let env = Env::from([
        (EXECUTION_ENGINE_BIN_ENV.into(), "tofu-engine".into()),
        (
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            "data/sql-storage-connection.json".into(),
        ),
    ]);
    let execution = ResidentService::new(Kind::Execution, &project);
    let plan = execution.prepare(&env).unwrap().unwrap();
    assert_eq!(plan["storageConfig"], json!(external));
    let selected = Path::new(plan["storageConfig"].as_str().unwrap());
    assert!(wait_for_storage_config(&project, selected).is_ok());
    let error = wait_for_storage_config(&project, &managed.connection_path()).unwrap_err();
    assert!(error.to_string().contains("fixture"));
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn rust_engine_lifecycle_prepublishes_before_exec_and_stops_cleanly() {
    let root = temp_dir("rust-lifecycle");
    let project = root.join("project");
    std::fs::create_dir_all(project.join("data")).unwrap();
    std::fs::create_dir_all(project.join("logs")).unwrap();
    let storage_cfg = project.join("data/native-storage-connection.json");
    std::fs::write(
        &storage_cfg,
        json!({"host": "127.0.0.1", "port": 15432, "ownerId": 1, "token": "0123456789abcdef0123456789abcdef"}).to_string(),
    )
    .unwrap();

    let fake_engine = root.join("tofu-engine");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/resident_engine.rs");
    let build =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg("--edition=2021")
            .arg(fixture)
            .arg("-o")
            .arg(&fake_engine)
            .output()
            .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let mut env = Env::new();
    env.insert(
        EXECUTION_ENGINE_BIN_ENV.into(),
        fake_engine.to_string_lossy().into_owned(),
    );
    env.insert(
        "TOFU_STORAGE_CONNECTION_FILE".into(),
        storage_cfg.to_string_lossy().into_owned(),
    );
    if let Ok(path) = std::env::var("PATH") {
        env.insert("PATH".into(), path);
    }

    let service = ResidentService::new(Kind::Execution, &project);
    let plan = service.prepare(&env).unwrap().unwrap();
    assert_eq!(plan["implementation"], "rust");
    assert_eq!(plan["binarySha256"].as_str().unwrap().len(), 64);

    let result_path = service.ensure(&plan, &env).unwrap();
    assert_eq!(result_path, service.state_path.to_string_lossy());

    let record = service.record();
    assert_eq!(record.str_of("implementation"), "rust");
    assert_eq!(record.str_of("state"), "ready");
    assert!(service.host_matches(&record));
    assert!(!service.needs_replacement(Some(&plan), false));
    assert!(service.exec_retained_descriptor().is_some());

    // Second ensure with identical plan reuses the running process!
    let pid_before = record.i64_of("pid").unwrap();
    service.ensure(&plan, &env).unwrap();
    assert_eq!(service.record().i64_of("pid").unwrap(), pid_before);

    // The engine confirms clean exit before a fork copy of its lease closes.
    std::thread::scope(|threads| {
        let (completed, result) = std::sync::mpsc::channel();
        let service = &service;
        threads.spawn(move || completed.send(service.stop(10.0, false)).unwrap());
        let deadline = Deadline::after(10.0);
        while (service.record().str_of("state") != "stopped" || procfs::pid_is_alive(pid_before))
            && !deadline.expired()
        {
            sleep(0.02);
        }
        let stopped = service.record().str_of("state") == "stopped";
        let still_leased = matches!(
            acquire_service_lock(&service.lock_path),
            Err(ServiceError::Draining(_))
        );
        let before_release = result.recv_timeout(std::time::Duration::from_millis(100));
        std::fs::write(
            service.state_path.with_file_name("release-engine-lease"),
            [],
        )
        .unwrap();
        assert!(stopped, "the engine did not publish a clean stop");
        assert!(!procfs::pid_is_alive(pid_before), "the engine did not exit");
        assert!(still_leased, "the fork fixture did not retain its lease");
        assert!(
            matches!(before_release, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            "the manager returned before the closed engine's lease became available: {before_release:?}"
        );
        assert_eq!(result.recv().unwrap().unwrap(), "");
    });
    assert!(service.record().is_empty());
    assert!(!procfs::pid_is_alive(pid_before));

    let _ = std::fs::remove_dir_all(&root);
}
#[test]
fn storage_plan_targets_the_managed_engine_and_private_paths() {
    let root = temp_dir("storage-plan");
    let project = root.join("project");
    let authority = project.join("data/tofudb-authority");
    std::fs::create_dir_all(&authority).unwrap();
    std::fs::write(authority.join("CONTROL"), "fixture control").unwrap();
    let engine = project.join("target/release/tofu-db");
    write_executable(&engine, "#!/bin/sh\nexit 0\n");

    let mut env = Env::new();
    env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into());
    env.insert("TOFU_DATA_LAYOUT".into(), "intree".into());
    env.insert("TOFUDB_OWNER_ID".into(), "7".into());
    env.insert("TOFUDB_TENANT_ID".into(), "3".into());

    let plan = prepare_rust_storage_plan(&project, &env).unwrap().unwrap();
    assert_eq!(plan["implementation"], "rust");
    assert_eq!(plan["ownerId"], 7);
    assert_eq!(plan["tenantId"], 3);
    assert_eq!(plan["binarySha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        plan["dataDirectory"].as_str().unwrap(),
        project.join("data/tofudb-authority").to_string_lossy()
    );
    assert!(std::path::Path::new(plan["searchProjectionDirectory"].as_str().unwrap()).is_dir());
    assert!(std::path::Path::new(plan["backupDirectory"].as_str().unwrap()).is_dir());
    assert!(plan["storageConfig"]
        .as_str()
        .unwrap()
        .ends_with("data/native-storage-connection.json"));

    // A damaged slot must fail before a probe or live start can run it.
    let staged = Path::new(plan["binary"].as_str().unwrap());
    assert_ne!(staged, engine);
    let replacement = project.join("tampered");
    write_executable(&replacement, "#!/bin/sh\necho ran > tampered-ran\nexit 1\n");
    std::fs::rename(replacement, staged).unwrap();
    let service = ResidentService::new(Kind::Storage, &project);
    assert!(verify_storage_binary(&plan).is_err());
    assert!(service
        .probe_generation(Some(&plan), &env)
        .unwrap_err()
        .contains("engine changed"));
    assert!(service
        .ensure(&plan, &env)
        .unwrap_err()
        .to_string()
        .contains("engine changed"));
    assert!(!project.join("tampered-ran").exists());
    assert!(!service.state_path.exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn storage_without_a_digest_cannot_skip_the_probe_or_launch() {
    let project = temp_dir("storage-no-digest");
    let engine = project.join("tofu-db");
    write_executable(&engine, "#!/bin/sh\necho ran > unprepared-ran\nexit 1\n");
    let service = ResidentService::new(Kind::Storage, &project);
    let plan = json!({
        "implementation": "rust",
        "binary": engine,
        "dataDirectory": project.join("authority"),
    });
    let probe = service.probe_generation(Some(&plan), &Env::new());
    let launch = service.ensure(&plan, &Env::new());
    assert!(!project.join("unprepared-ran").exists());
    assert!(probe.unwrap_err().contains("SHA-256"));
    assert!(launch.unwrap_err().to_string().contains("SHA-256"));
    assert!(!service.state_path.exists());
    std::fs::remove_dir_all(project).unwrap();
}

#[test]
fn storage_launch_refuses_an_engine_missing_features_written_after_preflight() {
    let project = temp_dir("storage-feature-at-launch");
    let engine = project.join("tofu-db");
    let source = "a".repeat(64);
    write_executable(
        &engine,
        &format!(
            r#"#!/bin/sh
case "$1" in
--build-info) echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}"}}' ;;
*) echo ran > "$0.invoked"; exit 1 ;;
esac
"#
        ),
    );
    let data_dir = project.join("selected-runtime/data");
    let authority = data_dir.join("tofudb-authority");
    let marker = authority.join("blocks-overflow");
    let plan = json!({
        "implementation": "rust",
        "binary": engine,
        "binarySha256": crate::certification::sha256_file(&engine).unwrap(),
        "dataRoot": data_dir,
        "dataDirectory": authority,
    });
    verify_storage_binary(&plan).unwrap();
    std::fs::create_dir_all(&marker).unwrap();

    let service = ResidentService::new(Kind::Storage, &project);
    let error = service.ensure(&plan, &Env::new()).unwrap_err().to_string();
    assert!(!engine.with_extension("invoked").exists());
    assert!(error.contains("loose-overflow-v1"), "{error}");
    assert!(error.contains(marker.to_str().unwrap()), "{error}");
    assert!(!service.state_path.exists());
    std::fs::remove_dir_all(project).unwrap();
}

#[test]
fn storage_launch_verifies_the_engine_again_after_the_feature_probe() {
    let project = temp_dir("storage-feature-probe-digest");
    let engine = project.join("tofu-db");
    let source = "a".repeat(64);
    write_executable(
        &engine,
        &format!(
            r#"#!/bin/sh
if [ "$1" = --build-info ]; then
mv -- "$0.next" "$0"
echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}","store_features":["loose-overflow-v1"]}}'
fi
"#
        ),
    );
    write_executable(
        &engine.with_extension("next"),
        "#!/bin/sh\necho ran > \"$0.invoked\"\nexit 1\n",
    );
    let data_dir = project.join("runtime/data");
    let authority = data_dir.join("tofudb-authority");
    std::fs::create_dir_all(authority.join("blocks-overflow")).unwrap();
    let plan = json!({
        "implementation": "rust",
        "binary": engine,
        "binarySha256": crate::certification::sha256_file(&engine).unwrap(),
        "dataRoot": data_dir,
        "dataDirectory": authority,
    });

    let service = ResidentService::new(Kind::Storage, &project);
    let error = service.ensure(&plan, &Env::new()).unwrap_err().to_string();
    assert!(error.contains("Prepared storage engine changed"), "{error}");
    assert!(!engine.with_extension("next").exists());
    assert!(!engine.with_extension("invoked").exists());
    assert!(!service.state_path.exists());
    std::fs::remove_dir_all(project).unwrap();
}

#[test]
fn storage_launch_uses_the_probed_bytes_after_cargo_replaces_the_engine() {
    let project = temp_dir("storage-replaced");
    let authority = project.join("data/tofudb-authority");
    std::fs::create_dir_all(&authority).unwrap();
    std::fs::write(authority.join("CONTROL"), "fixture control").unwrap();
    let engine = project.join("target/release/tofu-db");
    write_executable(
        &engine,
        r#"#!/bin/bash
if [ "$1" = init ]; then exit 0; fi
exec -a "$0" /bin/bash -c '
echo "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":12345}"
while read -r line; do :; done
' "$@"
"#,
    );
    let env = Env::from([
        ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into()),
        ("TOFU_DATA_LAYOUT".into(), "intree".into()),
    ]);
    let service = ResidentService::new(Kind::Storage, &project);
    let plan = prepare_rust_storage_plan(&project, &env).unwrap().unwrap();
    service.probe_generation(Some(&plan), &env).unwrap();

    let replacement = engine.with_extension("new");
    write_executable(
        &replacement,
        "#!/bin/sh\necho ran > replacement-ran\nexit 1\n",
    );
    std::fs::rename(replacement, &engine).unwrap();
    assert_ne!(sha256_file(&engine).unwrap(), plan["binarySha256"]);
    let started = service.ensure(&plan, &env);
    assert!(!project.join("replacement-ran").exists(), "{started:?}");
    started.unwrap();
    assert!(service.host_matches(&service.record()));
    assert_eq!(service.stop(2.0, false).unwrap(), "");
    std::fs::remove_dir_all(project).unwrap();
}

#[test]
fn storage_connection_document_carries_the_private_attachment() {
    let root = temp_dir("storage-connection");
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let engine = project.join("tofu-db");
    write_executable(&engine, "#!/bin/sh\nexit 0\n");
    let digest = sha256_file(&engine).unwrap();
    let plan = json!({
        "binary": engine.to_string_lossy(),
        "binarySha256": digest,
        "dataDirectory": project.join("data/tofudb-authority").to_string_lossy(),
        "searchProjectionDirectory": project.join("data/projections").to_string_lossy(),
        "ownerId": 1,
        "tenantId": null,
    });
    let ready = StorageReady::from_record(
        &json!({
            "protocol": 2, "backend": "tofudb", "port": 41234,
        }),
        "tofudb",
    )
    .unwrap();
    let pid = std::process::id() as i64;
    let document = storage_connection_document(
        &project,
        &plan,
        &ready,
        "a".repeat(64).as_str(),
        pid,
        "service",
    )
    .unwrap();
    assert_eq!(document["format"], "tofu.storage-connection/v2");
    assert_eq!(document["protocol"], 2);
    assert_eq!(document["backend"], "tofudb");
    assert_eq!(document["port"], 41234);
    assert_eq!(document["pid"], pid);
    assert_eq!(document["serviceId"], "service");
    assert_eq!(document["projectPath"], project.to_string_lossy().as_ref());
    assert!(document["tenantId"].is_null());
    assert!(document["processStartTime"].as_i64().unwrap() > 0);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sqlite_storage_plan_uses_the_selected_data_root_and_v1_wire_contract() {
    let root = temp_dir("sqlite-storage-plan");
    let project = root.join("project");
    let binary = project.join("target/release/tofu-sql-authority");
    write_executable(&binary, "#!/bin/sh\nexit 0\n");
    let data = root.join("selected/data");
    let env = Env::from([
        ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "sqlite".into()),
        ("TOFU_DATA_DIR".into(), data.to_string_lossy().into_owned()),
    ]);
    let plan = prepare_rust_storage_plan(&project, &env).unwrap().unwrap();
    assert_eq!(plan["backend"], "sqlite");
    assert_eq!(plan["dataDirectory"], json!(data));
    let args = storage_arguments(&binary, &plan).unwrap();
    assert_eq!(
        args[1..],
        [
            "serve",
            "--root",
            data.parent().unwrap().to_str().unwrap(),
            "--backend",
            "sqlite",
        ]
    );
    assert!(StorageReady::from_record(
        &json!({"protocol":2,"backend":"sqlite","port":40000}),
        "sqlite"
    )
    .is_err());
    let ready = StorageReady::from_record(
        &json!({"protocol":"storage.v1","backend":"sqlite","port":40000}),
        "sqlite",
    )
    .unwrap();
    let connection = storage_connection_document(
        &project,
        &plan,
        &ready,
        &"b".repeat(64),
        i64::from(std::process::id()),
        "test",
    )
    .unwrap();
    assert_eq!(connection["protocol"], "storage.v1");
    assert_eq!(connection["backend"], "sqlite");
    assert_eq!(connection["dataDirectory"], json!(data));
    assert!(connection.get("format").is_none());
    assert!(!project.join("data/tofudb-authority").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn managed_storage_shutdown_checks_exit_status_after_stdin_eof_and_manager_exec() {
    let project = temp_dir("storage-eof");
    let binary = project.join("tofu-db");
    write_executable(
        &binary,
        r#"#!/bin/bash
exec -a "$0" /bin/bash -c '
trap "exit 72" TERM
if [ -n "$TOFU_TEST_STORAGE_LEASE_RELEASE" ]; then
    (while [ ! -f "$TOFU_TEST_STORAGE_LEASE_RELEASE" ]; do /bin/sleep 0.02; done) </dev/null >/dev/null 2>&1 &
fi
echo "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":12345}"
while read -r line; do :; done
if [ -n "$TOFU_TEST_STORAGE_GATE" ]; then
    while [ ! -f "$TOFU_TEST_STORAGE_GATE" ]; do /bin/sleep 0.02; done
fi
exit "${TOFU_TEST_STORAGE_EXIT_CODE:-0}"
' "$@"
"#,
    );
    let service = ResidentService::new(Kind::Storage, &project);
    let plan = json!({
        "implementation": "rust",
        "binary": binary,
        "binarySha256": sha256_file(&binary).unwrap(),
        "dataDirectory": project.join("authority"),
    });
    service.ensure(&plan, &Env::new()).unwrap();
    let record = service.record();
    assert!(service.host_matches(&record));
    let pid = record.i64_of("pid").unwrap();

    // An exec retains the recorded control descriptor but loses the in-memory child handle.
    let reloaded = ResidentService::new(Kind::Storage, &project);
    assert_eq!(reloaded.stop(2.0, false).unwrap(), "");
    assert!(!procfs::pid_is_alive(pid));
    assert!(reloaded.record().is_empty());
    assert!(!reloaded.connection_path().exists());

    let env = Env::from([("TOFU_TEST_STORAGE_EXIT_CODE".into(), "47".into())]);
    reloaded.ensure(&plan, &env).unwrap();
    let failure = reloaded.stop(2.0, false).unwrap_err().to_string();
    assert!(failure.contains("47"), "{failure}");
    assert_eq!(reloaded.record().str_of("state"), "draining");
    assert_eq!(reloaded.stop(2.0, false).unwrap_err().to_string(), failure);
    assert_eq!(reloaded.stop(2.0, true).unwrap(), failure);
    assert!(reloaded.record().is_empty());
    assert!(!reloaded.connection_path().exists());

    let gate = project.join("finish-drain");
    let env = Env::from([(
        "TOFU_TEST_STORAGE_GATE".into(),
        gate.to_string_lossy().into_owned(),
    )]);
    reloaded.ensure(&plan, &env).unwrap();
    let interrupted_stop = reloaded.stop(0.0, false);
    let during_drain = reloaded.record();
    let reuse = reloaded.ensure(&plan, &env);
    std::fs::write(gate, []).unwrap();
    assert_eq!(reloaded.stop(2.0, false).unwrap(), "");
    assert!(matches!(interrupted_stop, Err(ServiceError::Draining(_))));
    assert_eq!(during_drain.str_of("state"), "draining");
    assert!(reuse.is_err());
    assert!(reloaded.record().is_empty());

    let release = project.join("release-inherited-lease");
    let env = Env::from([(
        "TOFU_TEST_STORAGE_LEASE_RELEASE".into(),
        release.to_string_lossy().into_owned(),
    )]);
    reloaded.ensure(&plan, &env).unwrap();
    std::thread::scope(|threads| {
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let service = &reloaded;
        threads.spawn(move || {
            completed_tx
                .send(service.stop(NATIVE_SERVICE_STOP_SECONDS, false))
                .unwrap();
        });
        let deadline = Deadline::after(NATIVE_SERVICE_STOP_SECONDS);
        while reloaded.record().str_of("state") != "stopped" && !deadline.expired() {
            sleep(0.02);
        }
        let stopped = reloaded.record().str_of("state") == "stopped";
        let inherited = matches!(
            acquire_service_lock(&reloaded.lock_path),
            Err(ServiceError::Draining(_))
        );
        let before_release = completed_rx.recv_timeout(std::time::Duration::from_millis(100));
        std::fs::write(release, []).unwrap();
        assert!(
            stopped,
            "native process exit must be published before lease cleanup"
        );
        assert!(
            inherited,
            "the fixture must retain the native process lease"
        );
        assert!(
            matches!(
                before_release,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "native stop completed while the old lease was still held: {before_release:?}"
        );
        assert_eq!(completed_rx.recv().unwrap().unwrap(), "");
    });
    assert!(reloaded.record().is_empty());

    // A concurrent fork can retain a copy of the manager's final cleanup
    // descriptor until exec. The completed stop must release its flock.
    let cleanup = reloaded.acquire_released_lease(None).unwrap();
    let duplicate = unsafe { libc::fcntl(cleanup.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    assert!(duplicate >= 0);
    let _fork_copy = RawFdGuard(duplicate);
    drop(cleanup);
    assert!(
        acquire_service_lock(&reloaded.lock_path).is_ok(),
        "a fork copy kept the completed cleanup lease locked"
    );
    let _ = std::fs::remove_dir_all(project);
}
#[test]
fn probe_generation_accepts_a_candidate_that_serves_the_protocol() {
    let root = temp_dir("engine-probe");
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let engine = root.join("tofu-db");
    write_executable(
        &engine,
        concat!(
            "#!/bin/sh\nif [ \"$1\" = init ]; then exit 0; fi\n",
            "echo '{ \"type\": \"storage.ready\", \"protocol\": 2, \"backend\": \"tofudb\", \"port\": 12345 }'\n",
            "echo '{\"nested\":{\"type\":\"storage.ready\"}}'\n",
            "exec /bin/cat >/dev/null\n"
        ),
    );
    let service = ResidentService::new(Kind::Storage, &project);
    let plan = json!({
        "binary": engine.to_string_lossy(),
        "binarySha256": sha256_file(&engine).unwrap(),
    });
    service
        .probe_generation(Some(&plan), &Env::new())
        .expect("candidate should pass the protocol probe");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn probe_and_managed_start_reject_a_ready_record_without_a_listening_port() {
    let root = temp_dir("engine-probe-invalid-port");
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let engine = root.join("tofu-db");
    write_executable(
        &engine,
        concat!(
            "#!/bin/sh\nif [ \"$1\" = init ]; then exit 0; fi\n",
            "echo '{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":0}'\n",
            "exec /bin/cat >/dev/null\n"
        ),
    );
    let service = ResidentService::new(Kind::Storage, &project);
    let plan = json!({
        "implementation": "rust",
        "binary": engine.to_string_lossy(),
        "binarySha256": sha256_file(&engine).unwrap(),
        "dataDirectory": project.join("authority"),
    });
    let environment = Env::new();
    let probe = service.probe_generation(Some(&plan), &environment);
    let launch = service.ensure(&plan, &environment);
    assert!(!service.connection_path().exists());
    assert!(!service.state_path.exists());
    assert!(!service.has_live_child());
    let _ = std::fs::remove_dir_all(&root);
    for error in [probe.unwrap_err(), launch.unwrap_err().to_string()] {
        assert!(error.contains("storage.ready has no valid port"), "{error}");
    }
}

#[test]
fn probe_generation_init_preserves_env_clear_and_times_out() {
    let root = temp_dir("engine-probe-init");
    let authority = root.join("authority");
    let engine = root.join("tofu-db");
    assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
    write_executable(
        &engine,
        concat!(
            "#!/bin/sh\n",
            "echo 'noisy stdout'\n",
            "if [ -n \"${CARGO_PKG_NAME:-}\" ] || [ -n \"${HOME:-}\" ] || [ \"${KEEP:-}\" != \"yes\" ]; then echo 'bad env' >&2; exit 1; fi\n",
            "echo 'init boom' >&2\n",
            "exit 2\n",
        ),
    );
    let env = Env::from([("KEEP".into(), "yes".into())]);
    let error = probe_init_authority(engine.to_str().unwrap(), &authority, &env, 5.0).unwrap_err();
    assert_eq!(error, "candidate engine init failed: init boom");

    let hanging = root.join("tofu-db-hang");
    write_executable(&hanging, "#!/bin/sh\nsleep 60 &\nwait\n");
    let started = std::time::Instant::now();
    let timeout_err =
        probe_init_authority(hanging.to_str().unwrap(), &authority, &env, 0.25).unwrap_err();
    assert!(started.elapsed().as_secs_f64() < 5.0);
    assert!(timeout_err.contains("timed out"), "{timeout_err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_log_file_nofollow_enforces_private_mode_and_rejects_symlinks_and_fifos() {
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    let root = temp_dir("open-log-nofollow");

    // Newly created files in both append and truncate modes are mode 0600.
    for (name, truncate) in [("new-append.log", false), ("new-truncate.log", true)] {
        let path = root.join(name);
        let mut file = open_log_file_nofollow(&path, truncate).unwrap();
        file.write_all(b"hello\n").unwrap();
        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o600, "{name} must be created mode 0600");
        assert_eq!(std::fs::read(&path).unwrap(), b"hello\n");
    }

    // Existing regular files preserve append semantics, truncate when requested,
    // and have overly broad modes tightened to 0600.
    let append_existing = root.join("existing-append.log");
    std::fs::write(&append_existing, b"first\n").unwrap();
    std::fs::set_permissions(&append_existing, std::fs::Permissions::from_mode(0o664)).unwrap();
    {
        let mut file = open_log_file_nofollow(&append_existing, false).unwrap();
        file.write_all(b"second\n").unwrap();
    }
    assert_eq!(std::fs::read(&append_existing).unwrap(), b"first\nsecond\n");
    assert_eq!(
        std::fs::symlink_metadata(&append_existing)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );

    let truncate_existing = root.join("existing-truncate.log");
    std::fs::write(&truncate_existing, b"stale-data\n").unwrap();
    std::fs::set_permissions(&truncate_existing, std::fs::Permissions::from_mode(0o664)).unwrap();
    {
        let mut file = open_log_file_nofollow(&truncate_existing, true).unwrap();
        file.write_all(b"fresh\n").unwrap();
    }
    assert_eq!(std::fs::read(&truncate_existing).unwrap(), b"fresh\n");
    assert_eq!(
        std::fs::symlink_metadata(&truncate_existing)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );

    // Symlinks (live and dangling) are rejected without touching the victim.
    let victim = root.join("victim.txt");
    std::fs::write(&victim, b"do-not-touch").unwrap();
    let link = root.join("linked.log");
    symlink(&victim, &link).unwrap();
    for truncate in [false, true] {
        assert!(
            open_log_file_nofollow(&link, truncate).is_err(),
            "symlink must be rejected (truncate={truncate})"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-touch");
    }

    let dangling_target = root.join("dangling-target.txt");
    let dangling = root.join("dangling.log");
    symlink(&dangling_target, &dangling).unwrap();
    for truncate in [false, true] {
        assert!(
            open_log_file_nofollow(&dangling, truncate).is_err(),
            "dangling symlink must be rejected (truncate={truncate})"
        );
        assert!(!dangling_target.exists());
    }

    // FIFOs (both without and with a reader) are rejected without blocking.
    let fifo = root.join("pipe.log");
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(mkfifo.success());
    for truncate in [false, true] {
        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = open_log_file_nofollow(&fifo_clone, truncate).map(|_| ());
            let _ = tx.send(res);
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => {
                handle.join().unwrap();
                assert!(
                    res.is_err(),
                    "readerless FIFO must be rejected (truncate={truncate})"
                );
            }
            Err(_) => {
                let _unblock = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo);
                let _ = handle.join();
                panic!("open_log_file_nofollow blocked on readerless FIFO (truncate={truncate})");
            }
        }
    }
    let _reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    for truncate in [false, true] {
        assert!(
            open_log_file_nofollow(&fifo, truncate).is_err(),
            "FIFO with active reader must be rejected (truncate={truncate})"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resident_log_storage_ensure_rejects_symlink_and_creates_private_log() {
    use std::os::unix::fs::symlink;

    let root = temp_dir("resident-log-ensure");
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let engine = root.join("tofu-db");
    let ran_marker = root.join("engine-ran");
    write_executable(
        &engine,
        &format!(
            "#!/bin/sh\ntouch '{}'\necho 'startup-line'\nexit 1\n",
            ran_marker.display()
        ),
    );
    let service = ResidentService::new(Kind::Storage, &project);
    let plan = json!({
        "implementation": "rust",
        "binary": engine.to_string_lossy(),
        "binarySha256": sha256_file(&engine).unwrap(),
        "dataDirectory": project.join("authority"),
    });
    let env = Env::new();

    std::fs::create_dir_all(&service.logs_dir).unwrap();
    let victim = root.join("victim.txt");
    std::fs::write(&victim, b"preserve-me").unwrap();
    let storage_log = service.logs_dir.join("native-storage-host.log");
    symlink(&victim, &storage_log).unwrap();
    assert!(service.ensure(&plan, &env).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"preserve-me");
    assert!(
        !ran_marker.exists(),
        "engine must not start with symlink log"
    );

    std::fs::remove_file(&storage_log).unwrap();
    std::fs::write(&storage_log, b"prior-generation-evidence\n").unwrap();
    let _ = service.ensure(&plan, &env);
    let mode = std::fs::symlink_metadata(&storage_log)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode, 0o600, "native-storage-host.log must be mode 0600");
    assert!(
        std::fs::read_to_string(&storage_log)
            .unwrap()
            .contains("startup-line"),
        "child output must reach native-storage-host.log"
    );
    let after_restart = std::fs::read_to_string(&storage_log).unwrap();
    assert!(
        after_restart.contains("prior-generation-evidence"),
        "storage spawn must not truncate prior generations: {after_restart:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn wait_for_log_contains(path: &Path, needle: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let written = std::fs::read_to_string(path).unwrap_or_default();
        if written.contains(needle) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for log {} to contain {:?}, got {:?}",
            path.display(),
            needle,
            written
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

static CONSOLE_RELAY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn console_relay_read_end_survives_supervisor_exec_handoff() {
    let _serial = CONSOLE_RELAY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Regression: supervisor hot reload re-execs the manager process. Console
    // relay read ends were CLOEXEC pipes owned by relay threads; exec() closed
    // them, so the still-running child (engine/worker) hit EPIPE on the next
    // stderr/stdout write and Rust aborted with
    // "failed printing to stderr: Broken pipe (os error 32)".
    let root = temp_dir("relay-exec-retain");
    let log = root.join("server-console.log");
    let fds = procfs::cloexec_pipe().expect("cloexec_pipe failed");
    let read_end = unsafe { File::from_raw_fd(fds[0]) };
    let mut write_end = unsafe { File::from_raw_fd(fds[1]) };

    spawn_console_relay(read_end, log.clone(), CONSOLE_SOURCE_ENGINE);

    let retained = prepare_console_relays_for_exec();
    assert!(
        retained.iter().any(|entry| entry.fd == fds[0]),
        "relay read fd must be registered for exec retention: {retained:?}"
    );
    let env_val = serialize_inherited_console_relays(&retained);
    let parsed = parse_inherited_console_relays(&env_val);
    assert!(
        parsed
            .iter()
            .any(|entry| entry.fd == fds[0] && entry.source == CONSOLE_SOURCE_ENGINE),
        "exec handoff env must round-trip relay metadata: {env_val:?} -> {parsed:?}"
    );
    for entry in &retained {
        let flags = unsafe { libc::fcntl(entry.fd, libc::F_GETFD) };
        assert!(flags >= 0, "fcntl(F_GETFD) failed for fd {}", entry.fd);
        assert_eq!(
            flags & libc::FD_CLOEXEC,
            0,
            "relay read fd {} must survive supervisor exec (CLOEXEC would close it)",
            entry.fd
        );
    }

    // While paused across exec handoff, writing must succeed without EPIPE.
    use std::io::Write;
    write_end
        .write_all(b"engine still alive after supervisor reload\n")
        .unwrap();
    drop(write_end);

    // Post-exec image adopts the inherited fd and drains the buffered line.
    adopt_inherited_console_relays(&env_val);
    wait_for_log_contains(&log, "engine still alive after supervisor reload");

    deregister_console_relay(fds[0]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn console_relay_eof_before_exec_is_not_retained_or_cleared_of_cloexec() {
    let _serial = CONSOLE_RELAY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = temp_dir("relay-eof-before-exec");
    let log = root.join("server-console.log");
    let fds = procfs::cloexec_pipe().expect("cloexec_pipe failed");
    let read_end = unsafe { File::from_raw_fd(fds[0]) };
    let write_end = unsafe { File::from_raw_fd(fds[1]) };

    spawn_console_relay(read_end, log.clone(), CONSOLE_SOURCE_ENGINE);
    // Closing write_end triggers EOF; the relay thread deregisters and closes fds[0].
    drop(write_end);
    let deadline = Deadline::after(2.0);
    while console_relay_registry_snapshot()
        .iter()
        .any(|entry| entry.fd == fds[0])
        && !deadline.expired()
    {
        sleep(0.01);
    }
    let retained = prepare_console_relays_for_exec();
    assert!(
        !retained.iter().any(|entry| entry.fd == fds[0]),
        "EOF relay fd must not be retained across exec: {retained:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn adopt_inherited_console_relays_drains_inherited_pipe() {
    let _serial = CONSOLE_RELAY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = temp_dir("relay-adopt");
    let log = root.join("server-console.log");
    let fds = procfs::cloexec_pipe().expect("cloexec_pipe failed");
    let read_fd = fds[0];
    let mut write_end = unsafe { File::from_raw_fd(fds[1]) };

    let env_val = format!("{read_fd}\t{}\t{CONSOLE_SOURCE_ENGINE}", log.display());
    adopt_inherited_console_relays(&env_val);

    use std::io::Write;
    write_end.write_all(b"adopted relay line\n").unwrap();
    drop(write_end);

    wait_for_log_contains(&log, "adopted relay line");
    deregister_console_relay(read_fd);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn adopt_inherited_console_relays_skips_invalid_fd() {
    let root = temp_dir("relay-adopt-invalid");
    let log = root.join("server-console.log");
    let bogus_fd = 999_999i32;
    let flags = unsafe { libc::fcntl(bogus_fd, libc::F_GETFD) };
    if flags >= 0 {
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let env_val = format!("{bogus_fd}\t{}\t{CONSOLE_SOURCE_ENGINE}", log.display());
    adopt_inherited_console_relays(&env_val);
    let snapshot = console_relay_registry_snapshot();
    assert!(
        !snapshot.iter().any(|entry| entry.fd == bogus_fd),
        "invalid fd must not be registered: {snapshot:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn adopt_inherited_console_relays_from_env_clears_stale_env() {
    let key = INHERITED_CONSOLE_RELAYS_ENV;
    std::env::set_var(key, "999999\t/tmp/nope.log\tengine");
    adopt_inherited_console_relays_from_env();
    assert!(
        std::env::var_os(key).is_none(),
        "startup must remove inherited console relay env to prevent stale cross-generation adoption"
    );
}

#[test]
fn apply_console_relay_env_removes_stale_var_when_empty() {
    let _serial = CONSOLE_RELAY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let key = INHERITED_CONSOLE_RELAYS_ENV;
    let mut cmd = std::process::Command::new("true");
    cmd.env(key, "stale");
    let before = console_relay_registry_snapshot();
    apply_console_relay_env(&mut cmd);
    let vars: std::collections::HashMap<std::ffi::OsString, Option<std::ffi::OsString>> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
        .collect();
    let val = vars.get(std::ffi::OsStr::new(key)).cloned().flatten();
    assert_ne!(
        val.as_deref(),
        Some(std::ffi::OsStr::new("stale")),
        "stale handoff env must never survive reload"
    );
    if before.is_empty() {
        assert!(
            val.is_none(),
            "empty relay registry must remove stale handoff env: {vars:?}"
        );
    }
}

#[test]
fn console_relay_prefixes_raw_and_multiline_payloads_once() {
    let epoch = 1_700_000_000.25;
    let rendered = |payload: &str, source: &str| {
        String::from_utf8(prefix_console_line(payload.as_bytes(), epoch, source)).unwrap()
    };
    let stamp = crate::log::asctime(epoch);
    assert_eq!(
        rendered("raw engine line\n", CONSOLE_SOURCE_ENGINE),
        format!("{stamp} INFO [tofu-engine] raw engine line\n")
    );
    let stamped = "2026-12-18 12:05:58,301 WARNING [server_manager] already stamped\n";
    assert_eq!(
        rendered(stamped, CONSOLE_SOURCE_WORKER),
        stamped,
        "a full manager prefix must not be stamped twice"
    );
    assert!(has_manager_prefix(stamped.as_bytes()));
    assert!(!has_manager_prefix(b"2026-12-18 12:05:58,301 nope\n"));
    assert!(!has_manager_prefix(b"tofu-engine serve: raw\n"));

    let root = temp_dir("console-relay");
    let log = root.join("server-console.log");
    let payload = format!("raw-one\n[weird] raw-two\n{stamped}");
    relay_console_reader(payload.as_bytes(), &log, CONSOLE_SOURCE_WORKER).unwrap();
    let written = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 3, "{written:?}");
    assert!(has_manager_prefix(lines[0].as_bytes()), "{written:?}");
    assert!(lines[0].ends_with(" INFO [tofu-server] raw-one"));
    assert!(has_manager_prefix(lines[1].as_bytes()), "{written:?}");
    assert!(lines[1].ends_with(" INFO [tofu-server] [weird] raw-two"));
    assert_eq!(lines[2], stamped.trim_end_matches('\n'));
    let failure = console_relay_failure_line(
        &log,
        CONSOLE_SOURCE_ENGINE,
        "read",
        &std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe closed"),
    );
    assert!(failure.contains("source=tofu-engine"), "{failure}");
    assert!(failure.contains("stage=read"), "{failure}");
    assert!(
        failure.contains(&format!("path={}", log.display())),
        "{failure}"
    );
    assert!(failure.contains("error=pipe closed"), "{failure}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn storage_readiness_ignores_a_stale_ready_record_from_a_previous_boot() {
    let root = temp_dir("storage-stale-ready");
    let log = root.join("native-storage-host.log");
    std::fs::write(
        &log,
        "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":1111}\n",
    )
    .unwrap();
    let log_offset = storage_log_offset(&log);
    let accepted = await_storage_ready(&log, "tofudb", 0.2, log_offset, || Ok(None)).is_ok();
    assert!(
        !accepted,
        "a retained storage.ready from a previous boot must not satisfy readiness"
    );

    let writer_log = log.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        let mut file = OpenOptions::new().append(true).open(&writer_log).unwrap();
        use std::io::Write;
        writeln!(
            file,
            "{{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":2222}}"
        )
        .unwrap();
    });
    let ready = await_storage_ready(&log, "tofudb", 2.0, log_offset, || Ok(None)).unwrap();
    writer.join().unwrap();
    assert_eq!(ready.port, 2222);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn owns_lease_matches_direct_pid_for_non_sqlite_storage_hosts() {
    let root = temp_dir("owns-lease-direct-pid");
    let service = ResidentService::new(Kind::Storage, &root);
    let (me, ticks) = manager_identity();
    let data_dir = root.join("authority");
    std::fs::create_dir_all(&data_dir).unwrap();
    let bin = "/bin/sh";
    let mut child = std::process::Command::new(bin)
        .args([
            "-c",
            "sleep 30; true",
            "_",
            "serve",
            "--data-dir",
            &data_dir.to_string_lossy(),
        ])
        .spawn()
        .unwrap();
    let host_pid = child.id() as i64;
    let deadline = Deadline::after(2.0);
    while !deadline.expired() {
        if procfs::cmdline_args(host_pid)
            .and_then(|a| a.into_iter().next())
            .as_deref()
            == Some(bin.as_bytes())
        {
            break;
        }
        sleep(0.01);
    }
    let host_ticks = procfs::start_ticks(host_pid);
    let mut record = Object::new();
    record.insert("format".into(), json!(service.record_format()));
    record.insert("host".into(), json!(procfs::hostname()));
    record.insert(
        "projectPath".into(),
        json!(service.project.to_string_lossy()),
    );
    for (key, value) in service.identity_fields() {
        record.insert(key, value);
    }
    record.insert("implementation".into(), json!("rust"));
    record.insert("pid".into(), json!(host_pid));
    record.insert("processStartTime".into(), json!(host_ticks));
    record.insert("managerPid".into(), json!(me));
    record.insert("managerStartTime".into(), json!(ticks));
    record.insert(
        "plan".into(),
        json!({
            "backend": "tofudb",
            "binary": bin,
            "dataDirectory": data_dir.to_string_lossy(),
        }),
    );
    record.insert("state".into(), json!("ready"));
    write_private_atomic(&service.state_path, &Value::Object(record)).unwrap();
    let matching_lease: Object = serde_json::from_value(json!({
        "held": true,
        "holderVerified": true,
        "kind": "storage_authority_sql",
        "pid": host_pid,
    }))
    .unwrap();
    assert!(
        service.owns_lease(&matching_lease),
        "native storage host lease with matching direct PID must be owned regardless of backend"
    );
    let mismatched_lease: Object = serde_json::from_value(json!({
        "held": true,
        "holderVerified": true,
        "kind": "storage_authority_sql",
        "pid": host_pid + 1,
    }))
    .unwrap();
    assert!(!service.owns_lease(&mismatched_lease));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&root);
}
