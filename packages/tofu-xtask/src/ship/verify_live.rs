use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::inspect::{
    build_frontend_bundle, git_head, measure_frontend_bundle, run_smoke_gate, sha256_file,
    short_hash, target_dir, EPHEMERAL_STARTUP_TIMEOUT,
};
use super::planner::{ProbeOutcome, VerifyCmdOutcome};
use super::probe::{http_get_json, parse_probe_spec, run_probes, run_verify_cmds, tail_lines};

// ── Ephemeral Live Verification (`tofu-xtask verify-live`) ──────────────────

pub(super) struct EphemeralStorage {
    pub(super) child: Child,
    pub(super) connection_file: PathBuf,
    pub(super) port: u16,
    pub(super) stderr_buf: Arc<Mutex<String>>,
}

impl EphemeralStorage {
    pub(super) fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|s| tail_lines(&s, 20))
            .unwrap_or_default()
    }

    pub(super) fn stop_gracefully(mut self) {
        let pid = self.child.id();
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

impl Drop for EphemeralStorage {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub(super) fn spawn_ephemeral_storage(
    sql_bin: &Path,
    sandbox_root: &Path,
) -> Result<EphemeralStorage, String> {
    let data_dir = sandbox_root.join("data");
    fs::create_dir_all(&data_dir).map_err(|e| format!("create ephemeral data dir: {e}"))?;
    let connection_file = data_dir.join("native-storage-connection.json");

    let mut cmd = Command::new(sql_bin);
    cmd.args(["serve", "--root"])
        .arg(sandbox_root)
        .args(["--backend", "sqlite"])
        .env_remove("TOFU_STORAGE_PARENT_PID")
        .env_remove("TOFU_STORAGE_TOKEN")
        .env_remove("TOFU_STORAGE_PROJECT_ROOT")
        .env_remove("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE")
        .env_remove("TOFU_STORAGE_TEST_BACKEND")
        .env_remove("TOFU_DEPLOYMENT_MODE")
        .env_remove("TOFU_DISTRIBUTED_PREVIEW_MODE")
        .env("TOFU_STORAGE_CONNECTION_FILE", &connection_file)
        .env("TOFUDB_OWNER_ID", "1")
        .env("HOME", sandbox_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", sql_bin.display()))?;
    let stdout = child.stdout.take().ok_or("missing storage stdout")?;
    let stderr = child.stderr.take().ok_or("missing storage stderr")?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    {
        let sink = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(mut guard) = sink.lock() {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });
    }

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + EPHEMERAL_STARTUP_TIMEOUT;
    let port = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            let tail = stderr_buf
                .lock()
                .map(|s| tail_lines(&s, 25))
                .unwrap_or_default();
            return Err(format!(
                "ephemeral tofu-sql-authority timed out waiting for storage.ready; stderr:\n{tail}"
            ));
        }
        match rx.recv_timeout(rem) {
            Ok(line) => {
                if let Ok(doc) = serde_json::from_str::<Value>(line.trim()) {
                    if doc.get("type").and_then(Value::as_str) == Some("storage.ready") {
                        let port = doc.get("port").and_then(Value::as_u64).unwrap_or(0) as u16;
                        break port;
                    }
                    if doc.get("type").and_then(Value::as_str) == Some("storage.error") {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("ephemeral storage startup error: {line}"));
                    }
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let tail = stderr_buf
                    .lock()
                    .map(|s| tail_lines(&s, 25))
                    .unwrap_or_default();
                return Err(format!(
                    "ephemeral tofu-sql-authority exited before storage.ready; stderr:\n{tail}"
                ));
            }
        }
    };

    Ok(EphemeralStorage {
        child,
        connection_file,
        port,
        stderr_buf,
    })
}

pub(super) struct EphemeralServer {
    pub(super) child: Child,
    pub(super) addr: SocketAddr,
    pub(super) pid: u32,
    pub(super) boot_id: String,
    pub(super) binary_sha: String,
    pub(super) stderr_buf: Arc<Mutex<String>>,
}

impl EphemeralServer {
    pub(super) fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub(super) fn stop_gracefully(mut self) -> Result<(), String> {
        let pid = self.pid;
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return Ok(()),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Ok(());
                }
            }
        }
    }

    pub(super) fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|s| tail_lines(&s, 25))
            .unwrap_or_default()
    }
}

impl Drop for EphemeralServer {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub(super) fn spawn_ephemeral_server(
    server_bin: &Path,
    checkout_root: &Path,
    sandbox_root: &Path,
    storage_connection_file: &Path,
) -> Result<EphemeralServer, String> {
    let data_dir = sandbox_root.join("data");
    fs::create_dir_all(&data_dir).map_err(|e| format!("create ephemeral data dir: {e}"))?;

    let mut cmd = Command::new(server_bin);
    cmd.arg("serve")
        .env_remove("TOFU_INTEGRATION_CHECKOUT")
        .env_remove("TOFU_FRONT_UPSTREAM")
        .env_remove("TOFU_PUSH_SECRET")
        .env_remove("TOFU_SUPERVISOR_PORT")
        .env_remove("TOFU_TLS")
        .env_remove("TLS_CERTFILE")
        .env_remove("TLS_KEYFILE")
        .env_remove("PORT")
        .env_remove("BIND_HOST")
        .env("TOFU_STORAGE_CONNECTION_FILE", storage_connection_file)
        .env("TOFU_FRONT_LISTEN", "127.0.0.1:0")
        .env("TOFU_FRONT_STATIC", checkout_root.join("static"))
        .env("TOFU_FRONT_INDEX", checkout_root.join("index.html"))
        .env("TOFU_DATA_DIR", &data_dir)
        .env("TOFU_PROJECT_PATH", sandbox_root)
        .env("TOFU_AUTH_MODE", "open")
        .env("TOFUDB_OWNER_ID", "1")
        .env("TOFU_NATIVE_PROVIDER_BASE_URL", "http://127.0.0.1:9/v1")
        .env("HOME", sandbox_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", server_bin.display()))?;
    let pid = child.id();
    let stdout = child.stdout.take().ok_or("missing piped stdout")?;
    let stderr = child.stderr.take().ok_or("missing piped stderr")?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    {
        let sink = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(mut guard) = sink.lock() {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });
    }

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + EPHEMERAL_STARTUP_TIMEOUT;
    let addr = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            let tail = stderr_buf
                .lock()
                .map(|s| tail_lines(&s, 25))
                .unwrap_or_default();
            return Err(format!(
                "ephemeral tofu-server timed out waiting for listener; stderr:\n{tail}"
            ));
        }
        match rx.recv_timeout(rem) {
            Ok(line) => {
                if let Some(raw) = line.strip_prefix("tofu-server listening on http://") {
                    break raw
                        .trim()
                        .parse::<SocketAddr>()
                        .map_err(|e| format!("parse listener '{raw}': {e}"))?;
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let tail = stderr_buf
                    .lock()
                    .map(|s| tail_lines(&s, 25))
                    .unwrap_or_default();
                return Err(format!(
                    "ephemeral tofu-server exited before listening; stderr:\n{tail}"
                ));
            }
        }
    };

    let base_url = format!("http://{addr}");
    let ready_deadline = Instant::now() + EPHEMERAL_STARTUP_TIMEOUT;
    while Instant::now() < ready_deadline {
        if let Ok((200, health)) = http_get_json(&base_url, "/api/health") {
            if health.get("ok").and_then(Value::as_bool) == Some(true) {
                let boot_id = health
                    .get("bootId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let binary_sha = health
                    .pointer("/codeFingerprint/digest")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Ok((200, ready)) = http_get_json(&base_url, "/api/ready") {
                    if ready.get("ready").and_then(Value::as_bool) == Some(true) {
                        return Ok(EphemeralServer {
                            child,
                            addr,
                            pid,
                            boot_id,
                            binary_sha,
                            stderr_buf,
                        });
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(150));
    }

    let _ = child.kill();
    let _ = child.wait();
    let tail = stderr_buf
        .lock()
        .map(|s| tail_lines(&s, 25))
        .unwrap_or_default();
    Err(format!(
        "ephemeral tofu-server at {base_url} did not become ready in time; stderr:\n{tail}"
    ))
}

pub(super) fn verify_live_usage() -> &'static str {
    "Usage: tofu-xtask verify-live [--probe SPEC]... [--verify-cmd CMD]... [--build-frontend] [--no-build] [--no-restart-test] [--json]\n\
     \n\
     Boots a real isolated tofu-server on an ephemeral loopback port against this checkout's\n\
     static/vite bundle and isolated data dir (never touching port 15000), runs smoke_server.sh,\n\
     executes all --probe and --verify-cmd checks, and tests SIGTERM restart continuity.\n\
     \n\
     Probe format: [METHOD:]PATH[:STATUS1,STATUS2][=json.dot.path:expected]\n\
     Example:      --probe GET:/api/v4/router/office/payroll:200,401 --probe /api/health:200=ok:true"
}

pub(crate) fn run_verify_live(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let mut probes = Vec::new();
    let mut verify_cmds = Vec::new();
    let mut build_frontend = false;
    let mut no_build = false;
    let mut test_restart = true;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{}", verify_live_usage());
                return Ok(ExitCode::SUCCESS);
            }
            "--probe" => {
                let raw = args.get(i + 1).ok_or("--probe requires a spec")?;
                probes.push(parse_probe_spec(raw)?);
                i += 2;
            }
            "--verify-cmd" => {
                let cmd = args
                    .get(i + 1)
                    .ok_or("--verify-cmd requires a shell command")?;
                verify_cmds.push(cmd.clone());
                i += 2;
            }
            "--build-frontend" => {
                build_frontend = true;
                i += 1;
            }
            "--no-build" => {
                no_build = true;
                i += 1;
            }
            "--no-restart-test" => {
                test_restart = false;
                i += 1;
            }
            "--test-restart" => {
                test_restart = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            other => return Err(format!("unknown verify-live argument: {other}")),
        }
    }

    let total_started = Instant::now();
    let sandbox = tempfile::Builder::new()
        .prefix("tofu-verify-live-")
        .tempdir()
        .map_err(|e| format!("create temp dir: {e}"))?;
    let scratch_dir = sandbox.path().join("scratch");
    fs::create_dir_all(&scratch_dir).map_err(|e| format!("create scratch: {e}"))?;

    // 1. Ensure tofu-server + tofu-sql-authority binaries and frontend bundle exist
    //    (build concurrently if both needed).
    let release_dir = target_dir(root).join("release");
    let server_bin = release_dir.join("tofu-server");
    let sql_bin = release_dir.join("tofu-sql-authority");
    let need_rust = !no_build || !server_bin.is_file() || !sql_bin.is_file();
    let need_fe = build_frontend || !root.join("static/vite/manifest.json").is_file();

    let mut rust_build_ms = 0u64;
    let mut fe_build_ms = 0u64;

    if need_rust && need_fe {
        if !json_output {
            eprintln!("[verify-live] building tofu-server, tofu-sql-authority, and frontend bundle concurrently...");
        }
        let root_fe = root.to_path_buf();
        let scratch_fe = scratch_dir.clone();
        let fe_handle =
            thread::spawn(move || build_frontend_bundle(&root_fe, &scratch_fe, json_output));
        let rs_start = Instant::now();
        let rs_out = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--offline",
                "--release",
                "--bin",
                "tofu-server",
                "--bin",
                "tofu-sql-authority",
            ])
            .current_dir(root)
            .env("TMPDIR", &scratch_dir)
            .output()
            .map_err(|e| format!("spawn cargo build: {e}"))?;
        rust_build_ms = rs_start.elapsed().as_millis() as u64;
        let fe_res = fe_handle
            .join()
            .map_err(|_| "frontend build thread panicked".to_owned())?;
        if !rs_out.status.success() {
            let err = String::from_utf8_lossy(&rs_out.stderr);
            return Err(format!(
                "cargo build tofu-server + tofu-sql-authority failed:\n{}",
                tail_lines(&err, 25)
            ));
        }
        fe_build_ms = fe_res?;
    } else {
        if need_fe {
            fe_build_ms = build_frontend_bundle(root, &scratch_dir, json_output)?;
        }
        if need_rust {
            if !json_output {
                eprintln!(
                    "[verify-live] building tofu-server and tofu-sql-authority incrementally..."
                );
            }
            let rs_start = Instant::now();
            let rs_out = Command::new("cargo")
                .args([
                    "build",
                    "--locked",
                    "--offline",
                    "--release",
                    "--bin",
                    "tofu-server",
                    "--bin",
                    "tofu-sql-authority",
                ])
                .current_dir(root)
                .env("TMPDIR", &scratch_dir)
                .output()
                .map_err(|e| format!("spawn cargo build: {e}"))?;
            rust_build_ms = rs_start.elapsed().as_millis() as u64;
            if !rs_out.status.success() {
                let err = String::from_utf8_lossy(&rs_out.stderr);
                return Err(format!(
                    "cargo build tofu-server + tofu-sql-authority failed:\n{}",
                    tail_lines(&err, 25)
                ));
            }
        }
    }

    let frontend_info = measure_frontend_bundle(root)?;
    let expected_manifest_sha = frontend_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .ok_or("frontend_bundle_digest.mjs missing manifestSha256")?
        .to_owned();
    let expected_binary_sha = sha256_file(&server_bin)?;

    // 2. Start isolated ephemeral SQLite storage authority shared across boot #1 and boot #2.
    let instance_dir = sandbox.path().join("instance");
    fs::create_dir_all(&instance_dir).map_err(|e| format!("create instance dir: {e}"))?;
    if !json_output {
        eprintln!("[verify-live] starting isolated storage authority and tofu-server...");
    }
    let storage = spawn_ephemeral_storage(&sql_bin, &instance_dir)?;
    let storage_port = storage.port;
    let storage_conn = storage.connection_file.clone();

    // 3. Boot #1 on isolated ephemeral port.
    let boot1 = spawn_ephemeral_server(&server_bin, root, &instance_dir, &storage_conn)?;
    let url1 = boot1.base_url();
    let boot1_pid = boot1.pid;
    let boot1_id = boot1.boot_id.clone();
    let boot1_sha = boot1.binary_sha.clone();

    let (smoke1_ok, smoke1_rc, smoke1_ms, smoke1_tail) =
        run_smoke_gate(root, &url1, Some(&expected_manifest_sha), &scratch_dir);
    let probes1 = run_probes(&url1, &probes);
    let cmds1 = run_verify_cmds(
        root,
        &url1,
        boot1.addr.port(),
        "verify-live:boot1",
        &verify_cmds,
    );

    let boot1_ok = smoke1_ok
        && boot1_sha == expected_binary_sha
        && probes1.iter().all(|p| p.ok)
        && cmds1.iter().all(|c| c.ok);

    let mut restart_checked = false;
    let mut restart_ok = true;
    let mut boot2_pid = 0u32;
    let mut boot2_id = String::new();
    let mut smoke2_ok = true;
    let mut smoke2_tail = String::new();
    let mut probes2: Vec<ProbeOutcome> = Vec::new();
    let mut cmds2: Vec<VerifyCmdOutcome> = Vec::new();
    let mut failure_stderr = String::new();

    if !boot1_ok {
        failure_stderr = boot1.stderr_tail();
        let _ = boot1.stop_gracefully();
    } else if test_restart {
        if !json_output {
            eprintln!(
                "[verify-live] boot #1 passed ({url1}, bootId={}); testing SIGTERM restart continuity...",
                &boot1_id[..boot1_id.len().min(12)]
            );
        }
        boot1.stop_gracefully()?;
        restart_checked = true;
        let boot2 = spawn_ephemeral_server(&server_bin, root, &instance_dir, &storage_conn)?;
        let url2 = boot2.base_url();
        boot2_pid = boot2.pid;
        boot2_id = boot2.boot_id.clone();
        let (s2_ok, _s2_rc, _s2_ms, s2_tail) =
            run_smoke_gate(root, &url2, Some(&expected_manifest_sha), &scratch_dir);
        smoke2_ok = s2_ok;
        smoke2_tail = s2_tail;
        probes2 = run_probes(&url2, &probes);
        cmds2 = run_verify_cmds(
            root,
            &url2,
            boot2.addr.port(),
            "verify-live:boot2",
            &verify_cmds,
        );
        let fresh_boot_id = !boot2_id.is_empty() && boot2_id != boot1_id;
        restart_ok = fresh_boot_id
            && smoke2_ok
            && boot2.binary_sha == expected_binary_sha
            && probes2.iter().all(|p| p.ok)
            && cmds2.iter().all(|c| c.ok);
        if !restart_ok {
            failure_stderr = boot2.stderr_tail();
        }
        let _ = boot2.stop_gracefully();
    } else {
        let _ = boot1.stop_gracefully();
    }
    let storage_stderr_tail = if boot1_ok && (!restart_checked || restart_ok) {
        String::new()
    } else {
        storage.stderr_tail()
    };
    storage.stop_gracefully();

    let overall_ok = boot1_ok && (!restart_checked || restart_ok);
    let total_ms = total_started.elapsed().as_millis() as u64;

    let report = json!({
        "status": if overall_ok { "verified" } else { "failed" },
        "mode": "verify-live",
        "revision": git_head(root).unwrap_or_default(),
        "binarySha256": expected_binary_sha,
        "frontendManifestSha256": expected_manifest_sha,
        "entryChunk": frontend_info.get("entryChunk").and_then(Value::as_str).unwrap_or(""),
        "storagePort": storage_port,
        "timingsMs": {
            "rustBuild": rust_build_ms,
            "frontendBuild": fe_build_ms,
            "total": total_ms,
        },
        "boot1": {
            "ok": boot1_ok,
            "pid": boot1_pid,
            "bootId": boot1_id,
            "smoke": { "ok": smoke1_ok, "exit": smoke1_rc, "elapsedMs": smoke1_ms, "tail": if smoke1_ok { "" } else { &smoke1_tail } },
            "probes": probes1.iter().map(|p| json!({
                "spec": p.spec, "ok": p.ok, "status": p.status, "elapsedMs": p.elapsed_ms, "detail": p.detail
            })).collect::<Vec<_>>(),
            "verifyCmds": cmds1.iter().map(|c| json!({
                "cmd": c.cmd, "ok": c.ok, "exitCode": c.exit_code, "elapsedMs": c.elapsed_ms, "tail": c.output_tail
            })).collect::<Vec<_>>(),
        },
        "restartTest": if restart_checked {
            json!({
                "tested": true,
                "ok": restart_ok,
                "bootIdChanged": !boot2_id.is_empty() && boot2_id != boot1_id,
                "boot2Pid": boot2_pid,
                "boot2Id": boot2_id,
                "smokeOk": smoke2_ok,
                "smokeTail": if smoke2_ok { "" } else { &smoke2_tail },
                "probes": probes2.iter().map(|p| json!({
                    "spec": p.spec, "ok": p.ok, "status": p.status, "elapsedMs": p.elapsed_ms, "detail": p.detail
                })).collect::<Vec<_>>(),
                "verifyCmds": cmds2.iter().map(|c| json!({
                    "cmd": c.cmd, "ok": c.ok, "exitCode": c.exit_code, "elapsedMs": c.elapsed_ms, "tail": c.output_tail
                })).collect::<Vec<_>>(),
            })
        } else {
            json!({ "tested": false })
        },
        "stderrTail": failure_stderr,
        "storageStderrTail": storage_stderr_tail,
    });

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
        );
    } else {
        println!(
            "verify-live: {} in {:.1}s (server={}, manifest={}, restart={})",
            if overall_ok { "VERIFIED" } else { "FAILED" },
            total_ms as f64 / 1000.0,
            short_hash(&expected_binary_sha),
            short_hash(&expected_manifest_sha),
            if restart_checked {
                if restart_ok {
                    "ok (new bootId)"
                } else {
                    "FAILED"
                }
            } else {
                "skipped"
            }
        );
        for p in probes2.iter().chain(if restart_checked {
            [].iter()
        } else {
            probes1.iter()
        }) {
            println!(
                "  probe [{}] {} -> {}",
                if p.ok { "OK" } else { "FAIL" },
                p.spec,
                p.detail
            );
        }
        if !overall_ok {
            if !smoke1_ok {
                eprintln!("boot #1 smoke failed:\n{smoke1_tail}");
            }
            if restart_checked && !smoke2_ok {
                eprintln!("boot #2 smoke failed:\n{smoke2_tail}");
            }
            if !failure_stderr.is_empty() {
                eprintln!("server stderr tail:\n{failure_stderr}");
            }
        }
    }

    Ok(if overall_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
