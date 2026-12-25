use super::*;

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
