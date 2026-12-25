use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use serde_json::json;

use super::deploy::{
    acquire_ship_lock_if_needed, attempt_release_rollback_with, build_ship_verdict_json,
    emit_ship_verdict, enqueue_green_spine_sweep_request, execute_in_place_ship_with,
    read_receipt_frontend_manifest_sha, run_frontend_only_refresh, FrontendRefreshHooks,
    InPlaceShipContext, RollbackContext, ShipLockGuard, SHIP_LOCK_REL_PATH,
};
use super::inspect::*;
use super::planner::*;
use super::probe::*;
use super::publish::*;
use super::tests_planner::{healthy_live, sample_graph};
use super::verify_live::verify_live_usage;
use super::*;

#[test]
fn ship_snapshot_excludes_index_worktree_and_untracked_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success())
    };
    git(&["init", "-q"]);
    let file = root.join("Cargo.toml");
    fs::write(&file, "committed").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.org",
        "commit",
        "-qm",
        "base",
    ]);
    let head = git_head(root).unwrap();
    fs::write(&file, "staged").unwrap();
    git(&["add", "."]);
    fs::write(&file, "unfinished").unwrap();
    fs::write(root.join("extra.rs"), "private").unwrap();
    let snapshot = deploy::ship_source(root, &head).unwrap();
    let src = snapshot.path();
    assert_eq!(
        fs::read_to_string(src.join("Cargo.toml")).unwrap(),
        "committed"
    );
    assert!(!src.join("extra.rs").exists());
    assert!(git_changed_files_since(src, Some(&head))
        .unwrap()
        .is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), "unfinished");
    assert!(deploy::ship_source(root, &"0".repeat(40)).is_err());
}

#[test]
fn ship_counts_both_owners_of_staged_and_committed_renames() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    git(&["config", "core.quotePath", "true"]);
    git(&["config", "diff.renames", "true"]);
    let old = "packages/tofu-server/src/数据.rs";
    let new = "frontend/src/moved -> 组件.ts";
    fs::create_dir_all(root.join("packages/tofu-server/src")).unwrap();
    fs::create_dir_all(root.join("frontend/src")).unwrap();
    fs::write(root.join(old), "// shared").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "source"]);
    let base = git_head(root).unwrap();
    git(&["mv", old, new]);
    let staged = git_changed_files_since(root, Some(&base)).unwrap();
    assert_eq!(staged, [new, old]);
    git(&["commit", "-qm", "move"]);
    let committed = git_changed_files_since(root, Some(&base)).unwrap();
    assert_eq!(committed, staged);
    assert!(git_changed_files_since(root, Some("missing-ref")).is_err());
    let plan = compute_ship_plan(
        &sample_graph(),
        &committed,
        &healthy_live(),
        false,
        false,
        false,
    );
    assert!(plan.build.server && plan.build.engine && plan.build.frontend);
}

pub(super) fn spawn_loopback_http(
    responses: Vec<(&'static str, String)>,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut seen_paths = Vec::new();
        for (status_line, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
            seen_paths.push(path);
            let mut header = String::new();
            loop {
                header.clear();
                let n = reader.read_line(&mut header).unwrap();
                if n == 0 || header == "\r\n" {
                    break;
                }
            }
            let raw = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(raw.as_bytes()).unwrap();
        }
        seen_paths
    });
    (format!("http://{addr}"), handle)
}

/// Holds a bound loopback `TcpListener` whose background thread immediately
/// drops every accepted stream without writing bytes. Keeping the listener
/// bound prevents ephemeral port reuse races across concurrent tests; `Drop`
/// sets `stop`, wakes `accept()` with a single loopback connection, and joins
/// the thread cleanly.
#[must_use]
struct DeadLoopbackEndpoint {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl DeadLoopbackEndpoint {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let handle = thread::spawn(move || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    drop(stream);
                    if stop_loop.load(Ordering::Acquire) {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {
                    if stop_loop.load(Ordering::Acquire) {
                        break;
                    }
                }
                Err(_) => break,
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for DeadLoopbackEndpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, HTTP_IO_TIMEOUT);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn loopback_http_probes_inspect_live_and_digest_helpers_work_hermetically() {
    let manifest_body = r#"{"entry":"assets/app.js"}"#;
    let expected_manifest_sha = sha256_bytes(manifest_body.as_bytes());
    let expected_bin_sha = "4".repeat(64);
    let server_health = json!({
        "ok": true,
        "pid": 4242,
        "bootId": "boot-fresh-1",
        "codeFingerprint": { "digest": expected_bin_sha },
        "frontend": { "ready": true, "degraded": false }
    })
    .to_string();

    // Exercise run_probes across ok, bad status, bad JSON, missing field, wrong value
    let (probe_url, probe_srv) = spawn_loopback_http(vec![
        (
            "200 OK",
            json!({"ok": true, "nested": {"v": 7}}).to_string(),
        ),
        ("503 Service Unavailable", "{}".into()),
        ("200 OK", "not-json".into()),
        ("200 OK", json!({"ok": true}).to_string()),
        ("200 OK", json!({"ok": false}).to_string()),
    ]);
    let specs = vec![
        parse_probe_spec("GET:/ok:200=nested.v:7").unwrap(),
        parse_probe_spec("GET:/down:200").unwrap(),
        parse_probe_spec("GET:/text:200=ok:true").unwrap(),
        parse_probe_spec("GET:/missing:200=nested.v:7").unwrap(),
        parse_probe_spec("GET:/wrong:200=ok:true").unwrap(),
    ];
    let outcomes = run_probes(&probe_url, &specs);
    assert_eq!(probe_srv.join().unwrap().len(), 5);
    assert!(outcomes[0].ok && outcomes[0].status == 200);
    assert!(!outcomes[1].ok && outcomes[1].detail.contains("HTTP 503 not in expected"));
    assert!(!outcomes[2].ok && outcomes[2].detail.contains("body is not JSON"));
    assert!(!outcomes[3].ok && outcomes[3].detail.contains("JSON field 'nested.v' missing"));
    assert!(!outcomes[4].ok && outcomes[4].detail.contains("expected 'true'"));

    // Dropping a dead endpoint before any connection joins cleanly.
    drop(DeadLoopbackEndpoint::spawn());

    // Dead loopback endpoint (bound listener that immediately drops accepted
    // streams) fails probes without a bind-and-drop ephemeral port reuse race.
    let dead_probe = DeadLoopbackEndpoint::spawn();
    let dead_out = run_probes(
        &dead_probe.url(),
        &[
            parse_probe_spec("/api/health").unwrap(),
            parse_probe_spec("/api/ready").unwrap(),
        ],
    );
    for outcome in &dead_out {
        assert!(
            !outcome.ok && outcome.status == 0,
            "expected failed dead-endpoint probe, got ok={} status={} detail={}",
            outcome.ok,
            outcome.status,
            outcome.detail
        );
        assert!(
            outcome.detail.contains("malformed HTTP response")
                || outcome.detail.contains("read GET ")
                || outcome.detail.contains("write GET "),
            "unexpected dead-endpoint detail: {}",
            outcome.detail
        );
    }
    drop(dead_probe);

    // Reserved port 0 (RFC 6335) is never bound to a listener, so connect fails
    // deterministically without a bind-and-drop ephemeral port reuse race.
    let closed_out = run_probes(
        "http://127.0.0.1:0",
        &[parse_probe_spec("/api/health").unwrap()],
    );
    assert!(!closed_out[0].ok && closed_out[0].status == 0);
    assert!(
        closed_out[0].detail.contains("connect 127.0.0.1:"),
        "unexpected connect-error detail: {}",
        closed_out[0].detail
    );

    // Exercise poll_live_digest, measure_live_manifest_sha, and inspect_live
    let (srv_url, srv_handle) = spawn_loopback_http(vec![
        ("200 OK", server_health.clone()),
        ("200 OK", manifest_body.to_owned()),
        ("200 OK", server_health),
    ]);
    let (pid, boot_id) = poll_live_digest(&srv_url, &expected_bin_sha, Some("boot-old-0")).unwrap();
    assert_eq!(pid, 4242);
    assert_eq!(boot_id, "boot-fresh-1");
    let live_manifest = measure_live_manifest_sha(&srv_url).unwrap();
    assert_eq!(live_manifest, expected_manifest_sha);

    let rev = "b".repeat(40);
    let (sup_url, sup_handle) = spawn_loopback_http(vec![
        (
            "200 OK",
            json!({
                "ok": true,
                "identity": "path-replaced",
                "executable": {"sha256": "5".repeat(64), "published": false}
            })
            .to_string(),
        ),
        (
            "200 OK",
            json!({
                "workerRuntime": {"sourceRevision": rev},
                "pid": 4242,
                "nativeStorageService": {"state": "ready"},
                "lastRestart": {
                    "outcome": "spawned", "workerPid": 4242,
                    "serverBinarySha256": expected_bin_sha, "storageBinarySha256": "9".repeat(64)
                }
            })
            .to_string(),
        ),
    ]);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let slot = root.join("data/releases").join(&expected_bin_sha);
    fs::create_dir_all(&slot).unwrap();
    fs::write(slot.join("tofu-server"), b"srv").unwrap();
    fs::write(slot.join("tofu-engine"), b"eng").unwrap();
    fs::write(slot.join("tofu-sql-authority"), b"sql").unwrap();
    fs::write(
        slot.join("manifest.json"),
        json!({"sha256": expected_bin_sha, "sourceRevision": rev}).to_string(),
    )
    .unwrap();
    fs::write(
        slot.join("deploy-receipt.json"),
        json!({"state": "verified"}).to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();
    let mgr_dir = root.join("data/releases/manager-current");
    fs::create_dir_all(&mgr_dir).unwrap();
    fs::write(mgr_dir.join("tofu-manager"), b"mgr-bytes").unwrap();
    fs::write(slot.join("tofu-db"), b"tofudb-bytes").unwrap();
    let fe_dir = root.join("static/vite");
    fs::create_dir_all(&fe_dir).unwrap();
    fs::write(fe_dir.join("manifest.json"), manifest_body).unwrap();

    let snap = inspect_live(root, &srv_url, &sup_url);
    assert_eq!(srv_handle.join().unwrap().len(), 3);
    let sup_paths = sup_handle.join().unwrap();
    assert_eq!(sup_paths[0], "/health");
    assert!(sup_paths[1].starts_with("/status?projectPath="));
    assert!(snap.server_up);
    assert_eq!(snap.server_pid, Some(4242));
    assert_eq!(snap.live_boot_id.as_deref(), Some("boot-fresh-1"));
    assert!(snap.manager_up);
    assert_eq!(snap.running_revision.as_deref(), Some(rev.as_str()));
    assert_eq!(
        snap.running_binary_sha.as_deref(),
        Some(expected_bin_sha.as_str())
    );
    assert_eq!(
        snap.release_slot_sha.as_deref(),
        Some(expected_bin_sha.as_str())
    );
    assert!(snap.release_slot_verified);
    assert!(snap.has_slot_server && snap.has_slot_engine && snap.has_slot_sql_authority);
    assert!(snap.has_slot_manager);
    assert_eq!(snap.manager_published, Some(false));
    assert_eq!(snap.manager_identity.as_deref(), Some("path-replaced"));
    assert!(snap.has_tofu_db);
    assert_eq!(
        snap.manager_published_sha.as_deref(),
        Some(sha256_bytes(b"mgr-bytes").as_str())
    );
    assert!(snap.tofu_db_sha.is_some());
    assert_eq!(snap.running_tofu_db_sha, Some("9".repeat(64)));
    assert_ne!(snap.tofu_db_sha, snap.running_tofu_db_sha);
    assert!(snap.frontend_bundle_present && snap.live_frontend_ok && !snap.live_frontend_degraded);
    assert_eq!(
        snap.disk_frontend_manifest_sha.as_deref(),
        Some(sha256_bytes(manifest_body.as_bytes()).as_str())
    );
    assert_eq!(snap.release_slot_frontend_manifest_sha, None);
}

#[test]
fn storage_attestation_belongs_to_the_active_worker_and_ready_native_service() {
    let server = "a".repeat(64);
    let storage = "b".repeat(64);
    let status = json!({
        "pid": 21,
        "nativeStorageService": {"state": "ready"},
        "lastRestart": {
            "outcome": "spawned", "workerPid": 21, "serverBinarySha256": server,
            "storageBinarySha256": storage
        }
    });
    assert_eq!(running_storage_sha(&status, 21, &server), Some(storage));
    assert_eq!(running_storage_sha(&status, 22, &server), None);
    assert_eq!(running_storage_sha(&status, 21, &"c".repeat(64)), None);
    for (pointer, invalid) in [
        ("/pid", json!(20)),
        ("/lastRestart/workerPid", json!(20)),
        ("/lastRestart/outcome", json!("failed")),
        ("/lastRestart/storageBinarySha256", json!("unknown")),
        ("/lastRestart/storageBinarySha256", json!("z".repeat(64))),
        ("/nativeStorageService/state", json!("stopped")),
        ("/nativeStorageService", json!(null)),
    ] {
        let mut other = status.clone();
        *other.pointer_mut(pointer).unwrap() = invalid;
        assert_eq!(running_storage_sha(&other, 21, &server), None, "{pointer}");
    }
}

#[test]
fn provenance_prune_verify_cmds_scripts_and_cli_parsing_behave_deterministically() {
    assert_eq!(tail_lines("a\nb\nc\nd", 2), "c\nd");
    assert_eq!(tail_lines("only", 5), "only");

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let scratch = create_ship_scratch(root).unwrap();
    assert!(scratch.is_dir());
    {
        let _guard = TempDirDrop(scratch.clone());
    }
    assert!(!scratch.exists());

    // Provenance JSON with and without tofu-db/manager + empty vs populated cargo args
    let srv = root.join("srv");
    let eng = root.join("eng");
    let sql = root.join("sql");
    let db = root.join("tofu-db");
    let mgr = root.join("mgr");
    fs::write(&srv, b"server-bin").unwrap();
    fs::write(&eng, b"engine-bin").unwrap();
    fs::write(&sql, b"sql-bin").unwrap();
    fs::write(&db, b"tofudb-bin").unwrap();
    fs::write(&mgr, b"mgr-bin").unwrap();
    let fe_info = json!({
        "manifestSha256": "a".repeat(64),
        "treeSha256": "b".repeat(64),
        "files": 3,
        "entries": 1,
        "bytes": 128,
        "entryChunk": "assets/index.js"
    });
    let binding = ByteBindingProof {
        verified: true,
        literals_checked: 12,
        verification_scope: "own".into(),
    };
    let prov = build_provenance_json(
        "1111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222",
        &["build".into(), "--release".into()],
        &srv,
        &eng,
        &sql,
        Some(&db),
        Some(&mgr),
        &fe_info,
        &binding,
    )
    .unwrap();
    assert_eq!(prov["command"], "cargo build --release");
    assert_eq!(prov["sourceMovedDuringBuild"], true);
    assert_eq!(prov["verified"], true);
    assert_eq!(prov["literalsChecked"], 12);
    assert_eq!(prov["verificationScope"], "own");
    let prov_artifacts = prov["artifacts"].as_array().unwrap();
    assert_eq!(prov_artifacts.len(), 6);
    assert!(prov_artifacts
        .iter()
        .any(|a| a["role"] == "tofu-db" && a["sha256"] == sha256_bytes(b"tofudb-bin")));
    assert_eq!(prov["frontend"]["entryChunk"], "assets/index.js");

    let reused_prov = build_provenance_json(
        "1111111111111111111111111111111111111111",
        "1111111111111111111111111111111111111111",
        &[],
        &srv,
        &eng,
        &sql,
        None,
        None,
        &fe_info,
        &binding,
    )
    .unwrap();
    assert_eq!(
        reused_prov["command"],
        "tofu-xtask ship (reused verified binaries)"
    );
    assert_eq!(reused_prov["sourceMovedDuringBuild"], false);
    assert_eq!(reused_prov["verified"], true);
    assert_eq!(reused_prov["artifacts"].as_array().unwrap().len(), 4);

    // prune_old_releases keeps current + up to 3 newest 64-hex dirs and ignores non-hex dirs
    let releases = root.join("data/releases");
    fs::create_dir_all(releases.join("not-a-sha")).unwrap();
    let mut hex_dirs = Vec::new();
    for ch in ['a', 'b', 'c', 'd', 'e', 'f'] {
        let d = releases.join(ch.to_string().repeat(64));
        fs::create_dir_all(&d).unwrap();
        hex_dirs.push(d);
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&hex_dirs[0], releases.join("current")).unwrap();
    prune_old_releases(root);
    assert!(hex_dirs[0].is_dir(), "current slot must never be pruned");
    assert!(
        releases.join("not-a-sha").is_dir(),
        "non-sha dir must be untouched"
    );
    let remaining_hex = hex_dirs.iter().filter(|d| d.is_dir()).count();
    assert!(
        (3..=4).contains(&remaining_hex),
        "expected current + 3 newest slots to remain, got {remaining_hex}"
    );

    // run_verify_cmds sets expected env vars and reports exit codes
    let cmd_outcomes = run_verify_cmds(
        root,
        "http://127.0.0.1:15999",
        15999,
        "ship:test",
        &[
            "printf '%s|%s|%s' \"$TOFU_LIVE_URL\" \"$TOFU_LIVE_PORT\" \"$TOFU_SHIP_MODE\"".into(),
            "echo boom >&2; exit 7".into(),
        ],
    );
    assert!(cmd_outcomes[0].ok && cmd_outcomes[0].exit_code == 0);
    assert_eq!(
        cmd_outcomes[0].output_tail,
        "http://127.0.0.1:15999|15999|ship:test"
    );
    assert!(!cmd_outcomes[1].ok && cmd_outcomes[1].exit_code == 7);
    assert!(cmd_outcomes[1].output_tail.contains("boom"));

    // run_script_checked succeeds and reports failing script output (use /bin/sh to avoid ETXTBSY)
    #[cfg(unix)]
    {
        let sh = Path::new("/bin/sh");
        let out = run_script_checked(
            root,
            sh,
            &[
                "-c".into(),
                "echo \"hello $TEST_VAR $1\"".into(),
                "sh".into(),
                "world".into(),
            ],
            &[("TEST_VAR", "ship")],
            root,
        )
        .unwrap();
        assert_eq!(out.trim(), "hello ship world");

        let err = run_script_checked(
            root,
            sh,
            &["-c".into(), "echo bad >&2; exit 19".into()],
            &[],
            root,
        )
        .unwrap_err();
        assert!(err.contains("sh exited Some(19)"), "{err}");
        assert!(err.contains("bad"), "{err}");
    }

    // emit_ship_verdict + usage helpers + target_dir
    let plan = compute_ship_plan(&sample_graph(), &[], &healthy_live(), false, false, false);
    emit_ship_verdict(
        true,
        true,
        "verified",
        &plan,
        "a".repeat(40).as_str(),
        "http://127.0.0.1:15000",
        "1".repeat(64).as_str(),
        "6".repeat(64).as_str(),
        "2".repeat(64).as_str(),
        1234,
        "boot-1234567890",
        true,
        "",
        &[],
        &cmd_outcomes,
        10,
        20,
        30,
        None,
    );
    emit_ship_verdict(
        false,
        false,
        "failed",
        &plan,
        "a".repeat(40).as_str(),
        "http://127.0.0.1:15000",
        "1".repeat(64).as_str(),
        "6".repeat(64).as_str(),
        "2".repeat(64).as_str(),
        1234,
        "boot-1234567890",
        false,
        "smoke boom",
        &[ProbeOutcome {
            spec: "/api/health".into(),
            ok: false,
            status: 500,
            elapsed_ms: 5,
            detail: "HTTP 500".into(),
        }],
        &cmd_outcomes,
        10,
        20,
        30,
        Some(root.join("deploy-receipt.json")),
    );
    assert!(verify_live_usage().contains("tofu-xtask verify-live"));
    assert!(ship_usage().contains("tofu-xtask ship"));
    let td = target_dir(root);
    assert!(td.is_absolute());

    // CLI argument parsing for run_verify_live and run_ship
    assert_eq!(
        run_verify_live(&["--help".into()], root).unwrap(),
        ExitCode::SUCCESS
    );
    assert!(run_verify_live(&["--bogus".into()], root)
        .unwrap_err()
        .contains("unknown verify-live argument: --bogus"));
    assert!(run_verify_live(&["--probe".into()], root)
        .unwrap_err()
        .contains("--probe requires a spec"));
    assert!(run_verify_live(&["--verify-cmd".into()], root)
        .unwrap_err()
        .contains("--verify-cmd requires a shell command"));

    assert_eq!(
        run_ship(&["--help".into()], root).unwrap(),
        ExitCode::SUCCESS
    );
    assert!(run_ship(&["--bogus".into()], root)
        .unwrap_err()
        .contains("unknown ship argument: --bogus"));
    assert!(run_ship(&["--port".into(), "nope".into()], root)
        .unwrap_err()
        .contains("invalid --port 'nope'"));
    assert!(run_ship(&["--supervisor-port".into(), "nope".into()], root)
        .unwrap_err()
        .contains("invalid --supervisor-port 'nope'"));
    assert!(run_ship(&["--probe".into()], root)
        .unwrap_err()
        .contains("--probe requires a spec"));
    assert!(run_ship(&["--verify-cmd".into()], root)
        .unwrap_err()
        .contains("--verify-cmd requires a command"));

    // git_head fails cleanly outside a git repo, and works in repo root
    assert!(git_head(root)
        .unwrap_err()
        .contains("git rev-parse HEAD failed"));
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let head = git_head(repo_root).unwrap();
    assert_eq!(head.len(), 40);
    git_changed_files_since(repo_root, Some(&head)).unwrap();

    // End-to-end run_ship --plan against held dead loopback ports (never touches 15000)
    let dead_srv = DeadLoopbackEndpoint::spawn();
    let dead_sup = DeadLoopbackEndpoint::spawn();
    let srv_port = dead_srv.port();
    let sup_port = dead_sup.port();
    let plan_json_exit = run_ship(
        &[
            "--plan".into(),
            "--json".into(),
            "--full".into(),
            "--skip-frontend".into(),
            "--port".into(),
            srv_port.to_string(),
            "--supervisor-port".into(),
            sup_port.to_string(),
        ],
        repo_root,
    )
    .unwrap();
    assert_eq!(plan_json_exit, ExitCode::SUCCESS);

    let plan_text_exit = run_ship(
        &[
            "--plan".into(),
            "--frontend-only".into(),
            "--port".into(),
            srv_port.to_string(),
            "--supervisor-port".into(),
            sup_port.to_string(),
        ],
        repo_root,
    )
    .unwrap();
    assert_eq!(plan_text_exit, ExitCode::SUCCESS);
}

#[test]
fn verify_release_bytes_and_provenance_gate_honest_and_stale_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let srv = root.join("tofu-server");
    let eng = root.join("tofu-engine");
    let sql = root.join("tofu-sql-authority");
    let db = root.join("tofu-db");
    let mgr = root.join("tofu-manager");
    fs::write(&srv, b"same-multicall-bytes").unwrap();
    fs::write(&eng, b"same-multicall-bytes").unwrap();
    fs::write(&sql, b"sql-bytes").unwrap();
    fs::write(&db, b"tofudb-bytes").unwrap();
    fs::write(&mgr, b"mgr-bytes").unwrap();

    let srv_sha = sha256_file(&srv).unwrap();
    let eng_sha = sha256_file(&eng).unwrap();
    let multicall_plan =
        build_verify_plan_json(&srv, &srv_sha, &eng, &eng_sha, &sql, Some(&db), Some(&mgr));
    assert_eq!(
        multicall_plan["multicallLinks"].as_array().unwrap().len(),
        1
    );
    let multicall_argv: Vec<&str> = multicall_plan["commandArgv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        !multicall_argv.contains(&"tofu-core-rs"),
        "multicall engine must resolve via multicallLinks rather than standalone tofu-core-rs"
    );
    assert!(
        multicall_argv.contains(&"tofu-db"),
        "tofu-db must be included in verify plan commandArgv when present"
    );
    assert_eq!(multicall_plan["artifacts"].as_array().unwrap().len(), 5);
    assert!(multicall_plan["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["role"] == "tofu-db"));

    let standalone_plan =
        build_verify_plan_json(&srv, &srv_sha, &eng, &"9".repeat(64), &sql, None, None);
    assert!(standalone_plan["multicallLinks"]
        .as_array()
        .unwrap()
        .is_empty());
    let standalone_argv: Vec<&str> = standalone_plan["commandArgv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(standalone_argv.contains(&"tofu-core-rs"));
    assert!(!standalone_argv.contains(&"tofu-db"));
    assert_eq!(standalone_plan["artifacts"].as_array().unwrap().len(), 3);

    // Stub verifier: honest pass
    let ok_script = root.join("verify_ok.cjs");
    fs::write(
        &ok_script,
        r#"process.stdout.write(JSON.stringify({
  verified: true,
  workspacePresent: true,
  binaries: [
    { role: "server", literalScope: "own", literals: [{ literal: "a" }, { literal: "b" }, { literal: "c" }] },
    { role: "engine", literalScope: "own", literals: [{ literal: "a" }, { literal: "b" }, { literal: "c" }] }
  ],
  failures: []
}));"#,
    )
    .unwrap();
    let rev = "a".repeat(40);
    let proof = verify_release_bytes(root, &ok_script, &rev, &multicall_plan, root).unwrap();
    assert_eq!(
        proof,
        ByteBindingProof {
            verified: true,
            literals_checked: 6,
            verification_scope: "own".into(),
        }
    );

    // Stub verifier: stale binary refusal names role & reason
    let stale_script = root.join("verify_stale.cjs");
    fs::write(
        &stale_script,
        r#"process.stdout.write(JSON.stringify({
  verified: false,
  workspacePresent: true,
  binaries: [],
  failures: [{ role: "server", reason: "literal-absent", detail: "missing newest literal" }]
})); process.exit(7);"#,
    )
    .unwrap();
    let err = verify_release_bytes(root, &stale_script, &rev, &multicall_plan, root).unwrap_err();
    assert!(err.contains("build-literals-unverified"), "{err}");
    assert!(
        err.contains("server (literal-absent): missing newest literal"),
        "{err}"
    );

    // Stub verifier: fail closed when workspacePresent=true but 0 literals checked
    let empty_script = root.join("verify_empty.cjs");
    fs::write(
        &empty_script,
        r#"process.stdout.write(JSON.stringify({
  verified: true,
  workspacePresent: true,
  binaries: [{ role: "server", literalScope: "own", literals: [] }],
  failures: []
}));"#,
    )
    .unwrap();
    let empty_err =
        verify_release_bytes(root, &empty_script, &rev, &multicall_plan, root).unwrap_err();
    assert!(empty_err.contains("checked 0 literals"), "{empty_err}");

    // End-to-end contract check with the real scripts/deploy_receipt.sh provenance gate.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let receipt_script = repo_root.join("scripts/deploy_receipt.sh");
    let slot_dir = root.join("slot");
    fs::create_dir_all(&slot_dir).unwrap();
    run_script_checked(
        repo_root,
        &receipt_script,
        &[
            "begin".into(),
            "--release-dir".into(),
            slot_dir.to_string_lossy().into_owned(),
            "--revision".into(),
            rev.clone(),
            "--server-sha".into(),
            srv_sha.clone(),
        ],
        &[],
        root,
    )
    .unwrap();
    let fe_info = json!({
        "manifestSha256": "c".repeat(64),
        "treeSha256": "d".repeat(64),
        "files": 1,
        "entries": 1,
        "bytes": 64,
        "entryChunk": "assets/main.js"
    });
    let unverified_prov = build_provenance_json(
        &rev,
        &rev,
        &["build".into(), "--release".into()],
        &srv,
        &eng,
        &sql,
        Some(&db),
        Some(&mgr),
        &fe_info,
        &ByteBindingProof {
            verified: false,
            literals_checked: 0,
            verification_scope: "own".into(),
        },
    )
    .unwrap();
    let unverified_err = run_script_checked(
        repo_root,
        &receipt_script,
        &[
            "provenance".into(),
            "--release-dir".into(),
            slot_dir.to_string_lossy().into_owned(),
        ],
        &[("DEPLOY_RECEIPT_BUILD", &unverified_prov.to_string())],
        root,
    )
    .unwrap_err();
    assert!(
        unverified_err.contains("build-literals-unverified"),
        "{unverified_err}"
    );

    let verified_prov = build_provenance_json(
        &rev,
        &rev,
        &["build".into(), "--release".into()],
        &srv,
        &eng,
        &sql,
        Some(&db),
        Some(&mgr),
        &fe_info,
        &proof,
    )
    .unwrap();
    run_script_checked(
        repo_root,
        &receipt_script,
        &[
            "provenance".into(),
            "--release-dir".into(),
            slot_dir.to_string_lossy().into_owned(),
        ],
        &[("DEPLOY_RECEIPT_BUILD", &verified_prov.to_string())],
        root,
    )
    .unwrap();
    let written_receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(slot_dir.join("deploy-receipt.json")).unwrap())
            .unwrap();
    let receipt_artifacts = written_receipt["build"]["artifacts"].as_array().unwrap();
    assert!(
        receipt_artifacts.iter().any(|a| a["role"] == "tofu-db"),
        "deploy-receipt.json must attest tofu-db artifact"
    );
}

#[test]
fn parse_probe_spec_preserves_query_strings_with_and_without_json_assertions() {
    let q1 = parse_probe_spec("GET:/api/v4/conversations/snapshot?active_only=true:200").unwrap();
    assert_eq!(q1.method, "GET");
    assert_eq!(q1.path, "/api/v4/conversations/snapshot?active_only=true");
    assert_eq!(q1.expected_statuses, vec![200]);
    assert_eq!(q1.json_expect, None);

    let q2 = parse_probe_spec("GET:/api/v4/memory/search?q=worktree:200").unwrap();
    assert_eq!(q2.method, "GET");
    assert_eq!(q2.path, "/api/v4/memory/search?q=worktree");
    assert_eq!(q2.expected_statuses, vec![200]);
    assert_eq!(q2.json_expect, None);

    let q3 =
        parse_probe_spec("GET:/api/v4/memory/search?q=worktree&scope=all:200,401=data.count:1")
            .unwrap();
    assert_eq!(q3.method, "GET");
    assert_eq!(q3.path, "/api/v4/memory/search?q=worktree&scope=all");
    assert_eq!(q3.expected_statuses, vec![200, 401]);
    assert_eq!(
        q3.json_expect,
        Some(("data.count".to_owned(), "1".to_owned()))
    );

    let q4 = parse_probe_spec("/api/v4/conversations/snapshot?active_only=true").unwrap();
    assert_eq!(q4.method, "GET");
    assert_eq!(q4.path, "/api/v4/conversations/snapshot?active_only=true");
    assert_eq!(q4.expected_statuses, vec![200]);
    assert_eq!(q4.json_expect, None);

    // JSON expected value containing `=` after `:STATUS=` is preserved intact.
    let q5 = parse_probe_spec("GET:/api/v4/search?a=1&b=2:200=data.expr:x=y").unwrap();
    assert_eq!(q5.path, "/api/v4/search?a=1&b=2");
    assert_eq!(q5.expected_statuses, vec![200]);
    assert_eq!(
        q5.json_expect,
        Some(("data.expr".to_owned(), "x=y".to_owned()))
    );

    // Malformed JSON assertion after `:200=` still errors cleanly.
    let bad =
        parse_probe_spec("GET:/api/v4/memory/search?q=worktree:200=missing_colon").unwrap_err();
    assert!(bad.contains("must be 'path:value'"), "{bad}");

    // End-to-end live probe over loopback with query string + JSON assertion.
    let (probe_url, srv) = spawn_loopback_http(vec![
        (
            "200 OK",
            json!({"ok": true, "data": {"count": 2}}).to_string(),
        ),
        ("200 OK", json!({"ok": true}).to_string()),
    ]);
    let outcomes = run_probes(&probe_url, &[q3.clone(), q1.clone()]);
    let seen = srv.join().unwrap();
    assert_eq!(
        seen,
        vec![
            "/api/v4/memory/search?q=worktree&scope=all",
            "/api/v4/conversations/snapshot?active_only=true"
        ]
    );
    assert!(!outcomes[0].ok && outcomes[0].detail.contains("expected '1'"));
    assert!(outcomes[1].ok && outcomes[1].status == 200);
}

#[test]
fn prune_stale_frontend_assets_keeps_current_and_previous_manifests_and_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let vite_dir = root.join("static/vite");
    let assets_dir = vite_dir.join("assets");
    fs::create_dir_all(&assets_dir).unwrap();

    // Current manifest references main-new.js, style-new.css, and logo-new.svg.
    fs::write(
        vite_dir.join("manifest.json"),
        json!({
            "frontend/src/main.ts": {
                "file": "assets/main-new.js",
                "isEntry": true,
                "css": ["assets/style-new.css"],
                "assets": ["assets/logo-new.svg"]
            }
        })
        .to_string(),
    )
    .unwrap();
    // Previous manifest references main-prev.js and style-prev.css (zero-downtime window).
    fs::write(
        vite_dir.join("previous-manifest.json"),
        json!({
            "frontend/src/main.ts": {
                "file": "assets/main-prev.js",
                "isEntry": true,
                "css": ["assets/style-prev.css"]
            }
        })
        .to_string(),
    )
    .unwrap();

    for (name, bytes) in [
        ("main-new.js", b"new-js".as_slice()),
        ("style-new.css", b"new-css".as_slice()),
        ("logo-new.svg", b"new-svg".as_slice()),
        ("main-prev.js", b"prev-js".as_slice()),
        ("style-prev.css", b"prev-css".as_slice()),
        ("main-ancient-1.js", b"stale-payload-1111111111".as_slice()),
        ("chunk-ancient-2.css", b"stale-payload-22222".as_slice()),
        ("main-next.js.publish-123-abc", b"inflight-temp".as_slice()),
    ] {
        fs::write(assets_dir.join(name), bytes).unwrap();
    }

    let report = prune_stale_frontend_assets(root);
    assert_eq!(report.removed_files, 2);
    assert_eq!(
        report.removed_bytes,
        (b"stale-payload-1111111111".len() + b"stale-payload-22222".len()) as u64
    );
    assert_eq!(report.kept_files, 6);

    // Current, previous, and in-flight files MUST remain untouched.
    for kept in [
        "main-new.js",
        "style-new.css",
        "logo-new.svg",
        "main-prev.js",
        "style-prev.css",
        "main-next.js.publish-123-abc",
    ] {
        assert!(assets_dir.join(kept).is_file(), "must keep {kept}");
    }
    assert!(!assets_dir.join("main-ancient-1.js").exists());
    assert!(!assets_dir.join("chunk-ancient-2.css").exists());

    // Corrupt previous-manifest.json MUST fail closed and delete 0 files!
    fs::write(
        assets_dir.join("orphan-during-corrupt.js"),
        b"do-not-delete",
    )
    .unwrap();
    fs::write(vite_dir.join("previous-manifest.json"), "{broken json").unwrap();
    let fail_closed_report = prune_stale_frontend_assets(root);
    assert_eq!(fail_closed_report.removed_files, 0);
    assert!(assets_dir.join("orphan-during-corrupt.js").is_file());
}

#[test]
fn release_build_verify_cli_flushes_large_piped_stdout_json_without_truncation() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let script = repo_root.join("scripts/release_build_verify.cjs");
    assert!(script.is_file(), "missing {}", script.display());

    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_root)
        .output()
        .unwrap();
    assert!(head.status.success());
    let revision = String::from_utf8_lossy(&head.stdout).trim().to_owned();

    // Construct a 40-role plan referencing `tofu-server` (whose workspace closure
    // lists ~40 crates) so both `derive` (exit 0) and `verify` (exit 7) emit >16KB
    // of pretty-printed JSON over a non-TTY pipe. Previously `process.stdout.write`
    // followed immediately by `process.exit(...)` truncated >8KB piped JSON.
    let artifacts: Vec<serde_json::Value> = (0..40)
        .map(|idx| {
            json!({
                "role": format!("server-copy-{idx:02}"),
                "kind": "file",
                "path": "target/release/tofu-server",
            })
        })
        .collect();
    let plan = json!({
        "commandArgv": ["build", "--release", "-p", "tofu-server", "--bin", "tofu-server"],
        "artifacts": artifacts,
    });
    let plan_str = plan.to_string();

    let derive_out = std::process::Command::new("node")
        .args([
            script.to_string_lossy().as_ref(),
            "derive",
            "--project",
            repo_root.to_string_lossy().as_ref(),
            "--revision",
            &revision,
            "--plan-json",
            &plan_str,
        ])
        .output()
        .unwrap();
    assert!(
        derive_out.status.success(),
        "derive failed: {}",
        String::from_utf8_lossy(&derive_out.stderr)
    );
    assert!(
        derive_out.stdout.len() > 16_384,
        "expected >16KB JSON payload to exercise pipe flush, got {} bytes",
        derive_out.stdout.len()
    );
    let derive_doc: serde_json::Value =
        serde_json::from_slice(&derive_out.stdout).expect("piped derive JSON must not truncate");
    assert_eq!(derive_doc.as_object().unwrap().len(), 40);

    // Also verify non-zero exit path (`verify` exit 7 against an empty target-dir)
    // flushes >16KB JSON cleanly before exiting.
    let empty_target = tempfile::tempdir().unwrap();
    let verify_out = std::process::Command::new("node")
        .args([
            script.to_string_lossy().as_ref(),
            "verify",
            "--project",
            repo_root.to_string_lossy().as_ref(),
            "--revision",
            &revision,
            "--target-dir",
            empty_target.path().to_string_lossy().as_ref(),
            "--plan-json",
            &plan_str,
        ])
        .output()
        .unwrap();
    assert_eq!(verify_out.status.code(), Some(7));
    assert!(
        verify_out.stdout.len() > 16_384,
        "expected >16KB verify JSON payload, got {} bytes",
        verify_out.stdout.len()
    );
    let verify_doc: serde_json::Value =
        serde_json::from_slice(&verify_out.stdout).expect("piped verify JSON must not truncate");
    assert_eq!(verify_doc["verified"], false);
    assert_eq!(verify_doc["binaries"].as_array().unwrap().len(), 40);
    assert_eq!(verify_doc["failures"].as_array().unwrap().len(), 40);
}

#[test]
fn release_build_verify_derive_skips_historical_literals_moved_to_cfg_test_or_deleted() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let script = repo_root.join("scripts/release_build_verify.cjs");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    git(&["init"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn active_fn() -> &'static str { \"active sentinel literal kept across commits\" }\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);

    fs::write(
        dir.join("src/lib.rs"),
        concat!(
            "pub fn active_fn() -> &'static str { \"active sentinel literal kept across commits\" }\n",
            "pub fn orphan_fn() -> &'static str { \"orphan literal later moved into cfg test\" }\n",
            "pub fn deleted_fn() -> &'static str { \"deleted production literal no longer present\" }\n",
        ),
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "add orphan and deleted"]);

    fs::write(
        dir.join("src/lib.rs"),
        concat!(
            "pub fn active_fn() -> &'static str { \"active sentinel literal kept across commits\" }\n",
            "pub fn live_fn() -> &'static str { \"live production literal added in head commit\" }\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    pub fn orphan_fn() -> &'static str { \"orphan literal later moved into cfg test\" }\n",
            "}\n",
        ),
    )
    .unwrap();
    git(&["add", "."]);
    git(&[
        "commit",
        "-m",
        "move orphan into cfg test and delete dead code",
    ]);
    let rev = git(&["rev-parse", "HEAD"]);

    let probe = std::process::Command::new("node")
        .args([
            "-e",
            "const { deriveRoleLiterals } = require(process.argv[1]);\
             const out = deriveRoleLiterals(process.argv[2], ['src'], process.argv[3], 5);\
             process.stdout.write(JSON.stringify(out.literals.map(x => x.literal)));",
            script.to_string_lossy().as_ref(),
            dir.to_string_lossy().as_ref(),
            &rev,
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "node probe failed: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let literals: Vec<String> = serde_json::from_slice(&probe.stdout).unwrap();
    assert!(
        literals.contains(&"live production literal added in head commit".to_owned()),
        "missing live head literal: {literals:?}"
    );
    assert!(
        literals.contains(&"active sentinel literal kept across commits".to_owned()),
        "missing active ancestor literal: {literals:?}"
    );
    assert!(
        !literals.contains(&"orphan literal later moved into cfg test".to_owned()),
        "cfg(test) literal leaked from ancestor commit: {literals:?}"
    );
    assert!(
        !literals.contains(&"deleted production literal no longer present".to_owned()),
        "deleted literal leaked from ancestor commit: {literals:?}"
    );
}

#[test]
fn ship_lock_serializes_callers_preserves_inode_and_skips_plan_only() {
    use std::sync::mpsc;
    use std::time::Duration;

    let fresh = tempfile::tempdir().unwrap();
    assert!(acquire_ship_lock_if_needed(fresh.path(), true, None)
        .unwrap()
        .is_none());
    assert!(
        !fresh.path().join(SHIP_LOCK_REL_PATH).exists(),
        "--plan must not create data/.ship.lock"
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let canonical_root = fs::canonicalize(root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let lock_path = root.join(SHIP_LOCK_REL_PATH);

    let head1 = "1".repeat(40);
    let mut guard1 = ShipLockGuard::acquire(root, Some(&head1)).unwrap();
    assert_eq!(guard1.path(), lock_path.as_path());
    let read_meta = |path: &Path| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    };
    let meta1 = read_meta(&lock_path);
    assert_eq!(meta1["pid"], u64::from(std::process::id()));
    assert!(meta1["startedAtUnix"].as_u64().unwrap_or(0) > 0);
    assert_eq!(meta1["head"], head1);
    assert_eq!(meta1["checkout"], canonical_root);

    // Updating head with a shorter string truncates trailing bytes cleanly.
    guard1.record_head("abc123").unwrap();
    let meta1_updated = read_meta(&lock_path);
    assert_eq!(meta1_updated["head"], "abc123");

    // Non-blocking probe sees the lock as contended while guard1 is held.
    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert!(
        matches!(super::file_lock::try_lock_exclusive(&probe), Ok(false)),
        "expected contention while ship lock is held"
    );
    drop(probe);

    #[cfg(unix)]
    let inode1 = {
        use std::os::unix::fs::MetadataExt as _;
        let m = fs::metadata(&lock_path).unwrap();
        (m.dev(), m.ino())
    };

    // `--plan` never blocks while the exclusive lock is held.
    assert!(acquire_ship_lock_if_needed(root, true, Some("ignored"))
        .unwrap()
        .is_none());
    assert_eq!(
        run_ship(&["--help".into()], root).unwrap(),
        ExitCode::SUCCESS
    );
    let plan_err = run_ship(&["--plan".into()], root).unwrap_err();
    assert!(
        plan_err.contains("git rev-parse HEAD failed"),
        "expected run_ship --plan to bypass lock and reach git_head, got: {plan_err}"
    );

    // Second acquirer blocks until guard1 is dropped, then refreshes holder metadata.
    let head2 = "2".repeat(40);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (acquired_tx, acquired_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let root_bg = root.to_path_buf();
    let head2_bg = head2.clone();
    let waiter = thread::spawn(move || {
        entered_tx.send(()).unwrap();
        let guard2 = ShipLockGuard::acquire(&root_bg, Some(&head2_bg)).unwrap();
        acquired_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        drop(guard2);
    });

    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        matches!(
            acquired_rx.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "second ShipLockGuard::acquire must block while first guard is held"
    );

    drop(guard1);
    acquired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let meta2 = read_meta(&lock_path);
    assert_eq!(meta2["head"], head2);
    assert_eq!(meta2["pid"], u64::from(std::process::id()));

    // Non-`--plan` run_ship acquires the lock BEFORE calling git_head.
    let (ship_entered_tx, ship_entered_rx) = mpsc::channel();
    let (ship_done_tx, ship_done_rx) = mpsc::channel();
    let root_ship = root.to_path_buf();
    let ship_waiter = thread::spawn(move || {
        ship_entered_tx.send(()).unwrap();
        let res = run_ship(&[], &root_ship);
        ship_done_tx.send(res).unwrap();
    });
    ship_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(
        matches!(
            ship_done_rx.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "mutating run_ship must block on data/.ship.lock before git_head"
    );

    release_tx.send(()).unwrap();
    waiter.join().unwrap();
    let ship_err = ship_done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap_err();
    assert!(
        ship_err.contains("git rev-parse HEAD failed"),
        "expected run_ship to reach git_head after lock release, got: {ship_err}"
    );
    ship_waiter.join().unwrap();

    // Lock file remains in place (never unlinked); 3rd sequential acquirer sees the same inode.
    assert!(
        lock_path.is_file(),
        "lock file must not be unlinked on drop"
    );
    let head3 = "3".repeat(40);
    let guard3 = acquire_ship_lock_if_needed(root, false, Some(&head3))
        .unwrap()
        .expect("non-plan acquire must return guard");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let m = fs::metadata(&lock_path).unwrap();
        assert_eq!(
            (m.dev(), m.ino()),
            inode1,
            "sequential acquirers must lock the same inode"
        );
    }
    let meta3 = read_meta(&lock_path);
    assert_eq!(meta3["head"], head3);
    drop(guard3);
}

fn write_file_atomically(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let tmp = path.with_extension("tmp-write");
    fs::write(&tmp, bytes).unwrap();
    fs::rename(&tmp, path).unwrap();
}

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn list_stray_vite_entries(root: &Path) -> Vec<String> {
    let static_dir = root.join("static");
    let Ok(entries) = fs::read_dir(&static_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(".vite-").then_some(name)
        })
        .collect()
}

fn sample_bundle_info(manifest_bytes: &[u8], entry: &str) -> serde_json::Value {
    json!({
        "manifestSha256": sha256_bytes(manifest_bytes),
        "treeSha256": "e".repeat(64),
        "files": 2,
        "entries": 1,
        "bytes": manifest_bytes.len() as u64 + 16,
        "entryChunk": entry,
    })
}

#[test]
fn frontend_snapshot_and_atomic_restore_preserve_bytes_handle_edge_cases_and_leave_no_temp_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    // Missing static/vite -> snapshot returns Ok(None) without creating prev-frontend.
    assert_eq!(snapshot_frontend_bundle(root, &scratch).unwrap(), None);
    assert!(!frontend_snapshot_path(&scratch).exists());

    // Populate nested static/vite tree and snapshot it.
    let vite_dir = root.join("static/vite");
    let orig_manifest = br#"{"main":{"file":"assets/app-v1.js"}}"#;
    let orig_js = b"console.log('v1');";
    let orig_nested = b"\x00\x01\xffbinary-font-v1";
    write_file_atomically(&vite_dir.join("manifest.json"), orig_manifest);
    write_file_atomically(&vite_dir.join("assets/app-v1.js"), orig_js);
    write_file_atomically(&vite_dir.join("assets/fonts/mono.woff2"), orig_nested);

    let snap = snapshot_frontend_bundle(root, &scratch)
        .unwrap()
        .expect("snapshot path when static/vite exists");
    assert_eq!(snap, frontend_snapshot_path(&scratch));

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let src_meta = fs::metadata(vite_dir.join("assets/app-v1.js")).unwrap();
        let snap_meta = fs::metadata(snap.join("assets/app-v1.js")).unwrap();
        assert_eq!(
            (src_meta.dev(), src_meta.ino()),
            (snap_meta.dev(), snap_meta.ino()),
            "same-filesystem snapshot must hardlink files"
        );
    }

    // Overwrite static/vite atomically (matching publishViteGeneration) + add extra v2 file.
    write_file_atomically(
        &vite_dir.join("manifest.json"),
        br#"{"main":{"file":"assets/app-v2.js"}}"#,
    );
    fs::remove_file(vite_dir.join("assets/app-v1.js")).unwrap();
    write_file_atomically(&vite_dir.join("assets/app-v2.js"), b"v2");
    fs::remove_dir_all(vite_dir.join("assets/fonts")).unwrap();

    // Atomic restore puts v1 back, drops v2-only files, and leaves zero stray static/.vite-* dirs.
    restore_frontend_snapshot(root, &snap).unwrap();
    assert_eq!(
        fs::read(vite_dir.join("manifest.json")).unwrap(),
        orig_manifest
    );
    assert_eq!(
        fs::read(vite_dir.join("assets/app-v1.js")).unwrap(),
        orig_js
    );
    assert_eq!(
        fs::read(vite_dir.join("assets/fonts/mono.woff2")).unwrap(),
        orig_nested
    );
    assert!(!vite_dir.join("assets/app-v2.js").exists());
    assert!(list_stray_vite_entries(root).is_empty());

    // Restore when both static/ parent and static/vite target are completely absent.
    fs::remove_dir_all(root.join("static")).unwrap();
    restore_frontend_snapshot(root, &snap).unwrap();
    assert_eq!(
        fs::read(vite_dir.join("manifest.json")).unwrap(),
        orig_manifest
    );
    assert!(list_stray_vite_entries(root).is_empty());

    // Restore empty snapshot directory replaces existing contents cleanly with zero stray dirs.
    let empty_snap = root.join("empty-snap");
    fs::create_dir_all(&empty_snap).unwrap();
    restore_frontend_snapshot(root, &empty_snap).unwrap();
    assert!(vite_dir.is_dir());
    assert_eq!(fs::read_dir(&vite_dir).unwrap().count(), 0);
    assert!(list_stray_vite_entries(root).is_empty());

    // Restore from v1 again for cross-device fallback and swap-rollback checks.
    restore_frontend_snapshot(root, &snap).unwrap();

    // Cross-device (EXDEV) fallback copies exact bytes with distinct inodes.
    let xdev_dst = root.join("xdev-copy");
    let mut link_calls = 0usize;
    copy_tree_hardlink_or_copy_with(&snap, &xdev_dst, |_, _| {
        link_calls += 1;
        Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
    })
    .unwrap();
    assert_eq!(
        link_calls, 1,
        "after CrossesDevices, remaining files should fall back directly to copy"
    );
    assert_eq!(
        fs::read(xdev_dst.join("assets/fonts/mono.woff2")).unwrap(),
        orig_nested
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let a = fs::metadata(snap.join("manifest.json")).unwrap();
        let b = fs::metadata(xdev_dst.join("manifest.json")).unwrap();
        assert_ne!((a.dev(), a.ino()), (b.dev(), b.ino()));
    }

    // Non-EXDEV hardlink error (PermissionDenied) fails closed without silent copy.
    let perm_dst = root.join("perm-copy");
    let perm_err = copy_tree_hardlink_or_copy_with(&snap, &perm_dst, |_, _| {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    })
    .unwrap_err();
    assert!(perm_err.contains("hardlink"), "{perm_err}");

    // Symlink inside source is refused cleanly and leaves zero stray static/.vite-* dirs.
    #[cfg(unix)]
    {
        let sym_snap = root.join("sym-snap");
        fs::create_dir_all(&sym_snap).unwrap();
        let outside = root.join("secret.txt");
        fs::write(&outside, b"nope").unwrap();
        std::os::unix::fs::symlink(&outside, sym_snap.join("leak.txt")).unwrap();
        let sym_err = restore_frontend_snapshot(root, &sym_snap).unwrap_err();
        assert!(sym_err.contains("symlink"), "{sym_err}");
        assert!(list_stray_vite_entries(root).is_empty());
        assert_eq!(
            fs::read(vite_dir.join("manifest.json")).unwrap(),
            orig_manifest
        );
    }

    // Swap failure on second rename (staging -> target) rolls back original target and drops staging.
    let v3_snap = root.join("v3-snap");
    write_file_atomically(&v3_snap.join("manifest.json"), b"v3");
    let mut rename_calls = 0usize;
    let swap_err = replace_dir_atomically_with_rename(&v3_snap, &vite_dir, |from, to| {
        rename_calls += 1;
        if rename_calls == 2 {
            return Err(std::io::Error::other("injected install rename failure"));
        }
        fs::rename(from, to)
    })
    .unwrap_err();
    assert!(
        swap_err.contains("injected install rename failure"),
        "{swap_err}"
    );
    assert_eq!(rename_calls, 3, "expected backup -> target rollback rename");
    assert_eq!(
        fs::read(vite_dir.join("manifest.json")).unwrap(),
        orig_manifest
    );
    assert!(list_stray_vite_entries(root).is_empty());
}

#[test]
fn staged_frontend_rejects_changed_graphs_without_exposing_them_or_reverting_another_build() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let scratch = root.join("scratch");
    fs::create_dir(&scratch).unwrap();
    let vite = root.join(FRONTEND_REL_PATH);
    let live = vite.join("manifest.json");
    let old = vite.join("assets/app.js");
    let manifest = br#"{"frontend/src/main.ts":{"file":"assets/app.js"}}"#;
    write_file_atomically(&live, manifest);
    write_file_atomically(&old, b"v1");
    let stage = FrontendCandidate::prepare(root, &scratch).unwrap();
    let candidate = stage.path().join("static/vite/assets/app.js");
    // An in-place write in a tool must not modify any inode in the live graph.
    fs::write(&candidate, b"v2").unwrap();
    assert_eq!(fs::read(&old).unwrap(), b"v1");
    let tools = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let measure: MeasureFrontendFn = Box::new(move |source, output| {
        // Catch even short-lived exposure followed by a successful restore.
        assert_eq!(
            fs::read(source.join("static/vite/assets/app.js")).unwrap(),
            b"v1"
        );
        measure_frontend_at(tools, output)
    });
    let info = measure(root, stage.path()).unwrap();
    fs::write(&candidate, b"tampered").unwrap();
    let refusal = stage
        .activate(root, &scratch, &info, &measure)
        .err()
        .unwrap();
    assert!(refusal.contains("frontend-bundle-mismatch"), "{refusal}");
    assert_eq!(fs::read(&old).unwrap(), b"v1");
    fs::write(&candidate, b"v2").unwrap();
    write_file_atomically(&live, b"another publisher");
    let drift = stage
        .activate(root, &scratch, &info, &measure)
        .err()
        .unwrap();
    assert!(drift.contains("live frontend changed"), "{drift}");
    assert_eq!(fs::read(&live).unwrap(), b"another publisher");
    assert!(!frontend_snapshot_path(&scratch).exists());
    drop(stage);
    assert!(fs::read_dir(&scratch).unwrap().next().is_none());
}

#[test]
fn failed_frontend_check_cannot_overwrite_a_later_publisher() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let scratch = root.join("scratch");
    fs::create_dir(&scratch).unwrap();
    let manifest = root.join("static/vite/manifest.json");
    write_file_atomically(&manifest, b"previous");
    let stage = FrontendCandidate::prepare(root, &scratch).unwrap();
    write_file_atomically(&stage.path().join("static/vite/manifest.json"), b"ours");
    let measure: MeasureFrontendFn = Box::new(|_, _| Ok(json!({})));
    let guard = stage
        .activate(root, &scratch, &json!({}), &measure)
        .unwrap();
    assert_eq!(fs::read(&manifest).unwrap(), b"ours");
    write_file_atomically(&manifest, b"newer");
    drop(guard);
    assert_eq!(fs::read(&manifest).unwrap(), b"newer");
}

#[test]
fn failed_first_frontend_activation_restores_absence_and_success_keeps_the_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let scratch = root.join("scratch");
    fs::create_dir(&scratch).unwrap();
    let live = root.join("static/vite");
    let manifest = br#"{"main":{"file":"assets/app.js"}}"#;
    let measure: MeasureFrontendFn = Box::new(move |_, output| {
        assert!(output.join("static/vite/manifest.json").is_file());
        Ok(sample_bundle_info(manifest, "assets/app.js"))
    });
    for accept in [false, true] {
        let stage = FrontendCandidate::prepare(root, &scratch).unwrap();
        write_file_atomically(&stage.path().join("static/vite/manifest.json"), manifest);
        write_file_atomically(&stage.path().join("static/vite/assets/app.js"), b"v2");
        let info = measure(root, stage.path()).unwrap();
        assert!(!live.exists());
        let mut guard = stage.activate(root, &scratch, &info, &measure).unwrap();
        assert_eq!(fs::read(live.join("assets/app.js")).unwrap(), b"v2");
        if accept {
            guard.commit_and_cleanup();
        }
        drop(guard);
        assert_eq!(live.exists(), accept);
    }
}

#[cfg(unix)]
#[test]
fn publish_archives_release_frontend_and_restores_on_mid_build_failure_and_head_drift() {
    let head1 = "1".repeat(40);
    let head2 = "2".repeat(40);
    let v1_manifest = br#"{"main":{"file":"assets/v1.js"}}"#;
    let v2_manifest = br#"{"main":{"file":"assets/v2.js"}}"#;

    let make_plan = |frontend: bool, server: bool| ShipPlan {
        mode: ShipMode::Incremental,
        build: BuildSelection {
            frontend,
            server,
            engine: false,
            sql_authority: false,
            tofu_db: false,
            manager: false,
        },
        changed_files: Vec::new(),
        reasons: vec!["test".into()],
        activate_manager: false,
    };

    // Observe the serving path while Cargo is still running. Restoring it
    // after the failure cannot undo a response already seen by a browser.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scratch = root.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let vite = root.join("static/vite");
        write_file_atomically(&vite.join("manifest.json"), v1_manifest);
        write_file_atomically(&vite.join("assets/v1.js"), b"v1");

        let plan = make_plan(true, true);
        let noop_script = root.join("noop.sh");
        write_executable_script(&noop_script, "#!/bin/sh\nexit 0\n");
        let (built, finished) = std::sync::mpsc::channel();
        let hooks = PublishHooks {
            build_frontend: Box::new(move |_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2");
                built.send(()).unwrap();
                Ok(5)
            }),
            build_rust: Box::new(move |r, _, _| {
                finished.recv().unwrap();
                assert_eq!(
                    fs::read(r.join("static/vite/manifest.json")).unwrap(),
                    v1_manifest
                );
                assert!(!r.join("static/vite/assets/v2.js").exists());
                Err("cargo build failed: synthetic error".into())
            }),
            ..PublishHooks::default()
        };
        let err = match build_and_activate_release_with(
            root,
            &plan,
            &head1,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            &scratch,
            &noop_script,
            &noop_script,
            &noop_script,
            &noop_script,
            true,
            hooks,
        ) {
            Ok(_) => panic!("expected cargo build failure"),
            Err(e) => e,
        };
        assert!(err.contains("synthetic error"), "{err}");
        assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
        assert!(!vite.join("assets/v2.js").exists());
        assert!(
            !frontend_snapshot_path(&scratch).exists(),
            "snapshot must be removed after restore"
        );
        assert!(list_stray_vite_entries(root).is_empty());
    }

    // 2. HEAD drift after frontend build succeeds -> static/vite restored & snapshot removed.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scratch = root.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let vite = root.join("static/vite");
        write_file_atomically(&vite.join("manifest.json"), v1_manifest);

        let plan = make_plan(true, false);
        let noop_script = root.join("noop.sh");
        write_executable_script(&noop_script, "#!/bin/sh\nexit 0\n");
        let head_moved = head2.clone();
        let hooks = PublishHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                Ok(4)
            }),
            read_head: Box::new(move |_| Ok(head_moved)),
            ..PublishHooks::default()
        };
        let err = match build_and_activate_release_with(
            root,
            &plan,
            &head1,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            &scratch,
            &noop_script,
            &noop_script,
            &noop_script,
            &noop_script,
            true,
            hooks,
        ) {
            Ok(_) => panic!("expected HEAD drift failure"),
            Err(e) => e,
        };
        assert!(err.contains("HEAD moved during build"), "{err}");
        assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
        assert!(
            !frontend_snapshot_path(&scratch).exists(),
            "HEAD drift must remove scratch/prev-frontend after restoring"
        );
    }

    // 3. Successful publish archives hardlinked copy into data/releases/<sha>/frontend,
    //    keeps scratch/prev-frontend for downstream rollback fallback, and verify_release_bytes
    //    failure restores static/vite.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scratch = root.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let vite = root.join("static/vite");
        write_file_atomically(&vite.join("manifest.json"), v1_manifest);
        write_file_atomically(&vite.join("assets/v1.js"), b"v1");

        let slot_sha = "c".repeat(64);
        let prev_slot = root.join("data/releases").join(&slot_sha);
        fs::create_dir_all(&prev_slot).unwrap();
        fs::write(prev_slot.join("tofu-server"), b"server-bytes").unwrap();
        fs::write(prev_slot.join("tofu-engine"), b"server-bytes").unwrap();
        fs::write(prev_slot.join("tofu-sql-authority"), b"sql-bytes").unwrap();
        std::os::unix::fs::symlink(&prev_slot, root.join("data/releases/current")).unwrap();

        let noop_script = root.join("noop.sh");
        write_executable_script(&noop_script, "#!/bin/sh\nexit 0\n");

        // 3a. verify_release_bytes fails -> restores v1.
        let plan = make_plan(true, false);
        let head_same = head1.clone();
        let verify_fail_hooks = PublishHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                Ok(3)
            }),
            read_head: Box::new(move |_| Ok(head_same)),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            verify_bytes: Box::new(move |r, _, _, _, _| {
                assert_eq!(
                    fs::read(r.join("static/vite/manifest.json")).unwrap(),
                    v1_manifest
                );
                Err("build-literals-unverified: test".into())
            }),
            ..PublishHooks::default()
        };
        let err = match build_and_activate_release_with(
            root,
            &plan,
            &head1,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            &scratch,
            &noop_script,
            &noop_script,
            &noop_script,
            &noop_script,
            true,
            verify_fail_hooks,
        ) {
            Ok(_) => panic!("expected verify_release_bytes failure"),
            Err(e) => e,
        };
        assert!(err.contains("build-literals-unverified"), "{err}");
        assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
        assert!(!frontend_snapshot_path(&scratch).exists());

        // 3b. Release script fails -> restores v1.
        let fail_script = root.join("fail.sh");
        write_executable_script(&fail_script, "#!/bin/sh\necho release boom >&2\nexit 9\n");
        let head_same = head1.clone();
        let release_fail_hooks = PublishHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                Ok(3)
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
            ..PublishHooks::default()
        };
        let err = match build_and_activate_release_with(
            root,
            &plan,
            &head1,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            &scratch,
            &noop_script,
            &fail_script,
            &noop_script,
            &noop_script,
            true,
            release_fail_hooks,
        ) {
            Ok(_) => panic!("expected release script failure"),
            Err(e) => e,
        };
        assert!(err.contains("release boom"), "{err}");
        assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
        assert!(!frontend_snapshot_path(&scratch).exists());

        // 3c. Restart script fails after release slot flip -> restores v1.
        let head_same = head1.clone();
        let restart_fail_hooks = PublishHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                Ok(3)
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
            ..PublishHooks::default()
        };
        let err = match build_and_activate_release_with(
            root,
            &plan,
            &head1,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            &scratch,
            &noop_script,
            &noop_script,
            &fail_script,
            &noop_script,
            true,
            restart_fail_hooks,
        ) {
            Ok(_) => panic!("expected restart script failure"),
            Err(e) => e,
        };
        assert!(err.contains("release boom"), "{err}");
        assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
        assert!(!frontend_snapshot_path(&scratch).exists());

        // 3d. Full publish into a new slot archives hardlinked frontend under data/releases/<new>/frontend.
        let new_slot = root.join("data/releases").join("d".repeat(64));
        fs::create_dir_all(&new_slot).unwrap();
        let release_flip_script = root.join("release_flip.sh");
        write_executable_script(
            &release_flip_script,
            &format!(
                "#!/bin/sh\nln -sfn '{}' '{}'\n",
                new_slot.display(),
                root.join("data/releases/current").display()
            ),
        );
        let head_same = head1.clone();
        let ok_hooks = PublishHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2-payload");
                Ok(7)
            }),
            read_head: Box::new(move |_| Ok(head_same)),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            verify_bytes: Box::new(|_, _, _, _, _| {
                Ok(ByteBindingProof {
                    verified: true,
                    literals_checked: 2,
                    verification_scope: "own".into(),
                })
            }),
            poll_digest: Box::new(|_, _, _| Ok((5050, "boot-new".into()))),
            ..PublishHooks::default()
        };
        let dead_endpoint = DeadLoopbackEndpoint::spawn();
        let closed_url = dead_endpoint.url();
        let activated = build_and_activate_release_with(
            root,
            &plan,
            &head1,
            &closed_url,
            &closed_url,
            &scratch,
            &noop_script,
            &release_flip_script,
            &noop_script,
            &noop_script,
            true,
            ok_hooks,
        )
        .unwrap();
        drop(dead_endpoint);
        assert_eq!(activated.release_dir, fs::canonicalize(&new_slot).unwrap());
        assert_eq!(activated.live_pid, 5050);
        assert_eq!(activated.live_boot_id, "boot-new");
        let archived = new_slot.join("frontend");
        assert_eq!(
            fs::read(archived.join("manifest.json")).unwrap(),
            v2_manifest
        );
        assert_eq!(
            fs::read(archived.join("assets/v2.js")).unwrap(),
            b"v2-payload"
        );
        {
            use std::os::unix::fs::MetadataExt as _;
            let live_m = fs::metadata(vite.join("assets/v2.js")).unwrap();
            let arch_m = fs::metadata(archived.join("assets/v2.js")).unwrap();
            assert_eq!(
                (live_m.dev(), live_m.ino()),
                (arch_m.dev(), arch_m.ino()),
                "archived slot frontend must share inode via hardlink"
            );
        }
        assert!(
            frontend_snapshot_path(&scratch).is_dir(),
            "scratch/prev-frontend stays on disk for downstream post-restart rollback fallback"
        );

        // 3e. prune_old_releases removes older slots including their nested frontend/ dir
        //     without disturbing the current slot or live hardlinked static/vite files.
        let mut extra_slots = Vec::new();
        for ch in ['0', '1', '2', '3'] {
            let old_slot = root.join("data/releases").join(ch.to_string().repeat(64));
            fs::create_dir_all(&old_slot).unwrap();
            archive_release_frontend(root, &old_slot).unwrap();
            extra_slots.push(old_slot);
        }
        prune_old_releases(root);
        let pruned_count = extra_slots.iter().filter(|d| !d.exists()).count();
        assert!(
            pruned_count >= 1,
            "expected at least one old slot with frontend/ to be pruned"
        );
        assert!(archived.join("assets/v2.js").is_file());
        assert_eq!(fs::read(vite.join("assets/v2.js")).unwrap(), b"v2-payload");
    }
}

#[cfg(unix)]
#[test]
fn frontend_only_restores_static_vite_on_mismatch_or_smoke_failure_and_updates_slot_on_success() {
    let v1_manifest = br#"{"main":{"file":"assets/v1.js"}}"#;
    let v2_manifest = br#"{"main":{"file":"assets/v2.js"}}"#;
    let v2_sha = sha256_bytes(v2_manifest);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let vite = root.join("static/vite");
    write_file_atomically(&vite.join("manifest.json"), v1_manifest);
    write_file_atomically(&vite.join("assets/v1.js"), b"v1");

    let slot = root.join("data/releases").join("a".repeat(64));
    fs::create_dir_all(&slot).unwrap();
    fs::write(slot.join("deploy-receipt.json"), "{}").unwrap();
    std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();
    let receipt_script = root.join("receipt.sh");
    write_executable_script(&receipt_script, "#!/bin/sh\nexit 0\n");

    // 1. Live manifest mismatch restores v1 and removes scratch/prev-frontend.
    let mismatch_err = run_frontend_only_refresh(
        root,
        true,
        "http://127.0.0.1:1",
        &scratch,
        &receipt_script,
        true,
        FrontendRefreshHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2");
                Ok(2)
            }),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            measure_live_manifest: Box::new(|_| Ok(sha256_bytes(b"stale-live"))),
            run_smoke: Box::new(|_, _, _, _| unreachable!("smoke must not run on mismatch")),
        },
    )
    .unwrap_err();
    assert!(
        mismatch_err.contains("frontend-bundle-mismatch"),
        "{mismatch_err}"
    );
    assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
    assert!(!vite.join("assets/v2.js").exists());
    assert!(!frontend_snapshot_path(&scratch).exists());

    // 2. Smoke failure restores v1 and removes scratch/prev-frontend.
    let v2_sha_for_smoke = v2_sha.clone();
    let smoke_err = run_frontend_only_refresh(
        root,
        true,
        "http://127.0.0.1:1",
        &scratch,
        &receipt_script,
        true,
        FrontendRefreshHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2");
                Ok(2)
            }),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            measure_live_manifest: Box::new(move |_| Ok(v2_sha_for_smoke)),
            run_smoke: Box::new(|_, _, _, _| (false, 1, 10, "smoke boom".into())),
        },
    )
    .unwrap_err();
    assert!(smoke_err.contains("smoke_server.sh failed"), "{smoke_err}");
    assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
    assert!(!vite.join("assets/v2.js").exists());
    assert!(!frontend_snapshot_path(&scratch).exists());

    // 3. Receipt attestation failure restores v1.
    let fail_receipt = root.join("receipt_fail.sh");
    write_executable_script(&fail_receipt, "#!/bin/sh\necho receipt err >&2\nexit 1\n");
    let v2_sha_for_receipt = v2_sha.clone();
    let receipt_err = run_frontend_only_refresh(
        root,
        true,
        "http://127.0.0.1:1",
        &scratch,
        &fail_receipt,
        true,
        FrontendRefreshHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                Ok(2)
            }),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            measure_live_manifest: Box::new(move |_| Ok(v2_sha_for_receipt)),
            run_smoke: Box::new(|_, _, _, _| (true, 0, 5, String::new())),
        },
    )
    .unwrap_err();
    assert!(receipt_err.contains("receipt err"), "{receipt_err}");
    assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v1_manifest);
    assert!(!frontend_snapshot_path(&scratch).exists());

    // 4. Success keeps v2, archives into current slot's frontend/, and removes scratch/prev-frontend.
    let v2_sha_ok = v2_sha.clone();
    let outcome = run_frontend_only_refresh(
        root,
        true,
        "http://127.0.0.1:1",
        &scratch,
        &receipt_script,
        true,
        FrontendRefreshHooks {
            build_frontend: Box::new(|_, r, _| {
                write_file_atomically(
                    &r.join("static/vite/manifest.json"),
                    br#"{"main":{"file":"assets/v2.js"}}"#,
                );
                write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2");
                Ok(9)
            }),
            measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
            measure_live_manifest: Box::new(move |_| Ok(v2_sha_ok)),
            run_smoke: Box::new(|_, _, _, _| (true, 0, 5, String::new())),
        },
    )
    .unwrap();
    assert_eq!(outcome.fe_build_ms, 9);
    assert_eq!(outcome.manifest_sha, v2_sha);
    assert_eq!(
        outcome.receipt_path,
        Some(fs::canonicalize(&slot).unwrap().join("deploy-receipt.json"))
    );
    assert_eq!(fs::read(vite.join("manifest.json")).unwrap(), v2_manifest);
    assert_eq!(
        fs::read(slot.join("frontend/manifest.json")).unwrap(),
        v2_manifest
    );
    assert!(!frontend_snapshot_path(&scratch).exists());
}

#[cfg(unix)]
#[test]
fn rollback_verifies_every_step_restores_frontend_and_reports_restored_live_fields() {
    let prev_manifest = br#"{"main":{"file":"assets/prev.js"}}"#;
    let prev_manifest_sha = sha256_bytes(prev_manifest);
    let scratch_manifest = br#"{"main":{"file":"assets/scratch.js"}}"#;
    let scratch_manifest_sha = sha256_bytes(scratch_manifest);
    let new_manifest = br#"{"main":{"file":"assets/new.js"}}"#;
    let new_manifest_sha = sha256_bytes(new_manifest);
    let failed_server_sha = "f".repeat(64);

    let setup =
        |with_prev_frontend: bool, with_scratch_frontend: bool, receipt_body: Option<String>| {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let scratch = root.join("scratch");
            fs::create_dir_all(&scratch).unwrap();
            let prev = root.join("data/releases").join("1".repeat(64));
            let new_slot = root.join("data/releases").join("2".repeat(64));
            fs::create_dir_all(&prev).unwrap();
            fs::create_dir_all(&new_slot).unwrap();
            fs::write(prev.join("tofu-server"), b"prev-server-bin").unwrap();
            fs::write(new_slot.join("tofu-server"), b"new-server-bin").unwrap();
            if let Some(body) = receipt_body {
                fs::write(prev.join("deploy-receipt.json"), body).unwrap();
            }
            if with_prev_frontend {
                write_file_atomically(&prev.join("frontend/manifest.json"), prev_manifest);
                write_file_atomically(&prev.join("frontend/assets/prev.js"), b"prev-js");
            }
            if with_scratch_frontend {
                let s = frontend_snapshot_path(&scratch);
                write_file_atomically(&s.join("manifest.json"), scratch_manifest);
            }
            write_file_atomically(&root.join("static/vite/manifest.json"), new_manifest);
            std::os::unix::fs::symlink(&new_slot, root.join("data/releases/current")).unwrap();
            let ok_restart = root.join("restart_ok.sh");
            write_executable_script(&ok_restart, "#!/bin/sh\nexit 0\n");
            let fail_restart = root.join("restart_fail.sh");
            write_executable_script(&fail_restart, "#!/bin/sh\necho restart boom >&2\nexit 3\n");
            let receipt_log = root.join("receipt.log");
            let receipt_script = root.join("receipt.sh");
            write_executable_script(
                &receipt_script,
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                    receipt_log.display()
                ),
            );
            let prev_sha = sha256_file(&prev.join("tofu-server")).unwrap();
            (
                tmp,
                prev,
                new_slot,
                scratch,
                ok_restart,
                fail_restart,
                receipt_script,
                receipt_log,
                prev_sha,
            )
        };

    // Receipt parser covers frontend.manifestSha256, build.frontend.manifestSha256,
    // liveFrontendManifestSha256, and build.artifacts[role=frontend].manifestSha256.
    {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("r.json");
        let upper = prev_manifest_sha.to_ascii_uppercase();
        fs::write(
            &p,
            json!({"frontend": {"manifestSha256": upper}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            read_receipt_frontend_manifest_sha(&p).as_deref(),
            Some(prev_manifest_sha.as_str())
        );
        fs::write(
            &p,
            json!({"build": {"frontend": {"manifestSha256": prev_manifest_sha}}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            read_receipt_frontend_manifest_sha(&p).as_deref(),
            Some(prev_manifest_sha.as_str())
        );
        fs::write(
            &p,
            json!({"liveFrontendManifestSha256": prev_manifest_sha}).to_string(),
        )
        .unwrap();
        assert_eq!(
            read_receipt_frontend_manifest_sha(&p).as_deref(),
            Some(prev_manifest_sha.as_str())
        );
        fs::write(
            &p,
            json!({"build": {"artifacts": [{"role": "frontend", "manifestSha256": prev_manifest_sha}]}})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_receipt_frontend_manifest_sha(&p).as_deref(),
            Some(prev_manifest_sha.as_str())
        );
    }

    // 1. Success: prefers prev/frontend over scratch/prev-frontend and emits restored live fields.
    {
        let receipt = json!({"frontend": {"manifestSha256": prev_manifest_sha}}).to_string();
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, receipt_log, prev_sha) =
            setup(true, true, Some(receipt));
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: true,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let expected_sha_check = prev_sha.clone();
        let root_buf = root.to_path_buf();
        let outcome = attempt_release_rollback_with(
            &ctx,
            move |_, expected, boot| {
                assert_eq!(expected, expected_sha_check);
                assert_eq!(boot, None);
                Ok((1234, "boot-restored".into()))
            },
            move |_| sha256_file(&root_buf.join("static/vite/manifest.json")),
        );
        assert_eq!(outcome.status, "rolled_back");
        assert_eq!(outcome.binary_sha, prev_sha);
        assert_eq!(outcome.manifest_sha, prev_manifest_sha);
        assert_eq!(outcome.pid, 1234);
        assert_eq!(outcome.boot_id, "boot-restored");
        assert_eq!(
            fs::read(root.join("static/vite/manifest.json")).unwrap(),
            prev_manifest
        );
        assert_eq!(
            fs::canonicalize(root.join("data/releases/current")).unwrap(),
            fs::canonicalize(&prev).unwrap()
        );
        assert!(list_stray_vite_entries(root).is_empty());
        let logged = fs::read_to_string(&receipt_log).unwrap();
        assert!(logged.contains("--state rolled-back"), "{logged}");

        let plan = compute_ship_plan(&sample_graph(), &[], &healthy_live(), false, false, false);
        let verdict = build_ship_verdict_json(
            false,
            outcome.status,
            &plan,
            &"a".repeat(40),
            "http://127.0.0.1:1",
            &outcome.binary_sha,
            "",
            &outcome.manifest_sha,
            outcome.pid,
            &outcome.boot_id,
            false,
            "smoke failed",
            &[],
            &[],
            0,
            0,
            10,
            None,
        );
        assert_eq!(verdict["status"], "rolled_back");
        assert_eq!(verdict["live"]["binarySha256"], prev_sha);
        assert_eq!(verdict["live"]["frontendManifestSha256"], prev_manifest_sha);
        assert_eq!(verdict["live"]["pid"], 1234);
        assert_eq!(verdict["live"]["bootId"], "boot-restored");
    }

    // 2. Pre-fix release fallback: when prev/frontend is absent, restores scratch/prev-frontend.
    {
        let receipt = json!({"frontend": {"manifestSha256": scratch_manifest_sha}}).to_string();
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, _, prev_sha) =
            setup(false, true, Some(receipt));
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: true,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let root_buf = root.to_path_buf();
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| Ok((2222, "boot-fallback".into())),
            move |_| sha256_file(&root_buf.join("static/vite/manifest.json")),
        );
        assert_eq!(outcome.status, "rolled_back");
        assert_eq!(outcome.binary_sha, prev_sha);
        assert_eq!(outcome.manifest_sha, scratch_manifest_sha);
        assert_eq!(
            fs::read(root.join("static/vite/manifest.json")).unwrap(),
            scratch_manifest
        );
    }

    // 2b. Stale slot archive fallback: when prev/frontend is stale relative to prev/deploy-receipt.json
    // (e.g. after an in-place frontend-only refresh), prefer scratch/prev-frontend when it matches the receipt.
    {
        let receipt = json!({"frontend": {"manifestSha256": scratch_manifest_sha}}).to_string();
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, _, prev_sha) =
            setup(true, true, Some(receipt));
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: true,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let root_buf = root.to_path_buf();
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| Ok((2223, "boot-stale-archive-fallback".into())),
            move |_| sha256_file(&root_buf.join("static/vite/manifest.json")),
        );
        assert_eq!(outcome.status, "rolled_back");
        assert_eq!(outcome.binary_sha, prev_sha);
        assert_eq!(outcome.manifest_sha, scratch_manifest_sha);
        assert_eq!(
            fs::read(root.join("static/vite/manifest.json")).unwrap(),
            scratch_manifest
        );
    }

    // 3. Failure: fs::rename of data/releases/current fails -> rollback_failed, tmp link cleaned.
    {
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, receipt_log, _) =
            setup(true, false, None);
        let root = tmp.path();
        let current = root.join("data/releases/current");
        fs::remove_file(&current).unwrap();
        fs::create_dir_all(&current).unwrap();
        fs::write(current.join("blocker"), b"dir-blocks-symlink-rename").unwrap();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: false,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| unreachable!("poll must not run after rename failure"),
            |_| unreachable!("manifest check must not run after rename failure"),
        );
        assert_eq!(outcome.status, "rollback_failed");
        assert!(!root
            .join("data/releases")
            .join(format!(".current.rollback.{}", std::process::id()))
            .exists());
        let logged = fs::read_to_string(&receipt_log).unwrap();
        assert!(logged.contains("--state unverified"), "{logged}");
    }

    // 4. Failure: restart script fails -> rollback_failed.
    {
        let (tmp, prev, new_slot, scratch, _, fail_restart, receipt_script, _, _) =
            setup(true, false, None);
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: false,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &fail_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| unreachable!("poll must not run after restart failure"),
            |_| unreachable!("manifest check must not run after restart failure"),
        );
        assert_eq!(outcome.status, "rollback_failed");
        assert!(
            outcome.detail.contains("restart boom"),
            "{}",
            outcome.detail
        );
    }

    // 5. Failure: poll_live_digest fails -> rollback_failed.
    {
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, _, _) =
            setup(true, false, None);
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: false,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| Err("digest poll timeout".into()),
            |_| unreachable!("manifest check must not run after digest poll failure"),
        );
        assert_eq!(outcome.status, "rollback_failed");
        assert!(
            outcome.detail.contains("digest poll timeout"),
            "{}",
            outcome.detail
        );
    }

    // 6. Failure: live manifest does not match prev/deploy-receipt.json -> rollback_failed.
    {
        let receipt = json!({"frontend": {"manifestSha256": prev_manifest_sha}}).to_string();
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, _, prev_sha) =
            setup(true, false, Some(receipt));
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: false,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| Ok((3333, "boot-mismatch".into())),
            |_| Ok(new_manifest_sha.clone()),
        );
        assert_eq!(outcome.status, "rollback_failed");
        assert_eq!(outcome.binary_sha, prev_sha);
        assert_eq!(outcome.pid, 3333);
        assert_eq!(outcome.boot_id, "boot-mismatch");
        assert_eq!(outcome.manifest_sha, new_manifest_sha);
        assert!(
            outcome.detail.contains("rollback live frontend manifest"),
            "{}",
            outcome.detail
        );
    }

    // 7. Failure: live manifest measurement error -> rollback_failed with empty manifest_sha.
    {
        let receipt =
            json!({"build": {"frontend": {"manifestSha256": prev_manifest_sha}}}).to_string();
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, _, prev_sha) =
            setup(true, false, Some(receipt));
        let root = tmp.path();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: false,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| Ok((4444, "boot-unmeasured".into())),
            |_| Err("manifest fetch 503".into()),
        );
        assert_eq!(outcome.status, "rollback_failed");
        assert_eq!(outcome.binary_sha, prev_sha);
        assert_eq!(outcome.manifest_sha, "");
        assert!(
            outcome.detail.contains("manifest fetch 503"),
            "{}",
            outcome.detail
        );
    }

    // 8. Failure: symlinked prev/frontend is refused instead of falling back to scratch.
    {
        let receipt = json!({"frontend": {"manifestSha256": scratch_manifest_sha}}).to_string();
        let (tmp, prev, new_slot, scratch, ok_restart, _, receipt_script, _, _) =
            setup(false, true, Some(receipt));
        let root = tmp.path();
        std::os::unix::fs::symlink(root.join("nonexistent"), prev.join("frontend")).unwrap();
        let new_slot_s = new_slot.to_string_lossy().into_owned();
        let ctx = RollbackContext {
            root,
            release_dir: &new_slot,
            release_dir_s: &new_slot_s,
            prev_slot: Some(&prev),
            no_rollback: false,
            frontend_rebuilt: true,
            server_url: "http://127.0.0.1:1",
            supervisor_url: "http://127.0.0.1:2",
            scratch: &scratch,
            receipt_script: &receipt_script,
            restart_script: &ok_restart,
            json_output: true,
            failed_server_sha: &failed_server_sha,
            failed_manifest_sha: &new_manifest_sha,
            failed_pid: 9999,
            failed_boot_id: "boot-failed",
        };
        let outcome = attempt_release_rollback_with(
            &ctx,
            |_, _, _| unreachable!("restart/poll must not run after symlink refusal"),
            |_| unreachable!("manifest check must not run after symlink refusal"),
        );
        assert_eq!(outcome.status, "rollback_failed");
        assert!(outcome.detail.contains("symlink"), "{}", outcome.detail);
    }
}

#[test]
fn git_changed_files_since_ignores_transient_vite_restore_and_old_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .arg("-C")
            .arg(root)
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

    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);

    let tracked = [
        "static/vite/manifest.json",
        "static/.vite-build-123/index.html",
        "static/.vite-restore-123/index.html",
        "static/.vite-restore-123/assets/app.js",
        "static/.vite-old-123/index.html",
        "static/.vite-old-123/assets/app.js",
        "static/.vite-other-123/keep.txt",
        "frontend/src/main.ts",
    ];
    for rel in tracked {
        write_file_atomically(&root.join(rel), b"v1");
    }
    run_git(&["add", "-A"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"]);
    let head = git_head(root).unwrap();

    // Dirty every tracked file (since git_changed_files_since passes
    // --untracked-files=no, tracked entries exercise the :(exclude) pathspecs).
    for rel in tracked {
        write_file_atomically(&root.join(rel), b"v2");
    }
    write_file_atomically(&root.join("static/.vite-restore-123/staged.js"), b"s");
    write_file_atomically(&root.join("static/.vite-old-123/staged.js"), b"s");
    run_git(&[
        "add",
        "-f",
        "static/.vite-restore-123/staged.js",
        "static/.vite-old-123/staged.js",
    ]);
    write_file_atomically(&root.join("static/.vite-restore-999/untracked.js"), b"u");
    write_file_atomically(&root.join("static/.vite-old-999/untracked.js"), b"u");

    let expected = vec![
        "frontend/src/main.ts".to_owned(),
        "static/.vite-other-123/keep.txt".to_owned(),
    ];
    assert_eq!(
        git_changed_files_since(root, Some(&head)).unwrap(),
        expected
    );
    assert_eq!(git_changed_files_since(root, None).unwrap(), expected);

    // Confirm the repository .gitignore ignores both transient sibling globs.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    for rel in [
        "static/.vite-restore-123/",
        "static/.vite-restore-123/index.html",
        "static/.vite-old-123/",
        "static/.vite-old-123/index.html",
    ] {
        let out = std::process::Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .arg("-C")
            .arg(repo_root)
            .args(["check-ignore", "-q", "--no-index", rel])
            .output()
            .unwrap();
        assert!(out.status.success(), ".gitignore must ignore {rel}");
    }
}

#[test]
fn inspect_live_extracts_server_pid_and_boot_id_and_ignores_invalid_values() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dead_sup = DeadLoopbackEndpoint::spawn();
    let sup_url = dead_sup.url();

    let cases = [
        (
            "200 OK",
            json!({"ok": true, "pid": 9001, "bootId": "boot-abc-123"}).to_string(),
            Some(9001),
            Some("boot-abc-123"),
        ),
        ("200 OK", json!({"ok": true}).to_string(), None, None),
        (
            "200 OK",
            json!({"ok": true, "pid": "not-a-pid", "bootId": 12345}).to_string(),
            None,
            None,
        ),
        (
            "200 OK",
            json!({"ok": true, "pid": u64::from(u32::MAX) + 1, "bootId": ""}).to_string(),
            None,
            None,
        ),
        (
            "200 OK",
            json!({"ok": true, "pid": -7, "bootId": null}).to_string(),
            None,
            None,
        ),
        (
            "503 Service Unavailable",
            json!({"ok": false, "pid": 77, "bootId": "boot-ignored"}).to_string(),
            None,
            None,
        ),
    ];
    let responses = cases
        .iter()
        .map(|(status, body, _, _)| (*status, body.clone()))
        .collect();
    let (srv_url, srv_handle) = spawn_loopback_http(responses);
    for (idx, (_, _, expected_pid, expected_boot_id)) in cases.iter().enumerate() {
        let snap = inspect_live(root, &srv_url, &sup_url);
        assert_eq!(snap.server_pid, *expected_pid, "case {idx}");
        assert_eq!(
            snap.live_boot_id.as_deref(),
            *expected_boot_id,
            "case {idx}"
        );
    }
    assert_eq!(srv_handle.join().unwrap().len(), cases.len());
}

#[cfg(unix)]
#[test]
fn in_place_ship_verdicts_carry_live_identity_and_frontend_only_reverify_contract() {
    let graph = sample_graph();
    let rev = "a".repeat(40);
    let slot_sha = "1".repeat(64);
    let v1_manifest = br#"{"main":{"file":"assets/v1.js"}}"#;
    let v2_manifest = br#"{"main":{"file":"assets/v2.js"}}"#;
    let v1_sha = sha256_bytes(v1_manifest);
    let v2_sha = sha256_bytes(v2_manifest);

    let make_workspace = |with_receipt: bool, receipt_state: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scratch = root.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let vite = root.join("static/vite");
        write_file_atomically(&vite.join("manifest.json"), v1_manifest);
        write_file_atomically(&vite.join("assets/v1.js"), b"v1");
        let slot = root.join("data/releases").join(&slot_sha);
        fs::create_dir_all(&slot).unwrap();
        if with_receipt {
            fs::write(
                slot.join("deploy-receipt.json"),
                json!({
                    "state": receipt_state,
                    "smoke": { "ran": receipt_state == "verified", "ok": receipt_state == "verified" },
                    "frontend": { "manifestSha256": v1_sha }
                })
                .to_string(),
            )
            .unwrap();
        }
        std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();
        let log_path = root.join("receipt.log");
        let script_path = root.join("deploy_receipt.sh");
        (
            tmp,
            scratch,
            fs::canonicalize(&slot).unwrap(),
            log_path,
            script_path,
        )
    };

    let write_stub_receipt = |script_path: &Path, log_path: &Path, reverify_succeeds: bool| {
        let reverify_body = if reverify_succeeds {
            r#"
    printf '{"state":"verified","smoke":{"ran":true,"ok":true}}\n' > "$release_dir/deploy-receipt.json"
    exit 0
"#
        } else {
            r#"
    echo "reverify refused at gate 'server-identity': live mismatch" >&2
    exit 6
"#
        };
        write_executable_script(
            script_path,
            &format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> '{log}'
cmd="$1"
shift
release_dir=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --release-dir) release_dir="$2"; shift 2 ;;
        *) shift ;;
    esac
done
case "$cmd" in
    frontend)
        printf '{{"state":"restarting","frontend":{{"manifestSha256":"%s"}}}}\n' "{v2_sha}" > "$release_dir/deploy-receipt.json"
        exit 0
        ;;
    reverify){reverify_body}        ;;
    *) exit 2 ;;
esac
"#,
                log = log_path.display(),
                v2_sha = v2_sha,
                reverify_body = reverify_body,
            ),
        );
    };

    let fe_hooks = |manifest_sha: String| FrontendRefreshHooks {
        build_frontend: Box::new(|_, r, _| {
            write_file_atomically(
                &r.join("static/vite/manifest.json"),
                br#"{"main":{"file":"assets/v2.js"}}"#,
            );
            write_file_atomically(&r.join("static/vite/assets/v2.js"), b"v2");
            Ok(4)
        }),
        measure_frontend: Box::new(|_, _| Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))),
        measure_live_manifest: Box::new(move |_| Ok(manifest_sha)),
        run_smoke: Box::new(|_, _, _, _| (true, 0, 2, String::new())),
    };

    // 1. NoOp with receipt and live manifest carries pid, bootId, receiptPath, and manifest_sha.
    {
        let (tmp, scratch, slot, _log, script) = make_workspace(true, "verified");
        let (srv_url, srv_handle) = spawn_loopback_http(vec![(
            "200 OK",
            String::from_utf8_lossy(v1_manifest).into(),
        )]);
        let mut live = healthy_live();
        live.server_pid = Some(4321);
        live.live_boot_id = Some("boot-noop-1".into());
        let plan = compute_ship_plan(&graph, &[], &live, false, false, false);
        assert_eq!(plan.mode, ShipMode::NoOp);
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
                revision: &rev,
                server_url: &srv_url,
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
        .unwrap()
        .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.verdict["status"], "verified");
        assert_eq!(outcome.verdict["live"]["pid"], 4321);
        assert_eq!(outcome.verdict["live"]["bootId"], "boot-noop-1");
        assert_eq!(outcome.verdict["live"]["frontendManifestSha256"], v1_sha);
        assert_eq!(
            outcome.verdict["receiptPath"],
            slot.join("deploy-receipt.json").to_string_lossy().as_ref()
        );
        assert_eq!(
            srv_handle.join().unwrap(),
            vec!["/static/vite/manifest.json"]
        );
    }

    // 2. NoOp without receipt, pid, bootId, or live manifest defaults cleanly.
    {
        let (tmp, scratch, _slot, _log, script) = make_workspace(false, "verified");
        let mut live = healthy_live();
        live.server_pid = None;
        live.live_boot_id = None;
        let plan = compute_ship_plan(&graph, &[], &live, false, false, false);
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
                revision: &rev,
                server_url: "http://127.0.0.1:1",
                supervisor_url: "http://127.0.0.1:15001",
                port: 1,
                scratch: &scratch,
                receipt_script: &script,
                probes: &[],
                verify_cmds: &[],
                json_output: true,
                total_started: Instant::now(),
            },
            FrontendRefreshHooks {
                measure_live_manifest: Box::new(|_| Err("unavailable".into())),
                ..FrontendRefreshHooks::default()
            },
        )
        .unwrap()
        .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.verdict["live"]["pid"], 0);
        assert_eq!(outcome.verdict["live"]["bootId"], "");
        assert_eq!(outcome.verdict["live"]["frontendManifestSha256"], "");
        assert_eq!(outcome.verdict["receiptPath"], serde_json::Value::Null);
    }

    // 3. FrontendOnly on unverified slot invokes `frontend` then `reverify` and fills verdict.
    {
        let (tmp, scratch, slot, log, script) = make_workspace(true, "restarting");
        write_stub_receipt(&script, &log, true);
        let mut live = healthy_live();
        live.server_pid = Some(5151);
        live.live_boot_id = Some("boot-fe-unverified".into());
        live.release_slot_verified = false;
        let plan = compute_ship_plan(
            &graph,
            &["frontend/src/app.ts".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(plan.mode, ShipMode::FrontendOnly);
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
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
            fe_hooks(v2_sha.clone()),
        )
        .unwrap()
        .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.verdict["status"], "verified");
        assert_eq!(outcome.verdict["live"]["pid"], 5151);
        assert_eq!(outcome.verdict["live"]["bootId"], "boot-fe-unverified");
        assert_eq!(outcome.verdict["live"]["frontendManifestSha256"], v2_sha);
        assert_eq!(
            outcome.verdict["receiptPath"],
            slot.join("deploy-receipt.json").to_string_lossy().as_ref()
        );
        let calls: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(calls.len(), 2, "expected frontend then reverify: {calls:?}");
        assert!(calls[0].starts_with("frontend "), "{calls:?}");
        assert_eq!(
            calls[1],
            format!(
                "reverify --release-dir {} --server http://127.0.0.1:15000 --supervisor http://127.0.0.1:15001",
                slot.display()
            )
        );
    }

    // 4. FrontendOnly on already-verified slot does NOT invoke `reverify`.
    {
        let (tmp, scratch, slot, log, script) = make_workspace(true, "verified");
        write_stub_receipt(&script, &log, true);
        let mut live = healthy_live();
        live.server_pid = Some(5252);
        live.live_boot_id = Some("boot-fe-verified".into());
        live.release_slot_verified = true;
        let plan = compute_ship_plan(
            &graph,
            &["frontend/src/app.ts".into()],
            &live,
            false,
            false,
            false,
        );
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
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
            fe_hooks(v2_sha.clone()),
        )
        .unwrap()
        .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.verdict["live"]["pid"], 5252);
        assert_eq!(outcome.verdict["live"]["bootId"], "boot-fe-verified");
        assert_eq!(
            outcome.verdict["receiptPath"],
            slot.join("deploy-receipt.json").to_string_lossy().as_ref()
        );
        let calls: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "reverify must not run when verified: {calls:?}"
        );
        assert!(calls[0].starts_with("frontend "), "{calls:?}");
    }

    // 5. FrontendOnly without a receipt skips `frontend`/`reverify` and emits null receiptPath.
    {
        let (tmp, scratch, _slot, log, script) = make_workspace(false, "restarting");
        write_stub_receipt(&script, &log, true);
        let mut live = healthy_live();
        live.server_pid = Some(5353);
        live.live_boot_id = Some("boot-fe-noreceipt".into());
        live.release_slot_verified = false;
        let plan = compute_ship_plan(
            &graph,
            &["frontend/src/app.ts".into()],
            &live,
            false,
            false,
            false,
        );
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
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
            fe_hooks(v2_sha.clone()),
        )
        .unwrap()
        .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.verdict["live"]["pid"], 5353);
        assert_eq!(outcome.verdict["live"]["bootId"], "boot-fe-noreceipt");
        assert_eq!(outcome.verdict["receiptPath"], serde_json::Value::Null);
        assert!(
            !log.exists(),
            "receipt script must not run without a receipt"
        );
    }

    // 6. FrontendOnly on unverified slot does NOT invoke `reverify` when verify-cmd fails.
    {
        let (tmp, scratch, slot, log, script) = make_workspace(true, "restarting");
        write_stub_receipt(&script, &log, true);
        let mut live = healthy_live();
        live.server_pid = Some(5454);
        live.live_boot_id = Some("boot-fe-cmdfail".into());
        live.release_slot_verified = false;
        let plan = compute_ship_plan(
            &graph,
            &["frontend/src/app.ts".into()],
            &live,
            false,
            false,
            false,
        );
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
                revision: &rev,
                server_url: "http://127.0.0.1:15000",
                supervisor_url: "http://127.0.0.1:15001",
                port: 15000,
                scratch: &scratch,
                receipt_script: &script,
                probes: &[],
                verify_cmds: &["exit 3".to_owned()],
                json_output: true,
                total_started: Instant::now(),
            },
            fe_hooks(v2_sha.clone()),
        )
        .unwrap()
        .unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.verdict["status"], "failed");
        assert_eq!(
            outcome.verdict["receiptPath"],
            slot.join("deploy-receipt.json").to_string_lossy().as_ref()
        );
        let calls: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "reverify must not run after failed check: {calls:?}"
        );
        assert!(calls[0].starts_with("frontend "), "{calls:?}");
    }

    // 7. FrontendOnly fails loudly when `reverify` refuses and keeps receipt unverified/intact.
    {
        let (tmp, scratch, slot, log, script) = make_workspace(true, "restarting");
        write_stub_receipt(&script, &log, false);
        let mut live = healthy_live();
        live.server_pid = Some(5555);
        live.live_boot_id = Some("boot-fe-revfail".into());
        live.release_slot_verified = false;
        let plan = compute_ship_plan(
            &graph,
            &["frontend/src/app.ts".into()],
            &live,
            false,
            false,
            false,
        );
        let err = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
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
            fe_hooks(v2_sha.clone()),
        )
        .unwrap_err();
        assert!(err.contains("server-identity"), "{err}");
        let calls: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls.len(),
            2,
            "expected frontend then failing reverify: {calls:?}"
        );
        assert!(calls[0].starts_with("frontend "), "{calls:?}");
        assert!(calls[1].starts_with("reverify "), "{calls:?}");
        let receipt_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(slot.join("deploy-receipt.json")).unwrap())
                .unwrap();
        assert_eq!(receipt_doc["state"], "restarting");
        assert_eq!(receipt_doc["frontend"]["manifestSha256"], v2_sha);
        assert_eq!(
            fs::read(tmp.path().join("static/vite/manifest.json")).unwrap(),
            v2_manifest
        );
    }

    // 8. ReverifyOnly carries pid, bootId, receiptPath, and manifest_sha (and fails loudly on error).
    {
        let (tmp, scratch, slot, log, script) = make_workspace(true, "restarting");
        write_stub_receipt(&script, &log, true);
        let mut live = healthy_live();
        live.server_pid = Some(6262);
        live.live_boot_id = Some("boot-rev-1".into());
        live.release_slot_verified = false;
        let plan = compute_ship_plan(&graph, &[], &live, false, false, false);
        assert_eq!(plan.mode, ShipMode::ReverifyOnly);
        let outcome = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: tmp.path(),
                plan: &plan,
                live: &live,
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
                measure_frontend: Box::new(|_, _| {
                    Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))
                }),
                ..FrontendRefreshHooks::default()
            },
        )
        .unwrap()
        .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.verdict["status"], "verified");
        assert_eq!(outcome.verdict["live"]["pid"], 6262);
        assert_eq!(outcome.verdict["live"]["bootId"], "boot-rev-1");
        assert_eq!(outcome.verdict["live"]["frontendManifestSha256"], v2_sha);
        assert_eq!(
            outcome.verdict["receiptPath"],
            slot.join("deploy-receipt.json").to_string_lossy().as_ref()
        );
        let calls: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls,
            vec![format!(
                "reverify --release-dir {} --server http://127.0.0.1:15000 --supervisor http://127.0.0.1:15001",
                slot.display()
            )]
        );

        let (fail_tmp, fail_scratch, fail_slot, fail_log, fail_script) =
            make_workspace(true, "restarting");
        write_stub_receipt(&fail_script, &fail_log, false);
        let err = execute_in_place_ship_with(
            &InPlaceShipContext {
                root: fail_tmp.path(),
                plan: &plan,
                live: &live,
                revision: &rev,
                server_url: "http://127.0.0.1:15000",
                supervisor_url: "http://127.0.0.1:15001",
                port: 15000,
                scratch: &fail_scratch,
                receipt_script: &fail_script,
                probes: &[],
                verify_cmds: &[],
                json_output: true,
                total_started: Instant::now(),
            },
            FrontendRefreshHooks {
                measure_frontend: Box::new(|_, _| {
                    Ok(sample_bundle_info(v2_manifest, "assets/v2.js"))
                }),
                ..FrontendRefreshHooks::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("server-identity"), "{err}");
        let receipt_doc: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(fail_slot.join("deploy-receipt.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt_doc["state"], "restarting");
    }
}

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
    let sources: [(&str, &str); 4] = [
        ("src/ship/deploy.rs", include_str!("deploy.rs")),
        ("src/ship/inspect.rs", include_str!("inspect.rs")),
        (
            "src/ship/tests_delivery.rs",
            include_str!("tests_delivery.rs"),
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

    // The same Rust-1.85 MSRV rule covers the remaining std file-lock sites
    // outside `ship` (OAuth advisory lock, scratch lease, npm cache lock, and
    // the command migration-lease tests).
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

    // A verified ship for the revision publishes the marker; repeated
    // verification for the same unchanged revision overwrites the same
    // revision-named marker instead of creating a second request.
    enqueue_green_spine_sweep_request(&repo, &head);
    enqueue_green_spine_sweep_request(&repo, &head);
    let requests = repo.join(".git/tofu-green-spine/requests");
    let entries: Vec<String> = fs::read_dir(&requests)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![head.clone()]);

    // A non-commit revision is ignored rather than producing a junk marker.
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

    // Detach HEAD at the older ancestor revision (1 commit behind main and behind running).
    git(&repo, &["checkout", "--detach", "-q", &rev_old]);

    // Seed a live-like release slot claiming rev_new is already running.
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

    // 1. Mutating run_ship on older ancestor rev_old MUST fail closed before building.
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

    // 2. When a live supervisor advertises a different canonical allow-listed root,
    // mutating run_ship on main MUST fail fast BEFORE compiling or publishing.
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

    let out = std::process::Command::new(worktree.join("scripts/release_server.sh"))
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

    // Deleting the ephemeral worktree MUST NOT break canonical `current` or `manager-current` symlinks.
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

    // 1. Clean checkout with matching manifest & hashes stages binaries directly.
    assert!(try_reuse_prewarmed_generation(root, &plan, &head));
    assert_eq!(
        sha256_file(&root.join("target/ship/release/tofu-server")).unwrap(),
        srv_sha
    );
    assert_eq!(
        sha256_file(&root.join("target/ship/release/tofu-sql-authority")).unwrap(),
        sql_sha
    );

    // 2. Plans needing `tofu-db` or `manager` must NOT skip cargo build.
    let mut with_mgr = plan.clone();
    with_mgr.build.manager = true;
    assert!(!try_reuse_prewarmed_generation(root, &with_mgr, &head));

    // 3. Uncommitted tracked edits must refuse prewarm reuse fail-closed.
    fs::write(root.join("README.md"), "dirty\n").unwrap();
    assert!(!try_reuse_prewarmed_generation(root, &plan, &head));
    fs::write(root.join("README.md"), "clean\n").unwrap();

    // 4. Tampered binary digest must refuse prewarm reuse fail-closed.
    fs::write(&sql, b"#!/bin/sh\necho tampered\n").unwrap();
    assert!(!try_reuse_prewarmed_generation(root, &plan, &head));
}
