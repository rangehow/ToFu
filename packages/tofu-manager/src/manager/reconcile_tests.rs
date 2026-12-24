use super::*;
use crate::procfs::hostname;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::process::{Command, Stdio};

struct ScratchManager {
    dir: PathBuf,
    mgr: Arc<LifecycleManager>,
}

impl ScratchManager {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tofu-reconcile-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("clean prior scratch");
        }
        std::fs::create_dir_all(dir.join("data")).expect("create data dir");
        std::fs::write(dir.join("data/.keep"), "").expect("populate data dir for intree layout");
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
fn reconcile_desired_stopped_clears_blockers_settles_departed_and_persists_stopped() {
    let fx = ScratchManager::new("stopped");
    {
        let mut s = fx.mgr.lock();
        // Pick a free ephemeral port so nothing conflicts with the host.
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        let free_port = probe.local_addr().expect("addr").port();
        drop(probe);
        s.state.insert("port".into(), json!(free_port));
        s.state.insert("desired".into(), json!("stopped"));
        s.state.insert(
            "worker".into(),
            json!({"pid": 999_999_999, "host": hostname(), "spawnedAt": now() - 10.0}),
        );
        s.state.insert(
            "storageBlocker".into(),
            json!({"held": true, "kind": "unknown"}),
        );
        s.state.insert(
            "pendingWorkerExitIntent".into(),
            json!({"pid": 999_999_999, "reason": "manual"}),
        );
    }

    fx.mgr.reconcile();
    let snap = fx.mgr.state_snapshot();
    assert_eq!(snap.str_of("observed"), "stopped");
    assert!(snap.obj_of("worker").is_empty());
    assert!(snap.obj_of("storageBlocker").is_empty());
    assert!(snap.obj_of("pendingWorkerExitIntent").is_empty());
    assert_eq!(snap.i64_of("workerFailureCount"), Some(1));
    assert_eq!(snap.str_of("lastWorkerExitKind"), "failure");
    assert!(fx.mgr.state_path.is_file());
}

#[test]
fn reconcile_reports_port_conflict_when_foreign_listener_holds_port() {
    let fx = ScratchManager::new("port-conflict");
    let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
    let busy_port = occupied.local_addr().expect("addr").port();
    {
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(busy_port));
        s.state.insert("desired".into(), json!("running"));
    }

    fx.mgr.reconcile();
    let snap = fx.mgr.state_snapshot();
    assert_eq!(snap.str_of("observed"), "conflict");
    assert!(
        snap.str_of("lastError")
            .contains(&format!("port {busy_port} owned by")),
        "unexpected conflict message: {}",
        snap.str_of("lastError")
    );
    assert!(
        snap.str_of("lastError")
            .contains(&std::process::id().to_string()),
        "expected owning PID in error: {}",
        snap.str_of("lastError")
    );
    drop(occupied);
}

#[test]
fn reconcile_desired_running_transitions_manual_clean_exit_to_stopped_without_failure() {
    let fx = ScratchManager::new("manual-exit");
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
    let free_port = probe.local_addr().expect("addr").port();
    drop(probe);
    let t = now();
    {
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(free_port));
        s.state.insert("desired".into(), json!("running"));
        s.state.insert(
            "worker".into(),
            json!({"pid": 999_999_999, "host": hostname(), "spawnedAt": t - 10.0}),
        );
        let storage_dir = fx.mgr.storage_data_dir(&s);
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");
        std::fs::write(
            storage_dir.join(".server_shutdown.json"),
            json!({
                "state": "clean",
                "pid": 999_999_999,
                "host": hostname(),
                "reason": "manual",
                "clean_ts": t - 1.0,
            })
            .to_string(),
        )
        .expect("write manual clean exit marker");
    }

    fx.mgr.reconcile();
    let snap = fx.mgr.state_snapshot();
    assert_eq!(snap.str_of("desired"), "stopped");
    assert_eq!(snap.str_of("observed"), "stopped");
    assert_eq!(snap.i64_of("plannedExitCount"), Some(1));
    assert_eq!(snap.i64_of("workerFailureCount"), Some(0));
    assert_eq!(snap.str_of("lastWorkerExitReason"), "manual");
    assert!(snap.obj_of("worker").is_empty());
}

#[test]
fn reconcile_desired_running_detects_foreign_host_owner_and_live_launcher_boot_grace() {
    let fx = ScratchManager::new("foreign-and-boot");
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
    let free_port = probe.local_addr().expect("addr").port();
    drop(probe);

    // 1. Worker recorded on a different host -> conflict without starting another worker.
    {
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(free_port));
        s.state.insert("desired".into(), json!("running"));
        s.state.insert(
            "worker".into(),
            json!({"pid": 12345, "host": "remote-host.invalid"}),
        );
    }
    fx.mgr.reconcile();
    let snap = fx.mgr.state_snapshot();
    assert_eq!(snap.str_of("observed"), "conflict");
    assert!(snap.str_of("lastError").contains("remote-host.invalid"));

    // 2. Live server-like launcher process without instance lock: starting within boot grace,
    //    degraded after boot grace expires (and still retained, not replaced).
    //    `sh -c "read _"` blocks inside sh itself without forking any grandchild process.
    let mut child = Command::new("sh")
        .args(["-c", "read _", "tofu-server"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server-like launcher");
    let pid = i64::from(child.id());
    let ticks = crate::procfs::start_ticks(pid).expect("child ticks");
    {
        let mut s = fx.mgr.lock();
        s.state.insert(
            "worker".into(),
            json!({"pid": pid, "host": hostname(), "processStartTime": ticks, "spawnedAt": now()}),
        );
    }
    fx.mgr.reconcile();
    assert_eq!(fx.mgr.state_snapshot().str_of("observed"), "starting");

    {
        let mut s = fx.mgr.lock();
        s.state["worker"]["spawnedAt"] = json!(now() - DEFAULT_BOOT_GRACE - 10.0);
    }
    fx.mgr.reconcile();
    let degraded = fx.mgr.state_snapshot();
    assert_eq!(degraded.str_of("observed"), "degraded");
    assert!(
        degraded
            .str_of("lastError")
            .contains("holds no instance lock"),
        "unexpected error: {}",
        degraded.str_of("lastError")
    );
    assert_eq!(degraded["worker"]["pid"], json!(pid));

    child.kill().expect("kill helper child");
    let _status = child.wait().expect("reap helper child");
}

#[test]
fn deferred_start_keeps_its_lease_directory_across_configuration_changes_and_manager_load() {
    let fx = ScratchManager::new("deferred-data-root");
    let original = fx.dir.join("data");
    let replacement = fx.dir.join("replacement/data");
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
    let port = probe.local_addr().expect("addr").port();
    drop(probe);
    {
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(port));
    }
    let hold_maintenance = |directory: &Path| {
        std::fs::create_dir_all(directory).unwrap();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(directory.join(".storage-sidecar.lock"))
            .unwrap();
        file.lock().unwrap();
        std::fs::write(
            directory.join(".storage-sidecar-lease.json"),
            json!({"owner_kind": "offline_maintenance", "host": hostname()}).to_string(),
        )
        .unwrap();
        file
    };
    let original_lease = hold_maintenance(&original);
    let start = fx.mgr.start(None, None, "manual-start", true);
    assert!(start.truthy("waitingForMaintenance"), "{start:?}");
    std::fs::write(fx.dir.join(".env"), "TOFU_DATA_DIR=replacement/data\n").unwrap();

    let resumed = LifecycleManager::new(&fx.dir, fx.dir.clone()).unwrap();
    let status = resumed.status(false);
    assert_eq!(status["workerDataDir"], json!(original));
    assert_eq!(status["observed"], json!("maintenance"));
    resumed.reconcile();
    assert_eq!(resumed.state_snapshot()["observed"], "maintenance");

    let replacement_lease = hold_maintenance(&replacement);
    original_lease.unlock().unwrap();
    drop(original_lease);
    {
        let mut s = resumed.lock();
        s.state.insert("nextRetryAt".into(), json!(now() + 30.0));
    }
    resumed.reconcile();
    assert!(resumed.state_snapshot().obj_of("storageBlocker").is_empty());
    assert_eq!(resumed.status(false)["workerDataDir"], json!(original));

    let explicit = resumed.start(None, None, "manual-start", true);
    assert!(explicit.truthy("waitingForMaintenance"), "{explicit:?}");
    assert_eq!(explicit["workerDataDir"], json!(replacement));
    replacement_lease.unlock().unwrap();
}

#[test]
fn deferred_start_requires_a_fresh_request_to_change_storage_authority_after_reload() {
    for (name, initial, changed) in [
        (
            "backend",
            "TOFU_PERSONAL_STORAGE_BACKEND=sqlite",
            "TOFU_PERSONAL_STORAGE_BACKEND=tofudb",
        ),
        (
            "local-to-external",
            "TOFU_PERSONAL_STORAGE_BACKEND=tofudb",
            "TOFU_STORAGE_CONNECTION_FILE=replacement.json",
        ),
        ("owner", "TOFUDB_OWNER_ID=1", "TOFUDB_OWNER_ID=2"),
    ] {
        let fx = ScratchManager::new(name);
        let data = fx.dir.join("data");
        let write_environment = |storage| {
            std::fs::write(
                fx.dir.join(".env"),
                format!(
                    "TOFU_DATA_LAYOUT=intree\nTOFU_SERVER_BINARY={}\n{storage}\n",
                    fx.dir.join("missing-server").display()
                ),
            )
            .unwrap();
        };
        write_environment(initial);
        let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        fx.mgr.lock().state.insert("port".into(), json!(port));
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
        let start = fx.mgr.start(None, None, "manual-start", true);
        assert!(start.truthy("waitingForMaintenance"), "{name}: {start:?}");

        if name == "local-to-external" {
            std::fs::write(
                fx.dir.join("replacement.json"),
                json!({"port": 18443, "ownerId": 1, "token": "a".repeat(32)}).to_string(),
            )
            .unwrap();
        }
        write_environment(changed);
        let resumed = LifecycleManager::new(&fx.dir, fx.dir.clone()).unwrap();
        lock_file.unlock().unwrap();
        resumed.reconcile();
        let state = resumed.state_snapshot();
        assert_eq!(state["observed"], "conflict", "{name}: {state:?}");
        assert!(state
            .str_of("lastError")
            .contains("storage authority selection changed"));
        assert_eq!(state["consecutiveFailures"], 0);
        assert!(state.obj_of("worker").is_empty());

        lock_file.lock().unwrap();
        let explicit = resumed.start(None, None, "manual-start", true);
        if name == "local-to-external" {
            assert!(!explicit.truthy("waitingForMaintenance"), "{explicit:?}");
            assert!(
                explicit.str_of("message").contains("runtime preparation"),
                "{explicit:?}"
            );
            assert!(resumed.status(false)["storageLease"].is_null());
        } else {
            assert!(
                explicit.truthy("waitingForMaintenance"),
                "{name}: {explicit:?}"
            );
        }
        lock_file.unlock().unwrap();
    }
}

#[test]
fn reconcile_handles_storage_blocker_deferral_release_and_crashloop_transition() {
    let fx = ScratchManager::new("blocker-and-crashloop");
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
    let free_port = probe.local_addr().expect("addr").port();
    drop(probe);

    let storage_dir = {
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(free_port));
        s.state.insert("desired".into(), json!("running"));
        s.state.insert(
            "storageBlocker".into(),
            json!({"held": true, "kind": "offline_maintenance", "resumeSource": "manual"}),
        );
        fx.mgr.storage_data_dir(&s)
    };
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(storage_dir.join(".storage-sidecar.lock"))
        .expect("open lock");
    lock_file.lock().expect("acquire flock");
    std::fs::write(
        storage_dir.join(".storage-sidecar-lease.json"),
        json!({"owner_kind": "offline_maintenance", "owner_label": "SQLite deep clean", "host": hostname()})
            .to_string(),
    )
    .expect("write lease stamp");

    // Active lease keeps manager deferred in maintenance state.
    fx.mgr.reconcile();
    assert_eq!(fx.mgr.state_snapshot().str_of("observed"), "maintenance");

    // Releasing the lease with a future nextRetryAt clears storageBlocker and waits in starting.
    lock_file.unlock().expect("unlock flock explicitly");
    drop(lock_file);
    {
        let mut s = fx.mgr.lock();
        s.state.insert("nextRetryAt".into(), json!(now() + 30.0));
    }
    fx.mgr.reconcile();
    let after_release = fx.mgr.state_snapshot();
    assert!(after_release.obj_of("storageBlocker").is_empty());
    assert_eq!(after_release.str_of("observed"), "starting");
    assert!(after_release
        .str_of("lastError")
        .starts_with("storage lease released; retrying at"));

    // Crash at failure budget ceiling enters crashloop and pauses automatic recovery.
    {
        let mut s = fx.mgr.lock();
        let t = now();
        let prior: Vec<Value> = (0..(fx.mgr.max_failures - 1))
            .map(|i| json!(t - 10.0 + i as f64))
            .collect();
        s.state.insert("failureHistory".into(), Value::Array(prior));
        s.state.insert("nextRetryAt".into(), json!(0.0));
        s.state.insert(
            "worker".into(),
            json!({"pid": 999_999_999, "host": hostname(), "spawnedAt": t - 5.0}),
        );
    }
    fx.mgr.reconcile();
    let crashed = fx.mgr.state_snapshot();
    assert_eq!(crashed.str_of("observed"), "crashloop");
    assert_eq!(crashed.f64_of("nextRetryAt"), 0.0);
    assert!(crashed.str_of("lastError").contains("recovery paused"));
}

#[test]
fn monitor_loop_exits_promptly_when_closed() {
    let fx = ScratchManager::new("monitor-close");
    let mgr = fx.mgr.clone();
    let handle = std::thread::spawn(move || mgr.monitor_loop());
    fx.mgr.close();
    handle.join().expect("monitor thread joined cleanly");
}

#[test]
fn drift_warnings_fire_once_per_condition_and_reset_on_recovery() {
    let mut state = DriftWarningState::default();
    let root = Path::new("/tmp/tofu-drift-root");

    // Clean state emits nothing.
    assert!(evaluate_drift_warnings(
        &mut state,
        root,
        "aaa",
        Some("aaa"),
        crate::self_image::IDENTITY_RUNNING,
        "",
    )
    .is_empty());

    // Source + identity drift emit once each.
    let first = evaluate_drift_warnings(
        &mut state,
        root,
        "aaa",
        Some("bbb"),
        crate::self_image::IDENTITY_PATH_REPLACED,
        "/target/release/tofu-manager (deleted)",
    );
    assert_eq!(first.len(), 2, "{first:?}");
    assert!(first[0].contains("source drift"));
    assert!(first[1].contains("path-replaced"));

    // Repeating the same drift emits nothing.
    assert!(evaluate_drift_warnings(
        &mut state,
        root,
        "aaa",
        Some("bbb"),
        crate::self_image::IDENTITY_PATH_REPLACED,
        "/target/release/tofu-manager (deleted)",
    )
    .is_empty());

    // Recovery clears latch so a subsequent drift warns again.
    assert!(evaluate_drift_warnings(
        &mut state,
        root,
        "aaa",
        Some("aaa"),
        crate::self_image::IDENTITY_RUNNING,
        "",
    )
    .is_empty());
    let again = evaluate_drift_warnings(
        &mut state,
        root,
        "aaa",
        Some("ccc"),
        crate::self_image::IDENTITY_RUNNING,
        "",
    );
    assert_eq!(again.len(), 1, "{again:?}");
    assert!(again[0].contains("ccc"));
}

#[test]
fn drift_snapshot_records_source_and_binary_drift_together() {
    let both = drift_snapshot(
        "aaa",
        Some("bbb"),
        crate::self_image::IDENTITY_PATH_REPLACED,
        true,
        serde_json::json!({"sha256": "deadbeef"}),
        false,
    );
    assert_eq!(both["source"]["drifted"], true, "{both}");
    assert_eq!(both["source"]["installed"], "aaa");
    assert_eq!(both["source"]["checkout"], "bbb");
    assert_eq!(both["binary"]["drifted"], true, "{both}");
    assert_eq!(both["binary"]["identity"], "path-replaced");
    assert_eq!(both["drifted"], true, "{both}");
    assert_eq!(both["warnings"], serde_json::Value::Null);

    let healthy = drift_snapshot(
        "aaa",
        Some("aaa"),
        crate::self_image::IDENTITY_RUNNING,
        false,
        serde_json::json!({"sha256": "deadbeef"}),
        true,
    );
    assert_eq!(healthy["source"]["drifted"], false, "{healthy}");
    assert_eq!(healthy["binary"]["drifted"], false, "{healthy}");
    assert_eq!(healthy["drifted"], false, "{healthy}");
}

fn stop_with_unwritable_state(reconcile: bool) {
    let fx = ScratchManager::new("unwritable-stop");
    let intent_at_signal = fx.dir.join("state-at-signal.json");
    let mut child = Command::new("sh")
        .args([
            "-c",
            r#"trap 'cat "$1" > "$2"; exit' TERM; printf 'ready\n'; read _"#,
            "tofu-server",
        ])
        .arg(&fx.mgr.state_path)
        .arg(&intent_at_signal)
        .env_clear()
        .current_dir(&fx.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn a disposable worker");
    let mut ready = String::new();
    BufReader::new(child.stdout.take().expect("worker stdout"))
        .read_line(&mut ready)
        .expect("wait for the fixture to install its signal handler");
    assert_eq!(ready.trim_end(), "ready");
    let pid = i64::from(child.id());
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let port = probe.local_addr().expect("ephemeral address").port();
    drop(probe);
    {
        let mut s = fx.mgr.lock();
        s.state.insert("port".into(), json!(port));
        s.state.insert(
            "desired".into(),
            json!(if reconcile { "stopped" } else { "running" }),
        );
        let status = obj(json!({"pid": pid, "processStartTime": crate::procfs::start_ticks(pid)}));
        LifecycleManager::remember_worker(&mut s, &status, "original");
        fx.mgr.save(&mut s).expect("persist original state");
    }
    let before = fx.mgr.state_snapshot();
    let state_file = &fx.mgr.state_path;
    let saved = state_file.with_extension("original.json");
    std::fs::rename(state_file, &saved).expect("reserve original state");
    std::fs::create_dir(state_file).expect("force atomic state publication to fail");

    let refusal = if reconcile {
        fx.mgr.reconcile();
        None
    } else {
        Some(fx.mgr.stop("test-stop"))
    };
    let worker_survived = crate::procfs::pid_is_alive(pid);
    let after = fx.mgr.state_snapshot();
    let guard_created = fx
        .mgr
        .data_dir
        .join(crate::datapaths::LEGACY_GUARD_DISABLED_FILE)
        .exists();
    std::fs::remove_dir(state_file).expect("remove state publication fault");
    std::fs::rename(saved, state_file).expect("restore original state file");

    let retry = if reconcile {
        fx.mgr.reconcile();
        None
    } else {
        Some(fx.mgr.stop("test-stop"))
    };
    let worker_stopped = !crate::procfs::pid_is_alive(pid);
    if !worker_stopped {
        let _ = child.kill();
    }
    // The manager may already have reaped this fixture.
    let _ = child.wait();

    assert!(
        worker_survived,
        "stop signaled the worker despite failed state persistence"
    );
    assert_eq!(after, before, "a refused stop changed the manager state");
    assert!(
        !guard_created,
        "a refused stop created the legacy guard marker"
    );
    if let Some(refused) = refusal {
        assert!(!refused.truthy("ok"), "{refused:?}");
        assert_eq!(refused.i64_of("exitCode"), Some(1));
        assert!(
            refused
                .str_of("message")
                .contains("persist the stop intent"),
            "{refused:?}"
        );
    }
    if let Some(retried) = retry {
        assert!(retried.truthy("ok"), "{retried:?}");
    }
    assert!(worker_stopped, "the retry did not stop the worker");
    let at_signal = crate::json::read_object(&intent_at_signal);
    assert_eq!(at_signal.str_of("desired"), "stopped");
    let intent = at_signal.obj_of("pendingWorkerExitIntent");
    assert_eq!(intent.i64_of("pid"), Some(pid));
    assert_eq!(intent.str_of("reason"), "manual");
    let settled = fx.mgr.state_snapshot();
    assert_eq!(settled.str_of("desired"), "stopped");
    assert_eq!(settled.str_of("observed"), "stopped");
    if !reconcile {
        assert_eq!(settled.i64_of("plannedExitCount"), Some(1));
    }
}

#[test]
fn manual_stop_requires_a_persisted_exit_intent_before_signaling() {
    stop_with_unwritable_state(false);
}

#[test]
fn reconciled_stop_requires_a_persisted_exit_intent_before_signaling() {
    stop_with_unwritable_state(true);
}
