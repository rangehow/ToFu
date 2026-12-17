use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::ExitCode;
use std::thread;

use serde_json::json;

use super::deploy::{
    acquire_ship_lock_if_needed, emit_ship_verdict, ShipLockGuard, SHIP_LOCK_REL_PATH,
};
use super::inspect::*;
use super::planner::*;
use super::probe::*;
use super::publish::*;
use super::tests_planner::{healthy_live, sample_graph};
use super::verify_live::verify_live_usage;
use super::*;

fn spawn_loopback_http(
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

    // Closed port triggers connect error probe outcome
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let closed_out = run_probes(
        &format!("http://127.0.0.1:{closed_port}"),
        &[parse_probe_spec("/api/health").unwrap()],
    );
    assert!(!closed_out[0].ok);
    assert!(closed_out[0].detail.contains("connect 127.0.0.1:"));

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
    let _changed = git_changed_files_since(repo_root, Some(&head));

    // End-to-end run_ship --plan against an ephemeral closed port (never touches 15000)
    let unused_srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_port = unused_srv.local_addr().unwrap().port();
    drop(unused_srv);
    let unused_sup = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let sup_port = unused_sup.local_addr().unwrap().port();
    drop(unused_sup);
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
    #[allow(clippy::incompatible_msrv)]
    let probe_res = probe.try_lock();
    assert!(
        matches!(probe_res, Err(std::fs::TryLockError::WouldBlock)),
        "expected WouldBlock while ship lock is held, got {probe_res:?}"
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
