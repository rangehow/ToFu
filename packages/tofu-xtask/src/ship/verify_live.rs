use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek as _, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::inspect::{
    build_frontend_bundle, git_head, measure_frontend_bundle, run_smoke_gate, sha256_file,
    short_hash, target_dir, EPHEMERAL_STARTUP_TIMEOUT, STREAM_HASH_BUF_BYTES,
};
use super::planner::{ProbeOutcome, VerifyCmdOutcome};
use super::probe::{http_get_json, parse_probe_spec, run_probes, run_verify_cmds, tail_lines};

// ── Ephemeral Live Verification (`tofu-xtask verify-live`) ──────────────────

struct EphemeralProcess {
    child: Child,
    // A separate file description lets us read the tail after reaping, even when
    // a descendant inherited stderr or the final write had no trailing newline.
    stderr: tempfile::NamedTempFile,
    name: &'static str,
}

impl EphemeralProcess {
    fn spawn(cmd: &mut Command, sandbox_root: &Path, name: &'static str) -> Result<Self, String> {
        let stderr = tempfile::NamedTempFile::new_in(sandbox_root)
            .map_err(|e| format!("create {name} stderr log: {e}"))?;
        let writer = stderr
            .reopen()
            .map_err(|e| format!("open {name} stderr log: {e}"))?;
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(writer)
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", Path::new(cmd.get_program()).display()))?;
        Ok(Self {
            child,
            stderr,
            name,
        })
    }

    fn stderr_tail(&self, lines: usize) -> String {
        let read = (|| -> io::Result<String> {
            let mut file = self.stderr.reopen()?;
            let limit = STREAM_HASH_BUF_BYTES as u64;
            let len = file.metadata()?.len();
            let seeked = if len > limit {
                file.seek(SeekFrom::End(-(STREAM_HASH_BUF_BYTES as i64)))? > 0
            } else {
                false
            };
            let mut bytes = Vec::with_capacity(len.min(limit) as usize);
            file.take(limit).read_to_end(&mut bytes)?;
            let slice = if seeked {
                match bytes.iter().position(|&b| b == b'\n') {
                    Some(nl) => &bytes[nl + 1..],
                    None => &bytes[..],
                }
            } else {
                &bytes[..]
            };
            Ok(tail_lines(&String::from_utf8_lossy(slice), lines))
        })();
        match read {
            Ok(tail) => tail,
            Err(e) => format!("read stderr log: {e}"),
        }
    }

    fn terminate(&mut self) -> std::io::Result<std::process::ExitStatus> {
        // The child can exit between try_wait and kill. Always reap it.
        let _ = self.child.kill();
        self.child.wait()
    }

    fn startup_failure(&mut self, reason: &str) -> String {
        let status = match self.child.try_wait() {
            Ok(Some(status)) => status.to_string(),
            _ => match self.terminate() {
                Ok(status) => format!("verifier requested termination, {status}"),
                Err(e) => format!("cleanup failed: {e}"),
            },
        };
        let tail = self.stderr_tail(25);
        format!(
            "ephemeral {} {reason}; final status: {status}; stderr:\n{tail}",
            self.name
        )
    }

    fn require_running(&mut self, milestone: &str) -> Result<(), String> {
        match self.child.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err(self.startup_failure(&format!("exited before {milestone}"))),
            Err(e) => Err(self.startup_failure(&format!("check child before {milestone}: {e}"))),
        }
    }

    fn announcement<T: Send + 'static>(
        &mut self,
        milestone: &str,
        parse: fn(&str) -> Result<Option<T>, String>,
        timeout: Duration,
    ) -> Result<T, String> {
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or_else(|| self.startup_failure("missing stdout"))?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            for line in reader.by_ref().lines() {
                let result = match line {
                    Ok(line) => parse(&line),
                    Err(e) => Err(format!("read stdout: {e}")),
                };
                match result {
                    Ok(None) => continue,
                    Ok(Some(value)) => {
                        let _ = tx.send(Ok(value));
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                }
                break;
            }
            drop(tx);
            // Once the marker arrives, keep draining without queuing later logs.
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
        });
        match rx.recv_timeout(timeout) {
            Ok(Err(reason)) => Err(self.startup_failure(&reason)),
            Ok(Ok(value)) => {
                self.require_running(milestone)?;
                Ok(value)
            }
            Err(error) => {
                self.require_running(milestone)?;
                let cause = match error {
                    mpsc::RecvTimeoutError::Timeout => "timed out waiting for",
                    mpsc::RecvTimeoutError::Disconnected => "stdout EOF before",
                };
                Err(self.startup_failure(&format!("{cause} {milestone}")))
            }
        }
    }

    fn shutdown_failure(&self, reason: impl std::fmt::Display) -> String {
        format!(
            "ephemeral {} {reason}; stderr:\n{}",
            self.name,
            self.stderr_tail(25)
        )
    }

    fn stop_gracefully(&mut self, timeout: Duration, interval: Duration) -> Result<(), String> {
        if let Some(status) = self
            .child
            .try_wait()
            .map_err(|e| self.shutdown_failure(e))?
        {
            return Err(self.shutdown_failure(format!("exited before SIGTERM: {status}")));
        }
        let pid = self.child.id();
        let signal = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .output()
            .map_err(|e| self.shutdown_failure(format!("send SIGTERM: {e}")))?;
        if !signal.status.success() {
            let detail = String::from_utf8_lossy(&signal.stderr);
            return Err(self.shutdown_failure(format!(
                "SIGTERM failed: {} {}",
                signal.status,
                detail.trim()
            )));
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .child
                .try_wait()
                .map_err(|e| self.shutdown_failure(e))?
            {
                Some(status) if status.success() => return Ok(()),
                Some(status) => {
                    return Err(self.shutdown_failure(format!("exited after SIGTERM: {status}")))
                }
                None => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let cleanup = match self.terminate() {
                    Ok(status) => format!("forced cleanup: {status}"),
                    Err(e) => format!("cleanup failed: {e}"),
                };
                return Err(self.shutdown_failure(format!(
                    "did not exit after SIGTERM within {timeout:?}; {cleanup}"
                )));
            }
            thread::sleep(interval.min(remaining));
        }
    }

    fn verify_server_shutdown(&self) -> Result<(), String> {
        let log = self.stderr.reopen().map_err(|e| self.shutdown_failure(e))?;
        let mut received_sigterm = false;
        for line in BufReader::new(log).lines() {
            let line = line.map_err(|e| self.shutdown_failure(e))?;
            let mut fields = line.split_whitespace();
            match fields.nth(2) {
                Some("event=server.shutdown.signal") => {
                    received_sigterm = fields.any(|field| field == "signal=sigterm");
                }
                Some("event=server.stopped") if received_sigterm => {
                    if fields.any(|field| field.starts_with("timed_out_stages=")) {
                        return Err(self.shutdown_failure("reported timed-out shutdown stages"));
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(self.shutdown_failure("exited without a completed SIGTERM shutdown event"))
    }
}

impl Drop for EphemeralProcess {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.terminate();
        }
    }
}

pub(super) struct EphemeralStorage {
    process: EphemeralProcess,
    pub(super) connection_file: PathBuf,
    pub(super) port: u16,
}

impl EphemeralStorage {
    pub(super) fn stderr_tail(&self) -> String {
        self.process.stderr_tail(20)
    }

    pub(super) fn stop_gracefully(mut self) {
        let _ = self
            .process
            .stop_gracefully(Duration::from_secs(5), Duration::from_millis(50));
    }
}

fn storage_announcement(line: &str) -> Result<Option<u16>, String> {
    let Ok(doc) = serde_json::from_str::<Value>(line) else {
        return Ok(None);
    };
    match doc.get("type").and_then(Value::as_str) {
        Some("storage.ready") => doc
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .map(Some)
            .ok_or_else(|| "invalid storage.ready port".to_owned()),
        Some("storage.error") => Err(format!("startup error: {line}")),
        _ => Ok(None),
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
        .stdin(Stdio::null());
    let mut process = EphemeralProcess::spawn(&mut cmd, sandbox_root, "tofu-sql-authority")?;
    let port = process.announcement(
        "storage.ready",
        storage_announcement,
        EPHEMERAL_STARTUP_TIMEOUT,
    )?;
    Ok(EphemeralStorage {
        process,
        connection_file,
        port,
    })
}

pub(super) struct EphemeralServer {
    process: EphemeralProcess,
    pub(super) addr: SocketAddr,
    pub(super) pid: u32,
    pub(super) boot_id: String,
    pub(super) binary_sha: String,
}

impl EphemeralServer {
    pub(super) fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub(super) fn stop_gracefully(mut self) -> Result<(), String> {
        self.process
            .stop_gracefully(Duration::from_secs(10), Duration::from_millis(100))?;
        self.process.verify_server_shutdown()
    }

    pub(super) fn stderr_tail(&self) -> String {
        self.process.stderr_tail(25)
    }
}

fn server_announcement(line: &str) -> Result<Option<SocketAddr>, String> {
    let Some(raw) = line.strip_prefix("tofu-server listening on http://") else {
        return Ok(None);
    };
    let addr = raw
        .trim()
        .parse::<SocketAddr>()
        .map_err(|e| format!("parse listener '{raw}': {e}"))?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(format!("invalid ephemeral listener '{addr}'"));
    }
    Ok(Some(addr))
}

fn wait_for_http(
    process: &mut EphemeralProcess,
    base_url: &str,
    deadline: Instant,
) -> Result<Value, String> {
    let milestone = format!("HTTP readiness at {base_url}");
    loop {
        process.require_running(&milestone)?;
        if Instant::now() >= deadline {
            return Err(process.startup_failure(&format!("timed out waiting for {milestone}")));
        }
        if let Ok((200, health)) = http_get_json(base_url, "/api/health") {
            if health.get("ok").and_then(Value::as_bool) == Some(true) {
                let expected = process.child.id();
                let observed = health.get("pid").and_then(Value::as_u64);
                if observed != Some(u64::from(expected)) {
                    process.require_running(&milestone)?;
                    return Err(process.startup_failure(&format!(
                        "health pid mismatch at {base_url}: expected {expected}, got {observed:?}"
                    )));
                }
                if let Ok((200, ready)) = http_get_json(base_url, "/api/ready") {
                    if ready.get("ready").and_then(Value::as_bool) == Some(true) {
                        process.require_running(&milestone)?;
                        return Ok(health);
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(150));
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
    cmd.args(["serve", "--log-level", "info"])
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
        .env("HOME", sandbox_root);

    let mut process = EphemeralProcess::spawn(&mut cmd, sandbox_root, "tofu-server")?;
    let pid = process.child.id();
    let addr = process.announcement("listener", server_announcement, EPHEMERAL_STARTUP_TIMEOUT)?;
    let health = wait_for_http(
        &mut process,
        &format!("http://{addr}"),
        Instant::now() + EPHEMERAL_STARTUP_TIMEOUT,
    )?;
    Ok(EphemeralServer {
        process,
        addr,
        pid,
        boot_id: health
            .get("bootId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        binary_sha: health
            .pointer("/codeFingerprint/digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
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

    let boot1_checks_ok = smoke1_ok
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

    if !boot1_checks_ok {
        failure_stderr = boot1.stderr_tail();
    }
    let boot1_shutdown_error = boot1.stop_gracefully().err();
    let boot1_ok = boot1_checks_ok && boot1_shutdown_error.is_none();
    let mut boot2_shutdown_error = None;
    if boot1_ok && test_restart {
        if !json_output {
            eprintln!(
                "[verify-live] boot #1 passed ({url1}, bootId={}); starting restart continuity verification...",
                &boot1_id[..boot1_id.len().min(12)]
            );
        }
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
        boot2_shutdown_error = boot2.stop_gracefully().err();
        restart_ok &= boot2_shutdown_error.is_none();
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
            "shutdownError": boot1_shutdown_error,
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
                "shutdownError": boot2_shutdown_error,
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
            if let Some(error) = boot1_shutdown_error {
                eprintln!("boot #1 shutdown failed: {error}");
            }
            if let Some(error) = boot2_shutdown_error {
                eprintln!("boot #2 shutdown failed: {error}");
            }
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

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests_delivery::spawn_loopback_http;
    use super::*;

    fn fixture(root: &Path, body: &str) -> EphemeralProcess {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("printf 'final diagnostic' >&2\n{body}"));
        EphemeralProcess::spawn(&mut cmd, root, "fixture").unwrap()
    }

    fn idle_process(root: &Path) -> EphemeralProcess {
        // An open stdin pipe keeps the child alive without timing assumptions.
        EphemeralProcess::spawn(Command::new("cat").stdin(Stdio::piped()), root, "fixture").unwrap()
    }

    #[test]
    fn server_shutdown_rejects_a_child_that_exited_abnormally() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(dir.path(), "exit 23");
        assert_eq!(process.child.wait().unwrap().code(), Some(23));
        let server = EphemeralServer {
            pid: process.child.id(),
            process,
            addr: "127.0.0.1:1".parse().unwrap(),
            boot_id: "boot-1".into(),
            binary_sha: String::new(),
        };
        let result = server.stop_gracefully();
        let error = result.expect_err("a crash cannot certify graceful restart");
        assert!(error.contains("exit status: 23"), "{error}");
        assert!(error.contains("final diagnostic"), "{error}");
    }

    #[test]
    fn sigterm_timeout_reaps_the_fixture_and_fails_verification() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(
            dir.path(),
            r#"
trap '' TERM
echo 'tofu-server listening on http://127.0.0.1:1'
kill -STOP $$"#,
        );
        process
            .announcement("listener", server_announcement, EPHEMERAL_STARTUP_TIMEOUT)
            .unwrap();
        let error = process
            .stop_gracefully(Duration::ZERO, Duration::ZERO)
            .unwrap_err();
        assert!(
            error.contains("did not exit after SIGTERM") && error.contains("forced cleanup"),
            "{error}"
        );
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn clean_exit_requires_the_sigterm_and_stopped_events_without_a_stage_timeout() {
        let dir = tempfile::tempdir().unwrap();
        for (events, expected_error) in [
            ("", Some("without a completed SIGTERM shutdown event")),
            ("ts=1 level=INFO event=server.shutdown.signal signal=sigterm\nts=2 level=INFO event=server.stopped lifecycle=stopped timed_out_stages=execution", Some("timed-out shutdown stages")),
            ("ts=1 level=INFO event=server.shutdown.signal signal=sigterm\nts=2 level=INFO event=server.stopped lifecycle=stopped", None),
        ] {
            let mut process = fixture(dir.path(), &format!("printf '\\n%s\\n' '{events}' >&2"));
            assert!(process.child.wait().unwrap().success());
            let result = process.verify_server_shutdown();
            if let Some(expected) = expected_error {
                let error = result.unwrap_err();
                assert!(error.contains(expected), "{error}");
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn silent_child_hits_announcement_deadline_and_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = idle_process(dir.path());
        let error = process
            .announcement("storage.ready", storage_announcement, Duration::ZERO)
            .unwrap_err();
        assert!(
            error.contains("timed out waiting for storage.ready"),
            "{error}"
        );
        assert!(
            !error.contains("exited") && !error.contains("EOF"),
            "{error}"
        );
        assert!(error.contains("verifier requested termination"), "{error}");
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn live_storage_closing_stdout_is_not_an_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(dir.path(), "exec 1>&-\nkill -STOP $$");
        let error = process
            .announcement(
                "storage.ready",
                storage_announcement,
                EPHEMERAL_STARTUP_TIMEOUT,
            )
            .unwrap_err();
        assert!(error.contains("stdout EOF before storage.ready"), "{error}");
        assert!(!error.contains("exited"), "{error}");
        assert!(error.ends_with("final diagnostic"), "{error}");
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn storage_error_preserves_event_and_unterminated_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(
            dir.path(),
            r#"echo '{"type":"storage.error","detail":"bind failed"}'"#,
        );
        let error = process
            .announcement(
                "storage.ready",
                storage_announcement,
                EPHEMERAL_STARTUP_TIMEOUT,
            )
            .unwrap_err();
        assert!(error.contains("bind failed"), "{error}");
        assert!(error.ends_with("final diagnostic"), "{error}");
    }

    #[test]
    fn storage_ready_rejects_ports_that_would_wrap() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(
            dir.path(),
            r#"echo '{"type":"storage.ready","port":65537}'"#,
        );
        let error = process
            .announcement(
                "storage.ready",
                storage_announcement,
                EPHEMERAL_STARTUP_TIMEOUT,
            )
            .unwrap_err();
        assert!(error.contains("invalid storage.ready port"), "{error}");
    }

    #[test]
    fn read_error_does_not_masquerade_as_eof() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(dir.path(), r#"printf '\377\n'"#);
        let error = process
            .announcement("listener", server_announcement, EPHEMERAL_STARTUP_TIMEOUT)
            .unwrap_err();
        assert!(
            error.contains("read stdout") && !error.contains("EOF"),
            "{error}"
        );
        assert!(error.ends_with("final diagnostic"), "{error}");
    }

    #[test]
    fn valid_startup_ignores_unrelated_stdout_and_keeps_the_child_alive() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(
            dir.path(),
            r#"echo starting
echo '{"type":"storage.ready","port":65535}'
kill -STOP $$"#,
        );
        let port = process
            .announcement(
                "storage.ready",
                storage_announcement,
                EPHEMERAL_STARTUP_TIMEOUT,
            )
            .unwrap();
        assert_eq!(port, u16::MAX);
        assert!(process.child.try_wait().unwrap().is_none());
    }

    #[test]
    fn invalid_listener_retains_server_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = fixture(
            dir.path(),
            "echo 'tofu-server listening on http://bad'\nkill -STOP $$",
        );
        let error = process
            .announcement("listener", server_announcement, EPHEMERAL_STARTUP_TIMEOUT)
            .unwrap_err();
        assert!(
            error.contains("listener") && error.contains("bad"),
            "{error}"
        );
        assert!(error.ends_with("final diagnostic"), "{error}");
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn expired_http_deadline_distinguishes_a_dead_process_from_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut dead = fixture(dir.path(), "exit 23");
        dead.child.wait().unwrap();
        let url = "http://127.0.0.1:0";
        let error = wait_for_http(&mut dead, url, Instant::now()).unwrap_err();
        assert!(
            error.contains("exited before HTTP readiness") && error.contains("exit status: 23"),
            "{error}"
        );
        assert!(error.ends_with("final diagnostic"), "{error}");

        let mut live = idle_process(dir.path());
        let error = wait_for_http(&mut live, url, Instant::now()).unwrap_err();
        assert!(
            error.contains("timed out waiting for HTTP readiness"),
            "{error}"
        );
        assert!(live.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn http_readiness_belongs_to_the_child() {
        let dir = tempfile::tempdir().unwrap();
        for matching in [true, false] {
            let mut process = idle_process(dir.path());
            let pid = if matching {
                process.child.id()
            } else {
                std::process::id()
            };
            let health = json!({"ok": true, "pid": pid, "bootId": "boot-1"});
            let mut responses = vec![("200 OK", health.to_string())];
            if matching {
                responses.push(("200 OK", json!({"ready":true}).to_string()));
            }
            let (url, http) = spawn_loopback_http(responses);
            let result = wait_for_http(
                &mut process,
                &url,
                Instant::now() + EPHEMERAL_STARTUP_TIMEOUT,
            );
            let paths = http.join().unwrap();
            if matching {
                assert_eq!(paths, ["/api/health", "/api/ready"]);
                assert_eq!(result.unwrap(), health);
                assert!(process.child.try_wait().unwrap().is_none());
            } else {
                assert_eq!(paths, ["/api/health"]);
                let error = result.unwrap_err();
                assert!(error.contains("pid mismatch"), "{error}");
                assert!(process.child.try_wait().unwrap().is_some());
            }
        }
    }

    #[test]
    fn stderr_tail_reads_only_trailing_window_without_partial_leading_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("true");
        let mut process = EphemeralProcess::spawn(&mut cmd, dir.path(), "fixture").unwrap();
        assert!(process.child.wait().unwrap().success());

        let mut line_idx = 0usize;
        let mut total_bytes = 0usize;
        let target_bytes = STREAM_HASH_BUF_BYTES * 2 + 1024;
        let mut writer = std::io::BufWriter::new(process.stderr.as_file_mut());
        while total_bytes < target_bytes {
            // 30 bytes per line; `65536 % 30 == 16`, so seeking `End(-65536)` lands on the
            // second UTF-8 byte of `é` (offset 14) and must drop that partial leading line.
            let line = format!("entry-{line_idx:06}-é-abcdefghijklm\n");
            std::io::Write::write_all(&mut writer, line.as_bytes()).unwrap();
            total_bytes += line.len();
            line_idx += 1;
        }
        std::io::Write::flush(&mut writer).unwrap();
        drop(writer);

        let last_line = format!("entry-{:06}-é-abcdefghijklm", line_idx - 1);
        let tail = process.stderr_tail(usize::MAX);
        assert!(
            tail.len() <= STREAM_HASH_BUF_BYTES,
            "stderr_tail returned {} bytes, exceeding {STREAM_HASH_BUF_BYTES}",
            tail.len()
        );
        assert!(
            !tail.contains("entry-000000-"),
            "stderr_tail must not include lines before the trailing window"
        );
        assert!(
            !tail.contains('\u{FFFD}'),
            "stderr_tail leaked a split UTF-8 codepoint from a partial leading line"
        );
        assert!(tail.ends_with(&last_line), "missing final line");
        let first_line = tail.lines().next().unwrap_or("");
        assert_eq!(
            first_line.len(),
            last_line.len(),
            "leading partial line was not stripped: {first_line:?}"
        );
        assert!(
            first_line.starts_with("entry-") && first_line.ends_with("-abcdefghijklm"),
            "unexpected leading line: {first_line:?}"
        );
        let last_two = process.stderr_tail(2);
        let expected_two = format!("entry-{:06}-é-abcdefghijklm\n{last_line}", line_idx - 2);
        assert_eq!(last_two, expected_two);
    }
}
