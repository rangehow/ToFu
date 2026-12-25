use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use serde_json::json;

use super::deploy::{
    enqueue_green_spine_sweep_request, execute_in_place_ship_with, prepare_plan_source,
    read_receipt_frontend_manifest_sha, FrontendRefreshHooks, InPlaceShipContext,
};
use super::inspect::*;
use super::planner::*;
use super::publish::*;
use super::tests_delivery::{
    sample_bundle_info, write_executable_script, write_file_atomically, DeadLoopbackEndpoint,
};
use super::tests_planner::{healthy_live, sample_graph};
use super::*;

#[cfg(unix)]
#[test]
fn publish_snapshots_prev_frontend_on_reuse_and_archives_before_poll_digest() {
    let head = "1".repeat(40);
    let v1_manifest = br#"{"main":{"file":"assets/v1.js"}}"#;
    let v2_manifest = br#"{"main":{"file":"assets/v2.js"}}"#;

    let setup_slot = |root: &Path, prev_name: &str, new_name: &str| {
        let scratch = root.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let vite = root.join("static/vite");
        write_file_atomically(&vite.join("manifest.json"), v1_manifest);
        write_file_atomically(&vite.join("assets/v1.js"), b"v1-payload");

        let prev_slot = root.join("data/releases").join(prev_name);
        fs::create_dir_all(&prev_slot).unwrap();
        fs::write(prev_slot.join("tofu-server"), b"server-bytes").unwrap();
        fs::write(prev_slot.join("tofu-engine"), b"server-bytes").unwrap();
        fs::write(prev_slot.join("tofu-sql-authority"), b"sql-bytes").unwrap();
        std::os::unix::fs::symlink(&prev_slot, root.join("data/releases/current")).unwrap();

        let new_slot = root.join("data/releases").join(new_name);
        fs::create_dir_all(&new_slot).unwrap();
        let noop_script = root.join("noop.sh");
        write_executable_script(&noop_script, "#!/bin/sh\nexit 0\n");
        let flip_script = root.join("release_flip.sh");
        write_executable_script(
            &flip_script,
            &format!(
                "#!/bin/sh\nln -sfn '{}' '{}'\n",
                new_slot.display(),
                root.join("data/releases/current").display()
            ),
        );
        (scratch, vite, new_slot, noop_script, flip_script)
    };

    let make_plan = |frontend: bool| ShipPlan {
        mode: ShipMode::Incremental,
        build: BuildSelection {
            frontend,
            ..Default::default()
        },
        changed_files: Vec::new(),
        reasons: vec!["test".into()],
        activate_manager: false,
    };

    // 1. Reused frontend (`plan.build.frontend == false`): `scratch/prev-frontend` and
    //    `release_dir/frontend` must both exist before `restart_script` runs and remain after.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (scratch, _vite, new_slot, noop_script, flip_script) =
            setup_slot(root, &"a".repeat(64), &"b".repeat(64));
        let restart_script = root.join("check_restart.sh");
        write_executable_script(
            &restart_script,
            &format!(
                "#!/bin/sh\ntest -f '{}/manifest.json' || exit 41\ntest -f '{}/frontend/manifest.json' || exit 42\n",
                frontend_snapshot_path(&scratch).display(),
                new_slot.display()
            ),
        );
        let head_same = head.clone();
        let hooks = PublishHooks {
            read_head: Box::new(move |_| Ok(head_same)),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v1_manifest, "assets/v1.js"))),
            verify_bytes: Box::new(|_, _, _, _, _| {
                Ok(ByteBindingProof {
                    verified: true,
                    literals_checked: 1,
                    verification_scope: "own".into(),
                })
            }),
            poll_digest: Box::new(|_, _, _| Ok((6060, "boot-reuse".into()))),
            ..PublishHooks::default()
        };
        let dead = DeadLoopbackEndpoint::spawn();
        let url = dead.url();
        build_and_activate_release_with(
            root,
            &make_plan(false),
            &head,
            &url,
            &url,
            &scratch,
            &noop_script,
            &flip_script,
            &restart_script,
            &noop_script,
            true,
            hooks,
        )
        .unwrap();
        assert_eq!(
            fs::read(frontend_snapshot_path(&scratch).join("manifest.json")).unwrap(),
            v1_manifest
        );
        assert_eq!(
            fs::read(new_slot.join("frontend/manifest.json")).unwrap(),
            v1_manifest
        );
    }

    // 2. When `poll_digest` fails, `release_dir/frontend` is already populated (while
    //    `FrontendSnapshotGuard` still restores `static/vite` when frontend was rebuilt).
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (scratch, vite, new_slot, noop_script, flip_script) =
            setup_slot(root, &"c".repeat(64), &"d".repeat(64));
        let head_same = head.clone();
        let hooks = PublishHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2-payload");
                Ok(2)
            }),
            read_head: Box::new(move |_| Ok(head_same)),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            verify_bytes: Box::new(|_, _, _, _, _| {
                Ok(ByteBindingProof {
                    verified: true,
                    literals_checked: 1,
                    verification_scope: "own".into(),
                })
            }),
            poll_digest: Box::new(|_, _, _| Err("timed out waiting for digest".into())),
            ..PublishHooks::default()
        };
        let dead = DeadLoopbackEndpoint::spawn();
        let url = dead.url();
        let err = build_and_activate_release_with(
            root,
            &make_plan(true),
            &head,
            &url,
            &url,
            &scratch,
            &noop_script,
            &flip_script,
            &noop_script,
            &noop_script,
            true,
            hooks,
        )
        .err()
        .expect("expected poll_digest failure");
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(
            fs::read(new_slot.join("frontend/manifest.json")).unwrap(),
            v2_manifest
        );
        assert_eq!(
            fs::read(new_slot.join("frontend/assets/v2.js")).unwrap(),
            b"v2-payload"
        );
        assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
    }

    // 3. `inspect_live` populates both frontend manifest digests and rejects symlinks.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let slot = root.join("data/releases").join("e".repeat(64));
        fs::create_dir_all(&slot).unwrap();
        let v1_sha = sha256_bytes(v1_manifest);
        let receipt_target = root.join("real-receipt.json");
        fs::write(
            &receipt_target,
            json!({"state": "restarting", "frontend": {"manifestSha256": v1_sha}}).to_string(),
        )
        .unwrap();
        fs::copy(&receipt_target, slot.join("deploy-receipt.json")).unwrap();
        std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();
        let vite = root.join("static/vite");
        write_file_atomically(&vite.join("manifest.json"), v1_manifest);

        let dead = DeadLoopbackEndpoint::spawn();
        let url = dead.url();
        let snap = inspect_live(root, &url, &url);
        assert_eq!(
            snap.disk_frontend_manifest_sha.as_deref(),
            Some(v1_sha.as_str())
        );
        assert_eq!(
            snap.release_slot_frontend_manifest_sha.as_deref(),
            Some(v1_sha.as_str())
        );

        let real_manifest = root.join("real-manifest.json");
        fs::write(&real_manifest, v1_manifest).unwrap();
        fs::remove_file(vite.join("manifest.json")).unwrap();
        std::os::unix::fs::symlink(&real_manifest, vite.join("manifest.json")).unwrap();
        fs::remove_file(slot.join("deploy-receipt.json")).unwrap();
        std::os::unix::fs::symlink(&receipt_target, slot.join("deploy-receipt.json")).unwrap();

        let sym_snap = inspect_live(root, &url, &url);
        assert_eq!(sym_snap.disk_frontend_manifest_sha, None);
        assert_eq!(sym_snap.release_slot_frontend_manifest_sha, None);
        assert!(!sym_snap.frontend_bundle_present);
        assert_eq!(
            read_receipt_frontend_manifest_sha(&slot.join("deploy-receipt.json")),
            None
        );
    }
}

#[test]
fn msrv_file_locks_never_use_std_apis_newer_than_rust_version() {
    // `Cargo.toml` declares `rust-version = "1.85"`, but `std::fs::File::{lock,
    // try_lock, unlock}` stabilized in Rust 1.89. Every file lock must go through
    // a Rust-1.85-compatible abstraction (`fs2::FileExt` / `rustix::fs::flock`).
    let needles = [
        format!(".{}{}", "lock", "()"),
        format!(".{}{}", "try_", "lock()"),
        format!(".{}{}", "un", "lock()"),
    ];
    let msrv_allow = concat!("clippy::", "incompatible_", "msrv");
    let sources: [(&str, &str); 5] = [
        ("src/ship/deploy.rs", include_str!("deploy.rs")),
        ("src/ship/inspect.rs", include_str!("inspect.rs")),
        (
            "src/ship/tests_delivery.rs",
            include_str!("tests_delivery.rs"),
        ),
        (
            "src/ship/tests_delivery_extra.rs",
            include_str!("tests_delivery_extra.rs"),
        ),
        (
            "packages/tofu-core-utils/src/server_config/lock.rs",
            include_str!("../../../tofu-core-utils/src/server_config/lock.rs"),
        ),
    ];
    for (path, source) in sources {
        assert!(
            !source.contains(msrv_allow),
            "{path} still suppresses {msrv_allow}"
        );
        for needle in &needles {
            assert!(
                !source.contains(needle.as_str()),
                "{path} calls `{needle}`; std File lock APIs stabilized in 1.89, above rust-version 1.85"
            );
        }
    }
    assert!(include_str!("../../../../Cargo.toml").contains("rust-version = \"1.85\""));

    let extra_sources: [(&str, &str); 4] = [
        (
            "packages/tofu-core-rs/src/engine/oauth.rs",
            include_str!("../../../tofu-core-rs/src/engine/oauth.rs"),
        ),
        (
            "packages/tofu-core-rs/src/engine/scratch.rs",
            include_str!("../../../tofu-core-rs/src/engine/scratch.rs"),
        ),
        (
            "packages/tofu-core-rs/src/engine/tools/tests.rs",
            include_str!("../../../tofu-core-rs/src/engine/tools/tests.rs"),
        ),
        (
            "packages/tofu-mcp/src/vendor.rs",
            include_str!("../../../tofu-mcp/src/vendor.rs"),
        ),
    ];
    let lock_call = format!(".{}{}", "lock", "()");
    let try_lock_call = format!(".{}{}", "try_", "lock()");
    let unlock_call = format!(".{}{}", "un", "lock()");
    let extra_needles = [
        "std::fs::TryLockError".to_owned(),
        format!(".{}{}", "try_lock_sh", "ared()"),
        format!(".{}{}", "lock_sh", "ared()"),
        format!("file{lock_call}"),
        format!("file{try_lock_call}"),
        format!("file{unlock_call}"),
        format!("lease{try_lock_call}"),
        format!("lock{try_lock_call}"),
        format!("self.0{unlock_call}"),
        format!("File::{}{}", "lock", "()"),
        format!("File::{}{}", "try_", "lock()"),
        format!("File::{}{}", "un", "lock()"),
    ];
    for (path, source) in extra_sources {
        assert!(
            !source.contains(msrv_allow),
            "{path} still suppresses {msrv_allow}"
        );
        for needle in &extra_needles {
            assert!(
                !source.contains(needle.as_str()),
                "{path} calls `{needle}`; std File lock APIs stabilized in 1.89, above rust-version 1.85"
            );
        }
    }
}

#[test]
fn ship_verified_revision_writes_one_idempotent_green_spine_sweep_marker() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "ToFu")
            .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
            .env("GIT_COMMITTER_NAME", "ToFu")
            .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    fs::write(repo.join("file"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let head = git_head(&repo).unwrap();

    enqueue_green_spine_sweep_request(&repo, &head);
    enqueue_green_spine_sweep_request(&repo, &head);
    let requests = repo.join(".git/tofu-green-spine/requests");
    let entries: Vec<String> = fs::read_dir(&requests)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![head.clone()]);

    enqueue_green_spine_sweep_request(&repo, "not-a-commit");
    let after: Vec<String> = fs::read_dir(&requests)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(after, vec![head]);
}

#[test]
fn run_ship_refuses_stale_ancestor_revision_and_non_allowlisted_supervisor_root() {
    use std::io::{Read as _, Write as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "ToFu")
            .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
            .env("GIT_COMMITTER_NAME", "ToFu")
            .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    };
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    fs::write(repo.join("file.txt"), "v1\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "v1"]);
    let rev_old = git_head(&repo).unwrap();

    fs::write(repo.join("file.txt"), "v2\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "v2"]);
    let rev_new = git_head(&repo).unwrap();
    assert_ne!(rev_old, rev_new);

    git(&repo, &["checkout", "--detach", "-q", &rev_old]);

    let slot = repo.join("data/releases").join(&rev_new);
    fs::create_dir_all(&slot).unwrap();
    fs::write(
        slot.join("manifest.json"),
        serde_json::json!({
            "sha256": rev_new,
            "sourceRevision": rev_new,
        })
        .to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&slot, repo.join("data/releases/current")).unwrap();

    let dead_srv = DeadLoopbackEndpoint::spawn();
    let dead_sup = DeadLoopbackEndpoint::spawn();
    let stale_err = run_ship(
        &[
            "--port".into(),
            dead_srv.port().to_string(),
            "--supervisor-port".into(),
            dead_sup.port().to_string(),
        ],
        &repo,
    )
    .expect_err(
        "mutating run_ship must refuse shipping an ancestor commit older than running/main",
    );
    assert!(
        stale_err.contains("--allow-rollback") && stale_err.contains(&rev_old[..12]),
        "expected rollback guard error mentioning --allow-rollback and stale head, got: {stale_err}"
    );

    git(&repo, &["checkout", "-q", "main"]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let sup_port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let canonical_other = tmp.path().join("canonical-other");
    fs::create_dir_all(&canonical_other).unwrap();
    let canonical_other_s = fs::canonicalize(&canonical_other)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let sup_thread = thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            if stop_loop.load(Ordering::Acquire) {
                break;
            }
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /health ") {
                serde_json::json!({
                    "ok": true,
                    "projects": [&canonical_other_s],
                    "sourceProjectPath": &canonical_other_s,
                })
                .to_string()
            } else {
                serde_json::json!({"ok": false, "error": "projectPath not in allow-list"})
                    .to_string()
            };
            let status = if req.starts_with("GET /health ") {
                "200 OK"
            } else {
                "403 Forbidden"
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let root_err = run_ship(
        &[
            "--port".into(),
            dead_srv.port().to_string(),
            "--supervisor-port".into(),
            sup_port.to_string(),
        ],
        &repo,
    )
    .expect_err("mutating run_ship must fail fast when root is not in live supervisor allow-list");
    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(("127.0.0.1", sup_port));
    let _ = sup_thread.join();
    assert!(
        root_err.contains("allow-list") || root_err.contains("canonical"),
        "expected supervisor allow-list mismatch error, got: {root_err}"
    );
}

#[test]
#[cfg(unix)]
fn release_server_canonicalizes_symlinked_data_root_so_slots_survive_worktree_removal() {
    use std::os::unix::fs::PermissionsExt;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let tmp = tempfile::tempdir().expect("tempdir");
    let canonical = tmp.path().join("canonical");
    let worktree = tmp.path().join("ephemeral-wt");
    fs::create_dir_all(canonical.join("data/releases")).unwrap();
    fs::create_dir_all(worktree.join("scripts")).unwrap();
    std::os::unix::fs::symlink(canonical.join("data"), worktree.join("data")).unwrap();

    for script in ["release_server.sh", "deploy_receipt.sh"] {
        let src = repo_root.join("scripts").join(script);
        let dst = worktree.join("scripts").join(script);
        fs::copy(&src, &dst).unwrap();
        let mut perms = fs::metadata(&dst).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms).unwrap();
    }

    let srv_bin = tmp.path().join("fake-server");
    let mgr_bin = tmp.path().join("fake-manager");
    fs::write(&srv_bin, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(&mgr_bin, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&srv_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&mgr_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let out = std::process::Command::new("bash")
        .arg(worktree.join("scripts/release_server.sh"))
        .args([
            srv_bin.to_string_lossy().as_ref(),
            "--project",
            worktree.to_string_lossy().as_ref(),
            "--manager",
            mgr_bin.to_string_lossy().as_ref(),
            "--source-revision",
            &"a".repeat(40),
            "--no-restart",
        ])
        .output()
        .expect("run release_server.sh");
    assert!(
        out.status.success(),
        "release_server.sh failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    fs::remove_dir_all(&worktree).unwrap();
    let current = canonical.join("data/releases/current");
    let mgr_current = canonical.join("data/releases/manager-current");
    assert!(
        current.join("tofu-server").is_file(),
        "current symlink broke after worktree removal: {:?}",
        fs::read_link(&current)
    );
    assert!(
        mgr_current.join("tofu-manager").is_file(),
        "manager-current symlink broke after worktree removal: {:?}",
        fs::read_link(&mgr_current)
    );
}

#[cfg(unix)]
#[test]
fn prewarmed_generation_is_reused_only_for_clean_matching_runtime_roles() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    fs::write(root.join("README.md"), "clean\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    let head = git_head(root).unwrap();

    let gen_dir = root.join("target/tofu-managed-server/generations/gen1");
    fs::create_dir_all(&gen_dir).unwrap();
    let srv = gen_dir.join("tofu-server");
    let eng = gen_dir.join("tofu-engine");
    let sql = gen_dir.join("tofu-sql-authority");
    fs::write(&srv, b"#!/bin/sh\necho server\n").unwrap();
    fs::hard_link(&srv, &eng).unwrap();
    fs::write(&sql, b"#!/bin/sh\necho sql\n").unwrap();
    for p in [&srv, &sql] {
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let srv_sha = sha256_file(&srv).unwrap();
    let sql_sha = sha256_file(&sql).unwrap();

    let manifest = json!({
        "format": "tofu.runtime-generation/v1",
        "sourceRevision": head,
        "binaries": {
            "tofu-server": { "path": srv.to_string_lossy(), "sha256": srv_sha },
            "tofu-engine": { "path": eng.to_string_lossy(), "sha256": srv_sha },
            "tofu-sql-authority": { "path": sql.to_string_lossy(), "sha256": sql_sha }
        }
    });
    fs::write(
        root.join("target/tofu-managed-server/generation.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let mut plan = compute_ship_plan(
        &sample_graph(),
        &["packages/tofu-server/src/lib.rs".to_owned()],
        &healthy_live(),
        false,
        false,
        true,
    );
    plan.build.server = true;
    plan.build.engine = true;
    plan.build.sql_authority = true;
    plan.build.tofu_db = false;
    plan.build.manager = false;

    let staged_dir = root.join("target/ship/release");
    assert!(try_reuse_prewarmed_generation_into(
        root,
        &staged_dir,
        &plan,
        &head
    ));
    assert_eq!(
        sha256_file(&staged_dir.join("tofu-server")).unwrap(),
        srv_sha
    );
    assert_eq!(
        sha256_file(&staged_dir.join("tofu-sql-authority")).unwrap(),
        sql_sha
    );

    let mut with_mgr = plan.clone();
    with_mgr.build.manager = true;
    assert!(!try_reuse_prewarmed_generation_into(
        root,
        &staged_dir,
        &with_mgr,
        &head
    ));

    fs::write(root.join("README.md"), "dirty\n").unwrap();
    assert!(!try_reuse_prewarmed_generation_into(
        root,
        &staged_dir,
        &plan,
        &head
    ));
    fs::write(root.join("README.md"), "clean\n").unwrap();

    fs::write(&sql, b"#!/bin/sh\necho tampered\n").unwrap();
    assert!(!try_reuse_prewarmed_generation_into(
        root,
        &staged_dir,
        &plan,
        &head
    ));
}

#[cfg(unix)]
#[test]
fn reverify_only_refuses_dead_or_mismatched_server_and_always_runs_smoke() {
    let rev = "f".repeat(40);
    let manifest = br#"{"main":{"file":"assets/app.js"}}"#;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let slot = root.join("data/releases").join("a".repeat(64));
    fs::create_dir_all(&slot).unwrap();
    fs::write(
        slot.join("deploy-receipt.json"),
        json!({"state": "verified"}).to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();
    let log = root.join("receipt.log");
    let script = root.join("receipt.sh");
    write_executable_script(
        &script,
        &format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 0\n", log.display()),
    );

    let plan = ShipPlan {
        mode: ShipMode::ReverifyOnly,
        build: BuildSelection::default(),
        changed_files: Vec::new(),
        reasons: vec!["test reverify".into()],
        activate_manager: false,
    };

    // 1. Dead server MUST fail closed inside ReverifyOnly.
    let mut dead_live = healthy_live();
    dead_live.server_up = false;
    let err_dead = execute_in_place_ship_with(
        &InPlaceShipContext {
            root,
            plan: &plan,
            live: &dead_live,
            revision: &rev,
            server_url: "http://127.0.0.1:15000",
            supervisor_url: "http://127.0.0.1:15001",
            port: 15000,
            scratch: &scratch,
            receipt_script: &script,
            probes: &[],
            verify_cmds: &[],
            json_output: true,
            total_started: Instant::now(),
        },
        FrontendRefreshHooks::default(),
    )
    .unwrap_err();
    assert!(err_dead.contains("refusing ReverifyOnly"), "{err_dead}");

    // 2. Mismatched live binary MUST fail closed inside ReverifyOnly.
    let mut mismatch_live = healthy_live();
    mismatch_live.running_binary_sha = Some("9".repeat(64));
    let err_mismatch = execute_in_place_ship_with(
        &InPlaceShipContext {
            root,
            plan: &plan,
            live: &mismatch_live,
            revision: &rev,
            server_url: "http://127.0.0.1:15000",
            supervisor_url: "http://127.0.0.1:15001",
            port: 15000,
            scratch: &scratch,
            receipt_script: &script,
            probes: &[],
            verify_cmds: &[],
            json_output: true,
            total_started: Instant::now(),
        },
        FrontendRefreshHooks::default(),
    )
    .unwrap_err();
    assert!(
        err_mismatch.contains("refusing ReverifyOnly"),
        "{err_mismatch}"
    );

    // 3. Matching live slot with degraded frontend (`release_slot_verified == true`)
    //    MUST still run smoke AND reverify_release_slot!
    let mut degraded_live = healthy_live();
    degraded_live.release_slot_verified = true;
    degraded_live.live_frontend_degraded = true;
    let smoke_ran = Arc::new(AtomicBool::new(false));
    let smoke_ran_flag = Arc::clone(&smoke_ran);
    let outcome = execute_in_place_ship_with(
        &InPlaceShipContext {
            root,
            plan: &plan,
            live: &degraded_live,
            revision: &rev,
            server_url: "http://127.0.0.1:15000",
            supervisor_url: "http://127.0.0.1:15001",
            port: 15000,
            scratch: &scratch,
            receipt_script: &script,
            probes: &[],
            verify_cmds: &[],
            json_output: true,
            total_started: Instant::now(),
        },
        FrontendRefreshHooks {
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(manifest, "assets/app.js"))),
            run_smoke: Box::new(move |_, _, _, _| {
                smoke_ran_flag.store(true, Ordering::SeqCst);
                (true, 0, 1, String::new())
            }),
            ..FrontendRefreshHooks::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(outcome.ok);
    assert!(
        smoke_ran.load(Ordering::SeqCst),
        "ReverifyOnly must always run smoke"
    );
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("reverify "),
        "ReverifyOnly must always run reverify_release_slot: {calls}"
    );
}

#[test]
fn prepare_plan_source_is_read_only_and_never_creates_data_scratch_ship() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("packages/demo")).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "ToFu")
            .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
            .env("GIT_COMMITTER_NAME", "ToFu")
            .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"packages/demo\"]\n",
    )
    .unwrap();
    fs::write(
        repo.join("packages/demo/Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let head = git_head(&repo).unwrap();

    // 1. Clean checkout inspects `repo` directly with zero temp dir and zero `data/scratch/ship`.
    let (guard_clean, path_clean) = prepare_plan_source(&repo, &head).unwrap();
    assert!(guard_clean.is_none());
    assert_eq!(path_clean, repo);
    assert!(!repo.join("data/scratch/ship").exists());

    // 2. Dirty nested `packages/demo/Cargo.toml` stages into `$TMPDIR`, NEVER `data/scratch/ship`.
    fs::write(
        repo.join("packages/demo/Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n",
    )
    .unwrap();
    let (guard_dirty, path_dirty) = prepare_plan_source(&repo, &head).unwrap();
    assert!(guard_dirty.is_some());
    assert_ne!(path_dirty, repo);
    assert!(
        !path_dirty.starts_with(&repo),
        "plan source must not write inside repo: {}",
        path_dirty.display()
    );
    assert!(
        !repo.join("data/scratch/ship").exists(),
        "plan must NEVER create data/scratch/ship"
    );
    assert!(
        fs::read_to_string(path_dirty.join("packages/demo/Cargo.toml"))
            .unwrap()
            .contains("0.1.0")
    );
}

#[test]
fn replace_directory_falls_back_cleanly_when_rename_exchange_is_unsupported() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src-tree");
    let dst = tmp.path().join("live-tree");
    write_file_atomically(&src.join("manifest.json"), b"v2");
    write_file_atomically(&dst.join("manifest.json"), b"v1");

    let mut renames = 0usize;
    replace_dir_atomically_with_exchange(
        &src,
        &dst,
        |from, to| {
            renames += 1;
            fs::rename(from, to)
        },
        |_staging, _dst| ExchangeOutcome::UnsupportedFallback,
    )
    .expect("unsupported RENAME_EXCHANGE must fall back to portable two-rename swap");

    assert_eq!(
        renames, 2,
        "expected portable two-rename swap after UnsupportedFallback"
    );
    assert_eq!(fs::read(dst.join("manifest.json")).unwrap(), b"v2");
    assert_eq!(fs::read(src.join("manifest.json")).unwrap(), b"v2");
    // No leftover hidden restore/old sibling directories.
    let leftover: Vec<String> = fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(
        leftover.is_empty(),
        "stray temp dirs left behind: {leftover:?}"
    );
}
