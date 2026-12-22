#![cfg(unix)]
//! End-to-end Rust integration tests for the unified `tofu` binary:
//! loopback mock supervisor HTTP protocol parity, live health/doctor probes,
//! lock/storage-lease inspection, version inventory, log tailing, and
//! fail-closed standalone binary dispatch.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn write_fresh_frontend(project: &Path) {
    fs::create_dir_all(project.join("frontend/src")).unwrap();
    fs::create_dir_all(project.join("static/vite/assets")).unwrap();
    fs::write(
        project.join("frontend/authoring-inputs.json"),
        r#"{"configPaths":[],"sourceSuffixes":[],"entries":{"main":"frontend/src/main.ts"}}"#,
    )
    .unwrap();
    fs::write(project.join("frontend/src/main.ts"), "export {};\n").unwrap();
    fs::write(
        project.join("static/vite/assets/main.js"),
        "console.log(1);\n",
    )
    .unwrap();
    let digest = tofu_cli::frontend_artifact::authoring_digest(project).unwrap();
    fs::write(
        project.join("static/vite/manifest.json"),
        format!(
            r#"{{"frontend/src/main.ts":{{"isEntry":true,"file":"assets/main.js","tofuAuthoringSha256":"{digest}"}}}}"#
        ),
    )
    .unwrap();
}

fn tofu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tofu")
}

// Siblings take precedence over a project's target directory. Keep the
// workspace's compiled binaries out of fixture dispatch and inventory.
fn isolated_tofu_bin(project: &Path) -> PathBuf {
    let binary = project.join("tofu");
    copy_executable_fixture(Path::new(tofu_bin()), &binary);
    binary
}

// Author executables in a child so concurrent libtest forks cannot inherit
// a writable descriptor and keep the next exec from starting.
fn write_executable_fixture(path: &Path, script: &str, mode: u32) {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '%s' "$2" > "$1" && /bin/chmod "$3" "$1""#,
            "write-executable-fixture",
        ])
        .arg(path)
        .arg(script)
        .arg(format!("{mode:o}"))
        .status()
        .unwrap();
    assert!(
        status.success(),
        "write fixture {}: {status}",
        path.display()
    );
}

fn copy_executable_fixture(source: &Path, destination: &Path) {
    let status = Command::new("/bin/cp")
        .args(["--preserve=mode", "--"])
        .arg(source)
        .arg(destination)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "copy fixture {}: {status}",
        destination.display()
    );
}

#[test]
fn lifecycle_wrappers_delegate_to_native_control_and_fail_closed_without_it() {
    let temp = TempDir::new("native lifecycle");
    let project = temp.path().canonicalize().unwrap();
    fs::create_dir(project.join("scripts")).unwrap();
    fs::create_dir(project.join("deploy")).unwrap();
    fs::create_dir(project.join("bin")).unwrap();
    fs::create_dir(project.join("data")).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in [
        "scripts/native-lifecycle-cli.sh",
        "deploy/tofu_guard.sh",
        "restart_15000.sh",
        "stop.sh",
    ] {
        fs::copy(source.join(file), project.join(file)).unwrap();
    }

    let lock = project.join("data/.server.lock");
    fs::write(&lock, "").unwrap();
    let bash = fs::canonicalize("/bin/bash").unwrap();
    let run = |file: &str, args: &[&str]| {
        Command::new(&bash)
            .arg(project.join(file))
            .args(args)
            .current_dir(project.parent().unwrap())
            .env_clear()
            .env("PATH", project.join("bin"))
            .output()
            .unwrap()
    };
    for utility in ["dirname", "readlink", "cat"] {
        let binary = ["/usr/bin", "/bin"]
            .iter()
            .map(|dir| Path::new(dir).join(utility))
            .find(|path| path.is_file())
            .unwrap();
        std::os::unix::fs::symlink(binary, project.join("bin").join(utility)).unwrap();
    }

    for file in ["restart_15000.sh", "stop.sh", "deploy/tofu_guard.sh"] {
        assert!(run(file, &["--help"]).status.success());
        assert_eq!(run(file, &["--unrecognized"]).status.code(), Some(2));
        let missing = run(file, &[]);
        assert_eq!(missing.status.code(), Some(127), "{missing:?}");
        assert!(String::from_utf8_lossy(&missing.stderr).contains("make build-native"));
    }
    assert_eq!(fs::read(&lock).unwrap(), b"");

    let native = project.join("target/release/tofu");
    fs::create_dir_all(native.parent().unwrap()).unwrap();
    write_executable_fixture(
        &native,
        "#!/bin/bash\nprintf '%s\\n' \"$@\"\nexit 19\n",
        0o755,
    );
    for (file, action, args, tail) in [
        (
            "restart_15000.sh",
            "restart",
            &[][..],
            "--ensure\n--require-approval\n--source\nlegacy-restart_15000.sh\n--wait\n40\n",
        ),
        (
            "stop.sh",
            "stop",
            &["-y"][..],
            "--ensure\n--require-approval\n--source\nlegacy-stop.sh\n-y\n",
        ),
        (
            "deploy/tofu_guard.sh",
            "ensure",
            &["--once"][..],
            "--source\nlegacy-tofu_guard.sh\n",
        ),
        (
            "deploy/tofu_guard.sh",
            "install-recovery",
            &["--uninstall"][..],
            "--source\nlegacy-tofu_guard.sh\n--remove-legacy\n",
        ),
    ] {
        let result = run(file, args);
        assert_eq!(result.status.code(), Some(19), "{result:?}");
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            format!(
                "ctl\n{action}\n--project\n{}\n--check-inherited-env\n{tail}",
                project.display()
            )
        );
    }
}

#[test]
fn legacy_recovery_removal_preserves_other_cron_entries_and_read_failures() {
    let temp = TempDir::new("legacy recovery");
    let project = temp.path();
    let crontab = project.join("crontab");
    write_executable_fixture(
        &crontab,
        r#"#!/bin/bash
case "$1:$FIXTURE_MODE" in
  -l:ok) /bin/cat "$FIXTURE_CURRENT" ;;
  -l:empty) echo 'no crontab for fixture' >&2; exit 1 ;;
  -l:error) echo 'cannot read the crontab' >&2; exit 1 ;;
  -:*) /bin/cat > "$FIXTURE_WRITTEN" ;;
  *) exit 2 ;;
esac
"#,
        0o755,
    );
    let current = project.join("current");
    let written = project.join("written");
    let other = "@reboot /usr/local/bin/backup\n\n@reboot tofu ctl ensure # tofu_manager\n";
    fs::write(
        &current,
        format!("{other}* * * * * tofu_guard.sh --ensure # tofu_guard\n"),
    )
    .unwrap();
    let run = |mode: &str| {
        Command::new(tofu_bin())
            .args([
                "ctl",
                "install-recovery",
                "--remove-legacy",
                "--json",
                "--project",
            ])
            .arg(project)
            .env_clear()
            .env("PATH", project)
            .env("FIXTURE_MODE", mode)
            .env("FIXTURE_CURRENT", &current)
            .env("FIXTURE_WRITTEN", &written)
            .output()
            .unwrap()
    };
    assert_eq!(run("error").status.code(), Some(1));
    let empty = run("empty");
    assert!(empty.status.success(), "{empty:?}");
    assert!(!written.exists());

    let removed = run("ok");
    assert!(removed.status.success(), "{removed:?}");
    assert_eq!(fs::read_to_string(&written).unwrap(), other);
    fs::rename(&written, &current).unwrap();
    let retried = run("ok");
    assert!(retried.status.success(), "{retried:?}");
    assert!(!written.exists());
}

fn write_source_install_checkout(project: &Path) {
    for marker in [
        "Cargo.lock",
        "packages/tofu-cli/Cargo.toml",
        "packages/tofu-server/Cargo.toml",
        "packages/tofu-core-rs/Cargo.toml",
        "contracts/storage_v2.json",
    ] {
        let file = project.join(marker);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "").unwrap();
    }
    write_fresh_frontend(project);
}

#[test]
fn external_storage_install_and_preflight_require_no_local_engine() {
    let temp = TempDir::new("source-install-external");
    let project = temp.path();
    write_source_install_checkout(project);
    let connection = project.join("external.json");
    let document = json!({
        "format": "tofu.storage-connection/v2",
        "protocol": 2, "backend": "tofudb", "host": "127.0.0.1", "port": 1,
        "token": "f".repeat(32), "ownerId": 1, "tenantId": 1, "pid": 1, "processStartTime": 1,
        "projectPath": project, "dataDirectory": project.join("external-data"),
        "binarySha256": "a".repeat(64), "serviceId": "b".repeat(32),
        "searchProjectionDirectory": project.join("external-search"), "nativeFastpath": null,
    })
    .to_string();
    fs::write(&connection, &document).unwrap();
    fs::set_permissions(&connection, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(
        project.join(".env"),
        "TOFU_STORAGE_CONNECTION_FILE=external.json\nTOFUDB_BIN=missing-engine\n",
    )
    .unwrap();

    for args in [
        ["ctl", "prepare-frontend", "--parts", "storage-engine"].as_slice(),
        ["ctl", "prepare-frontend", "--parts", "all"].as_slice(),
        ["install", "source", "--no-launch"].as_slice(),
    ] {
        let result = Command::new(tofu_bin())
            .args(args)
            .arg("--project")
            .arg(project)
            .current_dir(project)
            .env_clear()
            .env("TOFU_DATA_LAYOUT", "intree")
            .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb")
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?}: {result:?}");
        assert!(!String::from_utf8_lossy(&result.stdout).contains("TOFU_ENGINE_DECISION"));
    }
    assert_eq!(fs::read_to_string(connection).unwrap(), document);
    assert!(!project.join("data/tofudb-authority").exists());
    assert!(!project.join("data/native-storage-connection.json").exists());
}

#[test]
fn source_install_checks_the_worker_port_and_storage_confirmed_by_start() {
    let fixture = TempDir::new("source-install-ready-worker");
    let project = fs::canonicalize(fixture.path()).unwrap();
    write_source_install_checkout(&project);
    fs::write(
        project.join("external.json"),
        json!({"port": 1, "ownerId": 1, "token": "a".repeat(32)}).to_string(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let serving_pid = 22222;
    let stop = Arc::new(AtomicBool::new(false));
    let worker = std::thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let Some(req) = read_http_request(&stream) else {
                            continue;
                        };
                        let (content_type, body) = if req.path == "/api/health" {
                            (
                                "application/json",
                                json!({
                                    "ok": true, "pid": serving_pid,
                                    "storage": {"ready": true, "backend": "tofudb"},
                                })
                                .to_string(),
                            )
                        } else {
                            ("text/html", "<html>Tofu</html>".to_owned())
                        };
                        let reply = format!(
                            "HTTP/1.0 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("worker listener: {err}"),
                }
            }
        }
    });
    let ready_pid = Arc::new(AtomicU64::new(11111));
    let ready_start_time = Arc::new(AtomicU64::new(0));
    let ready_storage_matches = Arc::new(AtomicBool::new(true));
    let supervisor = MockHttpServer::start({
        let project = project.clone();
        let ready_pid = Arc::clone(&ready_pid);
        let ready_start_time = Arc::clone(&ready_start_time);
        let ready_storage_matches = Arc::clone(&ready_storage_matches);
        let admitted_binding = Mutex::new(Value::Null);
        move |req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/health") => (200, json!({"ok": true, "projects": [project]})),
            ("POST", "/start-prepared") => {
                let binding = req.body["storageBindingSha256"].clone();
                assert_eq!(binding.as_str().unwrap().len(), 64);
                *admitted_binding.lock().unwrap() = binding;
                (200, json!({"ok": true, "observed": "starting"}))
            }
            ("GET", "/status") if req.query.get("probe").is_some_and(|probe| probe == "1") => {
                let binding = if ready_storage_matches.load(Ordering::SeqCst) {
                    admitted_binding.lock().unwrap().clone()
                } else {
                    json!("0".repeat(64))
                };
                (
                    200,
                    json!({
                        "ok": true, "projectPath": project, "observed": "running", "running": true,
                        "ready": true, "liveness": true, "storageReady": true,
                        "pid": ready_pid.load(Ordering::SeqCst), "port": port,
                        "processStartTime": ready_start_time.load(Ordering::SeqCst),
                        "workerStorageBindingSha256": binding,
                    }),
                )
            }
            ("GET", "/status") => (
                200,
                json!({
                    "ok": true, "projectPath": project, "running": true, "observed": "running",
                    "pid": serving_pid, "port": port,
                }),
            ),
            _ => (404, json!({"ok": false})),
        }
    });
    let install = |configured_port| {
        fs::write(
            project.join(".env"),
            format!("PORT={configured_port}\nTOFU_STORAGE_CONNECTION_FILE=external.json\n"),
        )
        .unwrap();
        Command::new(tofu_bin())
            .args(["install", "source", "--project"])
            .arg(&project)
            .current_dir(&project)
            .env_remove("PORT")
            .env("TOFU_DATA_LAYOUT", "intree")
            .env("HOME", project.join("install-home"))
            .env("TOFU_SUPERVISOR_HOST", "127.0.0.1")
            .env("TOFU_SUPERVISOR_PORT", supervisor.port.to_string())
            .output()
            .unwrap()
    };

    let mismatched = install(port);
    assert_eq!(mismatched.status.code(), Some(1), "{mismatched:?}");
    let text = String::from_utf8_lossy(&mismatched.stdout);
    assert!(text.contains("expected 11111"), "{text}");

    let (_socket, configured_port) = offline_port();
    ready_pid.store(serving_pid, Ordering::SeqCst);
    let on_reported_port = install(configured_port);
    ready_storage_matches.store(false, Ordering::SeqCst);
    let changed_storage = install(configured_port);
    ready_storage_matches.store(true, Ordering::SeqCst);
    ready_start_time.store(1, Ordering::SeqCst);
    let changed_worker = install(configured_port);
    ready_pid.store(0, Ordering::SeqCst);
    let missing_worker = install(configured_port);
    stop.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    assert!(on_reported_port.status.success(), "{on_reported_port:?}");
    assert_eq!(
        changed_storage.status.code(),
        Some(1),
        "{changed_storage:?}"
    );
    assert!(String::from_utf8_lossy(&changed_storage.stderr)
        .contains("could not verify the ready worker's storage selection"));
    assert_eq!(changed_worker.status.code(), Some(1), "{changed_worker:?}");
    assert!(String::from_utf8_lossy(&changed_worker.stdout)
        .contains("changed during runtime verification"));
    assert_eq!(missing_worker.status.code(), Some(1), "{missing_worker:?}");
    assert!(String::from_utf8_lossy(&missing_worker.stderr).contains("ready worker's PID and port"));
}

#[test]
fn source_install_auto_layout_uses_per_user_data_when_checkout_has_only_control_files() {
    let fixture = TempDir::new("source-install-auto-layout");
    let project = fixture.path();
    write_source_install_checkout(project);
    let intree = project.join("data");
    fs::create_dir(&intree).unwrap();
    fs::write(intree.join(".frontend-build.lock"), "").unwrap();
    fs::write(intree.join("server-manager-state.json"), "{}").unwrap();
    fs::write(intree.join(".tofu_guard_disabled"), "").unwrap();
    fs::create_dir_all(intree.join("releases/manager")).unwrap();
    let binary = project.join("tofu-db");
    write_executable_fixture(
        &binary,
        "#!/bin/sh\nset -eu\nmkdir -p \"$3\"\nprintf 'owned store' > \"$3/CONTROL\"\n",
        0o700,
    );
    let per_user = project.join("per-user");
    let command = Command::new(tofu_bin())
        .args(["install", "source", "--no-launch", "--project"])
        .arg(project)
        .env_clear()
        .env("XDG_DATA_HOME", &per_user)
        .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb")
        .env("TOFUDB_BIN", &binary)
        .output()
        .unwrap();
    assert!(command.status.success(), "{command:?}");
    assert!(!intree.join("tofudb-authority").exists());
    assert_eq!(
        fs::read(per_user.join("Tofu/data/tofudb-authority/CONTROL")).unwrap(),
        b"owned store"
    );
}

#[test]
fn source_install_keeps_the_project_storage_backend_when_the_shell_disagrees() {
    let fixture = TempDir::new("source-install-backend-precedence");
    let project = fixture.path();
    write_source_install_checkout(project);
    fs::write(
        project.join(".env"),
        "TOFU_PERSONAL_STORAGE_BACKEND=sqlite\nTOFU_DATA_LAYOUT=intree\n",
    )
    .unwrap();
    write_executable_fixture(
        &project.join("tofu-db"),
        "#!/bin/sh\nset -eu\nmkdir -p \"$3\"\nprintf 'wrong backend' > \"$3/CONTROL\"\n",
        0o700,
    );
    let output = Command::new(tofu_bin())
        .args(["install", "source", "--no-launch", "--project"])
        .arg(project)
        .env_clear()
        .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb")
        .env("TOFUDB_BIN", "tofu-db")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!project.join("data/tofudb-authority").exists());
}

#[test]
fn source_install_uses_project_engine_settings_and_forwarded_data_directory() {
    let fixture = TempDir::new("source-install-engine-precedence");
    let project = fixture.path();
    write_source_install_checkout(project);
    let caller = project.join("caller");
    fs::create_dir(&caller).unwrap();
    let engine = project.join("tofu-db");
    write_executable_fixture(
        &engine,
        "#!/bin/sh\nset -eu\nmkdir -p \"$3\"\nprintf 'selected engine' > \"$3/CONTROL\"\n",
        0o700,
    );
    let digest = tofu_manager::certification::sha256_file(&engine).unwrap();
    fs::write(
        project.join(".env"),
        format!(
            "TOFU_PERSONAL_STORAGE_BACKEND=tofudb\nTOFUDB_BIN=tofu-db\n\
             TOFUDB_EXPECTED_SHA256={digest}\nTOFU_DATA_DIR=project-default/data\n"
        ),
    )
    .unwrap();
    let output = Command::new(tofu_bin())
        .args(["install", "source", "--no-launch", "--project"])
        .arg(project)
        .current_dir(&caller)
        .env_clear()
        .env("TOFUDB_BIN", "missing/tofu-db")
        .env("TOFUDB_EXPECTED_SHA256", "0".repeat(64))
        .env("TOFU_DATA_DIR", "forwarded/data")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read(project.join("forwarded/data/tofudb-authority/CONTROL")).unwrap(),
        b"selected engine"
    );
    assert!(!project
        .join("project-default/data/tofudb-authority")
        .exists());
    assert!(!caller.join("forwarded/data/tofudb-authority").exists());
}

#[test]
fn source_install_preserves_an_initialized_empty_native_authority() {
    let temp = TempDir::new("source-install");
    let project = temp.path();
    write_source_install_checkout(project);
    let binary = project.join("tofu-db");
    let caller = project.join("other-directory");
    fs::create_dir(&caller).unwrap();
    write_executable_fixture(&caller.join("tofu-db"), "#!/bin/sh\nexit 7\n", 0o700);
    write_executable_fixture(
        &binary,
        r#"#!/bin/sh
set -eu
[ "$1" = init ] && [ "$2" = --data-dir ]
mkdir -p "$3"
[ ! -e "$3/CONTROL" ]
printf 'owned store' > "$3/CONTROL"
printf 'native' > "$3/store-format.v1"
: > "$3/active.wal"
"#,
        0o700,
    );
    let source = || {
        Command::new(tofu_bin())
            .args(["install", "source", "--no-launch", "--project"])
            .arg(project)
            .current_dir(&caller)
            .env_clear()
            .env("TOFU_DATA_LAYOUT", "intree")
            .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb")
            .env("TOFUDB_BIN", "tofu-db")
            .output()
            .unwrap()
    };
    for _ in 0..2 {
        let result = source();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let authority = project.join("data/tofudb-authority");
    let control = authority.join("CONTROL");
    let format = authority.join("store-format.v1");
    assert_eq!(fs::read(&control).unwrap(), b"owned store");
    assert!(!project.join("data/native-storage-connection.json").exists());

    // Authorities that predate the format watermark still have their own CONTROL.
    fs::rename(&format, project.join("saved-format")).unwrap();
    let legacy = source();
    assert!(
        legacy.status.success(),
        "{}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    assert_eq!(fs::read(&control).unwrap(), b"owned store");
    assert!(!format.exists());

    // A populated directory without CONTROL requires recovery, not initialization.
    let saved_control = project.join("saved-control");
    fs::rename(&control, &saved_control).unwrap();
    fs::write(authority.join("active.wal"), b"existing wal").unwrap();
    let incomplete = source();
    assert_eq!(incomplete.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&incomplete.stderr).contains("CONTROL file is missing"));
    assert_eq!(fs::read(&saved_control).unwrap(), b"owned store");
    assert_eq!(
        fs::read(authority.join("active.wal")).unwrap(),
        b"existing wal"
    );
    assert!(!control.exists());
    assert!(!format.exists());
}

#[test]
fn source_install_initializes_with_the_engine_published_by_preflight() {
    use tofu_manager::{certification, native_engine};

    let temp = TempDir::new("source-install-certified");
    let project = temp.path();
    write_source_install_checkout(project);
    let engine_source = project.join("packages/tofu-db");
    fs::create_dir_all(engine_source.join("src")).unwrap();
    fs::write(
        engine_source.join("Cargo.toml"),
        "[package]\nname = \"tofu-db\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(engine_source.join("src/lib.rs"), "").unwrap();
    for name in ["native_storage_connection_v2.json", "tofudb_ir_v1.json"] {
        fs::write(project.join("contracts").join(name), "{}").unwrap();
    }

    let installed = project.join("target/release/tofu-db");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    write_executable_fixture(&installed, "#!/bin/sh\nexit 7\n", 0o700);
    let previous = certification::sha256_file(&installed).unwrap();
    fs::write(
        project.join(".env"),
        format!("TOFUDB_EXPECTED_SHA256={previous}\n"),
    )
    .unwrap();

    let source = native_engine::source_fingerprint(project).unwrap().unwrap();
    let contract = native_engine::storage_contract_sha256(project).unwrap();
    let record = certification::record_directory(project, &source, &contract).unwrap();
    fs::create_dir_all(&record).unwrap();
    let candidate = record.join(certification::BINARY_NAME);
    write_executable_fixture(
        &candidate,
        &format!(
            r#"#!/bin/sh
case "$1" in
    --build-info) echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}"}}' ;;
    init) mkdir -p "$3"; printf 'certified store' > "$3/CONTROL" ;;
    "") echo tofu-db ;;
esac
"#
        ),
        0o700,
    );
    let digest = certification::sha256_file(&candidate).unwrap();
    fs::write(
        record.join(certification::RECORD_FILE),
        json!({
            "format": certification::RECORD_FORMAT,
            "source_sha256": source,
            "storage_contract_sha256": contract,
            "binary_sha256": digest,
            "verdict": "pass",
            "checks": certification::REQUIRED_CHECKS.map(|id| json!({"id":id,"verdict":"pass"})),
        })
        .to_string(),
    )
    .unwrap();

    let result = Command::new(tofu_bin())
        .args(["install", "source", "--no-launch", "--project"])
        .arg(project)
        .env_clear()
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(certification::sha256_file(&installed).unwrap(), digest);
    assert_eq!(
        tofu_manager::envpolicy::read_dotenv(&project.join(".env")).unwrap()
            ["TOFUDB_EXPECTED_SHA256"],
        digest
    );
    assert_eq!(
        fs::read(project.join("data/tofudb-authority/CONTROL")).unwrap(),
        b"certified store"
    );
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("tofu-cli-int-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn source_installer_refuses_an_incomplete_checkout_before_writing() {
    let scratch = TempDir::new("rust-installer-preflight");
    let checkout = scratch.path().join("workspace");
    for package in ["tofu-server", "tofu-manager"] {
        let directory = checkout.join("packages").join(package);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("Cargo.toml"), "").unwrap();
    }
    let installer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
    let output = Command::new("bash")
        .arg(installer)
        .arg("--dir")
        .arg(&checkout)
        .args([
            "--no-update",
            "--no-launch",
            "--non-interactive",
            "--result-json",
        ])
        .arg(scratch.path().join("result.json"))
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("complete native Tofu checkout"), "{stderr}");
    assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    assert_eq!(fs::read_dir(checkout).unwrap().count(), 1);
}

#[test]
fn source_installer_does_not_update_an_enclosing_git_repository() {
    fn git(directory: &Path, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(directory)
            .args(arguments)
            .env("GIT_ALLOW_PROTOCOL", "file")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    let scratch = TempDir::new("nested-source-install");
    let origin = scratch.path().join("origin");
    fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-b", "main"]);
    git(&origin, &["config", "user.name", "Installer Fixture"]);
    git(&origin, &["config", "user.email", "fixture@localhost"]);
    git(&origin, &["commit", "--allow-empty", "-m", "initial"]);
    git(scratch.path(), &["clone", "origin", "enclosing"]);
    let enclosing = scratch.path().join("enclosing");
    let original_revision = git(&enclosing, &["rev-parse", "HEAD"]);
    git(&origin, &["commit", "--allow-empty", "-m", "update"]);

    let selected = enclosing.join("exported-tofu");
    for marker in [
        "Cargo.lock",
        "packages/tofu-cli/Cargo.toml",
        "packages/tofu-server/Cargo.toml",
        "packages/tofu-core-rs/Cargo.toml",
        "contracts/storage_v2.json",
    ] {
        let path = selected.join(marker);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
    let bin = scratch.path().join("bin");
    let tofu = selected.join("target/release/tofu");
    fs::create_dir(&bin).unwrap();
    fs::create_dir_all(tofu.parent().unwrap()).unwrap();
    for (path, script) in [
        (
            bin.join("node"),
            "#!/bin/sh\nif [ \"$1\" = --version ]; then printf '%s\\n' \"$TOFU_TEST_NODE_VERSION\"; fi\nexit 0\n",
        ),
        (bin.join("npm"), "#!/bin/sh\nexit 1\n"),
        (bin.join("make"), "#!/bin/sh\n[ \"$1\" = build-native ]\n"),
        (
            tofu,
            "#!/bin/sh\n[ \"$1 $2 $3 $5\" = 'install source --project --no-launch' ]\n",
        ),
    ] {
        write_executable_fixture(&path, script, 0o700);
    }
    let original_path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&original_path)))
            .unwrap();
    let installer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
    let run = |version: &str| {
        Command::new("bash")
            .arg(&installer)
            .arg("--dir")
            .arg(&selected)
            .arg("--no-launch")
            .env("PATH", &path)
            .env("TOFU_TEST_NODE_VERSION", version)
            .env("GIT_ALLOW_PROTOCOL", "file")
            .output()
            .unwrap()
    };
    let prerelease = run("v22.12.0-rc.1");
    let stderr = String::from_utf8_lossy(&prerelease.stderr);
    assert_eq!(prerelease.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("found v22.12.0-rc.1"), "{stderr}");
    assert!(!selected.join("logs").exists());

    let output = run("v22.12.0");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(git(&enclosing, &["rev-parse", "HEAD"]), original_revision);
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    body: Value,
}

type Handler = Arc<dyn Fn(&RecordedRequest) -> (u16, Value) + Send + Sync>;

struct MockHttpServer {
    port: u16,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                if let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                    out.push(b);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_http_request(stream: &TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok()? == 0 {
        return None;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let raw_target = parts.next()?.to_owned();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
    };
    let (path, qs) = raw_target.split_once('?').unwrap_or((&raw_target, ""));
    let mut query = BTreeMap::new();
    for pair in qs.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    Some(RecordedRequest {
        method,
        path: path.to_owned(),
        query,
        body,
    })
}

impl MockHttpServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_bg = recorded.clone();
        let stop_bg = stop.clone();
        let handler: Handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Some(req) = read_http_request(&stream) {
                            let (status, payload) = handler(&req);
                            recorded_bg.lock().unwrap().push(req);
                            let body = payload.to_string();
                            let reply = format!(
                                "HTTP/1.0 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            recorded,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn offline_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

fn init_fake_project(dir: &Path) {
    fs::create_dir_all(dir.join("packages/tofu-server")).unwrap();
    fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(dir.join("packages/tofu-server/Cargo.toml"), "[package]\n").unwrap();
    fs::write(dir.join("stop.sh"), "#!/bin/sh\n").unwrap();
    fs::write(dir.join("VERSION"), "0.19.4\n").unwrap();
    fs::create_dir_all(dir.join("data")).unwrap();
    fs::create_dir_all(dir.join("logs")).unwrap();
    fs::write(dir.join("data/.keep"), b"").unwrap();
}

#[path = "../../tofu-manager/src/source_identity.rs"]
mod manager_source_identity;

fn init_fake_manager_source_checkout(dir: &Path) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let paths = manager_source_identity::inputs(&root).unwrap();
    for path in &paths {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(root.join(path), target).unwrap();
    }
    assert!(manager_source_identity::has_checkout(dir));
    manager_source_identity::fingerprint(dir, &paths).unwrap()
}

#[test]
fn ctl_lifecycle_actions_match_supervisor_protocol() {
    let project_dir = TempDir::new("ctl-proto");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let expected_fp = tofu_manager::fingerprint::supervisor_source_fingerprint(&canonical);
    let expected_fp_for_srv = expected_fp.clone();

    let server = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => (
            200,
            json!({
                "ok": true,
                "desired": "running",
                "observed": "running",
                "running": true,
                "liveness": true,
                "health": true,
                "ready": true,
                "pid": 4242,
                "port": 15432,
                "scheme": "http",
                "managerPid": 1111,
                "supervisorVersion": "0.3.0",
                "supervisorProtocolVersion": 1,
                "supervisorSourceFingerprint": expected_fp_for_srv,
            }),
        ),
        ("POST", "/start") => (
            200,
            json!({
                "ok": true,
                "observed": "running",
                "running": true,
                "liveness": true,
                "ready": true,
                "pid": 4242,
                "port": 15999,
                "alreadyRunning": false,
            }),
        ),
        ("POST", "/stop") => (200, json!({"ok": true, "message": "stopped cleanly"})),
        ("POST", "/restart") => (
            200,
            json!({
                "ok": true,
                "observed": "running",
                "running": true,
                "liveness": true,
                "ready": true,
                "pid": 5353,
                "port": 15432,
            }),
        ),
        ("POST", "/restart-deferred") => (
            202,
            json!({"ok": true, "accepted": true, "waitsForQuiescence": true, "maxWaitS": 3600.0}),
        ),
        ("POST", "/reload") => {
            let sent = req
                .body
                .get("expectedFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sent == expected_fp_for_srv {
                (
                    202,
                    json!({"ok": true, "reloading": true, "sourceFingerprint": sent}),
                )
            } else {
                (
                    409,
                    json!({
                        "ok": false,
                        "message": "Supervisor reload fingerprint does not match disk.",
                        "expectedFingerprint": sent,
                        "diskFingerprint": expected_fp_for_srv,
                    }),
                )
            }
        }
        _ => (404, json!({"ok": false, "error": "not found"})),
    });

    let port_str = server.port.to_string();
    let project_str = canonical.to_string_lossy().into_owned();

    // 1. status --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "status",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["managerOnline"], json!(true));
    assert_eq!(payload["ready"], json!(true));
    assert_eq!(payload["pid"], json!(4242));
    assert_eq!(payload["applicationUrl"], json!("http://localhost:15432"));

    // 2. start --json -- --port 15999
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "start",
            "--json",
            "--",
            "--port",
            "15999",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let start_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(start_json["ok"], json!(true));

    // 3. stop --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "stop",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stop_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stop_json["ok"], json!(true));
    assert_eq!(stop_json["message"], json!("stopped cleanly"));

    // 4. restart --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "restart",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let restart_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(restart_json["ok"], json!(true));
    assert_eq!(restart_json["pid"], json!(5353));

    // 5. restart --deferred --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "restart",
            "--deferred",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let deferred_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(deferred_json["accepted"], json!(true));

    // 6. reload --json (matching computed disk fingerprint)
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "reload",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let reload_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reload_json["ok"], json!(true));
    assert_eq!(reload_json["reloading"], json!(true));
    assert_eq!(reload_json["sourceFingerprint"], json!(expected_fp));

    // 7. reload --json with mismatched fingerprint -> HTTP 409, exit 1
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "reload",
            "--expected-fingerprint",
            "deadbeef",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let conflict_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(conflict_json["ok"], json!(false));
    assert_eq!(conflict_json["httpStatus"], json!(409));

    // Verify exact recorded wire protocol requests
    let reqs = server.requests();
    assert_eq!(reqs.len(), 7);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/status");
    assert_eq!(reqs[0].query.get("projectPath"), Some(&project_str));
    assert_eq!(reqs[0].query.get("probe").map(String::as_str), Some("1"));

    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, "/start");
    assert_eq!(reqs[1].body["projectPath"], json!(project_str));
    assert_eq!(reqs[1].body["source"], json!("tofu-ctl"));
    assert_eq!(reqs[1].body["serverArgs"], json!(["--port", "15999"]));
    assert!(reqs[1].body["serverEnv"].is_object());

    assert_eq!(reqs[2].method, "POST");
    assert_eq!(reqs[2].path, "/stop");
    assert_eq!(reqs[2].body["projectPath"], json!(project_str));

    assert_eq!(reqs[3].method, "POST");
    assert_eq!(reqs[3].path, "/restart");
    assert_eq!(reqs[3].body["projectPath"], json!(project_str));

    assert_eq!(reqs[4].method, "POST");
    assert_eq!(reqs[4].path, "/restart-deferred");
    assert!(reqs[4].body["requestedAt"].as_f64().is_some());

    assert_eq!(reqs[5].method, "POST");
    assert_eq!(reqs[5].path, "/reload");
    assert_eq!(reqs[5].body["expectedFingerprint"], json!(expected_fp));
}

#[test]
fn ctl_status_handles_offline_supervisor_and_403_allowlist_refusal() {
    let project_dir = TempDir::new("ctl-offline");
    init_fake_project(project_dir.path());
    let project_str = fs::canonicalize(project_dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (_supervisor, closed_port) = offline_port();
    let (_server, server_port) = offline_port();

    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "status",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed_port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("PORT", server_port.to_string())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["managerOnline"], json!(false));
    assert_eq!(payload["observed"], json!("stopped"));
    assert_eq!(payload["lastError"], json!("manager is not running"));
    assert_eq!(payload["storageLease"]["held"], json!(false));

    let refusing = MockHttpServer::start(|_| {
        (
            403,
            json!({"ok": false, "error": "projectPath not in allow-list"}),
        )
    });
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "status",
            "--project",
            &project_str,
            "--supervisor-port",
            &refusing.port.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let refused: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refused["ok"], json!(false));
    assert_eq!(refused["httpStatus"], json!(403));
}

#[test]
fn doctor_and_ctl_health_probe_live_endpoints_locks_and_binary_inventory() {
    let project_dir = TempDir::new("doctor");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let fp = tofu_manager::fingerprint::supervisor_source_fingerprint(&canonical);

    // Mock worker serving /api/health and /api/ready
    let worker = MockHttpServer::start(|req| match req.path.as_str() {
        "/api/health" => (
            200,
            json!({
                "ok": true,
                "version": "0.19.4",
                "bootId": "boot-abc12345",
                "pid": 9001,
                "storage": {"ready": true, "backend": "tofudb", "state": "ready", "pid": 9002},
            }),
        ),
        "/api/ready" => (
            200,
            json!({"ok": true, "ready": true, "pid": 9001, "state": "ready"}),
        ),
        _ => (404, json!({"ok": false})),
    });

    // Mock front-door serving /healthz
    let front_door = MockHttpServer::start(|req| match req.path.as_str() {
        "/healthz" => (200, json!({"ok": true, "service": "tofu-front-host"})),
        _ => (404, json!({"ok": false})),
    });

    let worker_port = worker.port;
    let fp_clone = fp.clone();
    let managed_data = canonical.join("managed/data");
    fs::create_dir_all(managed_data.join("tofudb-authority")).unwrap();
    fs::write(managed_data.join("tofudb-authority/CONTROL"), b"fixture").unwrap();
    fs::write(canonical.join("data/tofu.db"), b"unrelated SQLite").unwrap();
    let sql_bin = canonical.join("target/release/tofu-sql-authority");
    fs::create_dir_all(sql_bin.parent().unwrap()).unwrap();
    write_executable_fixture(
        &sql_bin,
        "#!/bin/sh\nprintf 'started' > \"${0%/*}/../../data/sql-authority-status-started\"\n",
        0o700,
    );
    let managed_data_for_status = managed_data.clone();
    let managed_project = canonical.clone();
    let supervisor = MockHttpServer::start(move |req| match req.path.as_str() {
        "/health" => (
            200,
            json!({
                "ok": true,
                "version": "0.3.0",
                "protocolVersion": 1,
                "managerPid": 7777,
                "implementation": "rust",
                "sourceFingerprint": fp_clone,
            }),
        ),
        "/status" => (
            200,
            json!({
                "ok": true,
                "desired": "running",
                "observed": "running",
                "running": true,
                "liveness": true,
                "ready": true,
                "pid": 9001,
                "port": worker_port,
                "projectPath": managed_project,
                "workerDataDir": managed_data_for_status,
                "serverEnv": {"TOFU_DATA_DIR": "managed/data"},
                "supervisorVersion": "0.3.0",
                "supervisorSourceFingerprint": fp_clone,
            }),
        ),
        _ => (404, json!({"ok": false})),
    });

    // Write a stale .server.lock (PID 999999999 is not alive) and an unheld storage lock
    fs::write(
        managed_data.join(".server.lock"),
        format!("999999999@{}\n", tofu_manager::procfs::hostname()),
    )
    .unwrap();
    fs::write(managed_data.join(".storage-sidecar.lock"), b"").unwrap();

    // 1. `tofu doctor --json`
    let isolated_tofu = isolated_tofu_bin(&canonical);
    let out = Command::new(&isolated_tofu)
        .args([
            "doctor",
            "--project",
            &project_str,
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--port",
            &worker.port.to_string(),
            "--front-port",
            &front_door.port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "doctor failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["healthy"], json!(true));
    assert_eq!(report["managerOnline"], json!(true));
    assert_eq!(report["workerDataDir"], json!(managed_data));
    assert_eq!(report["storageAuthority"]["detectedBackend"], "tofudb");
    assert_eq!(report["storageAuthority"]["sqlitePresent"], false);
    assert_eq!(
        report["storageAuthority"]["sqlAuthorityBinary"],
        json!(sql_bin)
    );
    assert!(report["storageAuthority"]["sqlAuthorityStatus"].is_null());
    assert!(!canonical.join("data/sql-authority-status-started").exists());
    assert_eq!(report["managerGeneration"]["current"], json!(true));
    assert_eq!(report["server"]["apiHealth"]["ok"], json!(true));
    assert_eq!(report["server"]["apiReady"]["ready"], json!(true));
    assert_eq!(report["server"]["healthz"]["ok"], json!(true));
    assert_eq!(
        report["server"]["healthz"]["service"],
        json!("tofu-front-host")
    );
    assert_eq!(report["lock"]["stale"], json!(true));
    assert_eq!(report["storageLease"]["held"], json!(false));

    let names: Vec<&str> = report["binaries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    for expected in [
        "tofu",
        "tofu-manager",
        "tofu-server",
        "tofu-sql-authority",
        "tofu-engine",
        "tofu-mcp-host",
        "tofu-project-cli",
        "tofu-node",
        "tofu-db",
        "tofu-fabric",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == json!("stale_server_lock")),
        "expected stale_server_lock warning in {:?}",
        report["findings"]
    );

    // 2. `tofu ctl health --json` against healthy server -> exit 0
    let out = Command::new(&isolated_tofu)
        .args([
            "ctl",
            "health",
            "--project",
            &project_str,
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--port",
            &worker.port.to_string(),
            "--front-port",
            &front_door.port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(out.status.success());
    let health_report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(health_report["mode"], json!("health"));
    assert_eq!(health_report["storageDataDir"], json!(managed_data));
    assert_eq!(health_report["healthy"], json!(true));
    assert_eq!(health_report["serverHealthy"], json!(true));

    // 3. `tofu ctl health --json` against degraded storage -> exit 1
    let degraded_worker = MockHttpServer::start(|_| {
        (
            200,
            json!({
                "ok": true,
                "storage": {"backend": "sqlite", "ready": false, "state": "fenced", "last_error": "lease held"}
            }),
        )
    });
    let (_socket, closed) = offline_port();
    let out = Command::new(&isolated_tofu)
        .args([
            "ctl",
            "health",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed.to_string(),
            "--port",
            &degraded_worker.port.to_string(),
            "--front-port",
            &closed.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let bad: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(bad["healthy"], json!(false));
    assert_eq!(
        bad["storageAuthority"]["sqlAuthorityStatus"]["backend"],
        "sqlite"
    );
    assert_eq!(
        bad["storageAuthority"]["sqlAuthorityStatus"]["ready"],
        false
    );
    assert!(!canonical.join("data/sql-authority-status-started").exists());
    assert!(bad["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"] == json!("storage_not_ready")));
}

#[test]
fn version_json_reports_root_version_and_inventory() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let expected_version = fs::read_to_string(repo_root.join("VERSION"))
        .unwrap()
        .trim()
        .to_owned();

    let out = Command::new(tofu_bin())
        .args([
            "version",
            "--project",
            &repo_root.to_string_lossy(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["binary"], json!("tofu"));
    assert_eq!(payload["crate"], json!("tofu-cli"));
    assert_eq!(payload["version"], json!(expected_version));
    assert_eq!(
        payload["supervisorProtocolVersion"],
        json!(tofu_manager::fingerprint::SUPERVISOR_PROTOCOL_VERSION)
    );
    assert!(payload["binariesTotal"].as_u64().unwrap() >= 10);
    assert!(payload["binariesFound"].as_u64().unwrap() >= 1);
}

#[test]
fn dispatch_fails_closed_when_missing_and_execs_when_present() {
    let scratch = TempDir::new("dispatch");
    init_fake_project(scratch.path());

    let isolated_tofu = isolated_tofu_bin(scratch.path());

    // Missing `tofu-fabric` in isolated PATH and temp project -> fail closed (exit 127).
    let missing = Command::new(&isolated_tofu)
        .args(["fabric", "status"])
        .current_dir(scratch.path())
        .env("TOFU_PROJECT_PATH", scratch.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(127));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("tofu fabric"), "{stderr}");
    assert!(stderr.contains("tofu-fabric"), "{stderr}");
    assert!(stderr.contains("packages/tofu-resource-fabric"), "{stderr}");

    // Place a mock `tofu-fabric` executable under `<project>/target/release/tofu-fabric`.
    let release_dir = scratch.path().join("target/release");
    fs::create_dir_all(&release_dir).unwrap();
    let fake_bin = release_dir.join("tofu-fabric");
    write_executable_fixture(
        &fake_bin,
        "#!/bin/sh\nprintf 'exec-ok:%s\\n' \"$*\"\n",
        0o755,
    );

    let dispatched = Command::new(&isolated_tofu)
        .args(["fabric", "alpha", "--beta"])
        .current_dir(scratch.path())
        .env("TOFU_PROJECT_PATH", scratch.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        dispatched.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dispatched.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&dispatched.stdout),
        "exec-ok:alpha --beta\n"
    );

    copy_executable_fixture(&fake_bin, &release_dir.join("tofu-project-cli"));
    let prepared = Command::new(&isolated_tofu)
        .args(["project", "prepare-folder", "folder with spaces"])
        .current_dir(scratch.path())
        .env("TOFU_PROJECT_PATH", scratch.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(prepared.status.success(), "{:?}", prepared.stderr);
    assert_eq!(
        prepared.stdout,
        b"exec-ok:prepare-folder folder with spaces\n"
    );
}

#[test]
fn ctl_logs_reads_bounded_tail_and_fails_closed_when_missing() {
    let project_dir = TempDir::new("logs");
    init_fake_project(project_dir.path());
    let mut text = String::new();
    for idx in 1..=25 {
        text.push_str(&format!("line-{idx}\n"));
    }
    fs::write(project_dir.path().join("logs/server-console.log"), text).unwrap();

    let (_socket, closed_port) = offline_port();
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "logs",
            "-n",
            "4",
            "--project",
            &project_dir.path().to_string_lossy(),
            "--supervisor-port",
            &closed_port.to_string(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "line-22\nline-23\nline-24\nline-25\n"
    );

    let missing_mgr = Command::new(tofu_bin())
        .args([
            "ctl",
            "logs",
            "--manager",
            "--project",
            &project_dir.path().to_string_lossy(),
            "--supervisor-port",
            &closed_port.to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(missing_mgr.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing_mgr.stderr).contains("No manager log exists yet"));
}

#[test]
fn ctl_start_wait_polls_until_ready_and_filters_forwarded_env() {
    let project_dir = TempDir::new("start-wait");
    init_fake_project(project_dir.path());
    fs::write(
        project_dir.path().join(".env"),
        "PORT=15888\nBIND_HOST=127.0.0.1\nDATABASE_URL=secret-do-not-forward\n",
    )
    .unwrap();
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();

    let poll_count = Arc::new(AtomicU64::new(0));
    let poll_count_srv = poll_count.clone();
    let allow_storage_ready = Arc::new(AtomicBool::new(true));
    let allow_storage_ready_srv = Arc::clone(&allow_storage_ready);
    let server = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/start") => (
            200,
            json!({
                "ok": true,
                "observed": "starting",
                "running": true,
                "liveness": false,
                "ready": false,
                "pid": 8080,
                "port": 15888,
            }),
        ),
        ("GET", "/status") => {
            let n = poll_count_srv.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (
                    200,
                    json!({
                        "ok": true,
                        "desired": "running",
                        "observed": "starting",
                        "running": true,
                        "liveness": false,
                        "ready": false,
                        "pid": 8080,
                        "port": 15888,
                    }),
                )
            } else {
                let storage_ready = n >= 2 && allow_storage_ready_srv.load(Ordering::SeqCst);
                (
                    200,
                    json!({
                        "ok": true,
                        "desired": "running",
                        "observed": "running",
                        "running": true,
                        "liveness": true,
                        "ready": true,
                        "storageReady": storage_ready,
                        "storageState": if storage_ready { "ready" } else { "unavailable" },
                        "storageError": if storage_ready { "" } else { "authority is still starting" },
                        "pid": 8080,
                        "port": 15888,
                        "scheme": "http",
                    }),
                )
            }
        }
        _ => (404, json!({"ok": false})),
    });

    let start = |wait| {
        Command::new(tofu_bin())
            .args([
                "ctl",
                "start",
                "--wait",
                wait,
                "--project",
                &project_str,
                "--supervisor-port",
                &server.port.to_string(),
                "--json",
            ])
            .env_remove("PORT")
            .env_remove("BIND_HOST")
            .output()
            .unwrap()
    };
    let out = start("5");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["ready"], json!(true));
    assert_eq!(payload["storageReady"], true);
    assert_eq!(payload["observed"], json!("running"));
    assert!(poll_count.load(Ordering::SeqCst) >= 3);

    allow_storage_ready.store(false, Ordering::SeqCst);
    let timed_out = start("0.5");
    assert_eq!(timed_out.status.code(), Some(1));
    let payload: Value = serde_json::from_slice(&timed_out.stdout).unwrap();
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["ready"], true);
    assert_eq!(payload["storageReady"], false);
    assert_eq!(payload["storageError"], "authority is still starting");

    let reqs = server.requests();
    let start_req = reqs.iter().find(|r| r.path == "/start").unwrap();
    assert_eq!(start_req.body["serverEnv"]["PORT"], json!("15888"));
    assert_eq!(start_req.body["serverEnv"]["BIND_HOST"], json!("127.0.0.1"));
    assert!(start_req.body["serverEnv"].get("DATABASE_URL").is_none());
}

#[test]
fn ctl_start_verifies_the_requested_listener_port() {
    let project = TempDir::new("start-native-listener");
    init_fake_project(project.path());
    let starting_new = Arc::new(AtomicBool::new(false));
    let omit_port = Arc::new(AtomicBool::new(false));
    let server = MockHttpServer::start({
        let starting_new = Arc::clone(&starting_new);
        let omit_port = Arc::clone(&omit_port);
        move |req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/start") if starting_new.load(Ordering::SeqCst) => (
                200,
                json!({"ok": true, "launcherPid": 8080, "observed": "starting"}),
            ),
            ("POST", "/start") => (
                200,
                json!({"ok": true, "alreadyRunning": true, "observed": "starting",
                             "launcherPid": 8080, "port": 15888}),
            ),
            ("GET", "/status") => {
                let mut status = json!({
                    "ok": true, "observed": "running", "running": true, "liveness": true,
                    "ready": true, "storageReady": true, "pid": 8081,
                });
                if !omit_port.load(Ordering::SeqCst) {
                    status["port"] = json!(15888);
                }
                (200, status)
            }
            _ => (404, json!({"ok": false})),
        }
    });
    let start = |options: &[&str], args: &[&str]| {
        Command::new(tofu_bin())
            .args(["ctl", "start", "--json", "--project"])
            .arg(project.path())
            .args(["--supervisor-port", &server.port.to_string()])
            .args(options)
            .arg("--")
            .args(args)
            .env_remove("TOFU_DATA_DIR")
            .env_remove("PORT")
            .env_remove("TOFU_TLS")
            .env_remove("TLS_CERTFILE")
            .env_remove("TLS_KEYFILE")
            .output()
            .unwrap()
    };

    let valid = ["--port", "15432", "--listen", "[::1]:15888", "--workers=1"];
    let output = start(&["--no-wait"], &valid);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["serverArgs"], json!(valid));

    for options in [&["--no-wait"][..], &["--wait", "2"][..]] {
        let output = start(options, &["--listen", "127.0.0.1:15999"]);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{result}");
        assert_eq!(result["ok"], false);
        assert_eq!(result["requestedPort"], 15999);
        assert_eq!(result["port"], 15888);
    }
    assert_eq!(
        server.requests().len(),
        3,
        "a known mismatch should finish before polling"
    );

    let output = start(&[], &["--listen", "127.0.0.1:0"]);
    assert_eq!(output.status.code(), Some(2));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(result["error"].as_str().unwrap().contains("fixed port"));
    assert_eq!(server.requests().len(), 3);

    starting_new.store(true, Ordering::SeqCst);
    let output = start(&["--wait", "2"], &["--port", "15999"]);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{result}");
    assert_eq!(result["requestedPort"], 15999);
    assert_eq!(result["port"], 15888);
    assert!(start(&["--wait", "2"], &["--port", "15888"])
        .status
        .success());

    omit_port.store(true, Ordering::SeqCst);
    let output = start(&["--wait", "2"], &["--port", "15888"]);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{result}");
    assert!(result["error"].as_str().unwrap().contains("did not report"));
    assert!(start(&["--no-wait"], &["--port", "15888"]).status.success());
}

#[test]
fn ctl_start_verifies_an_explicit_worker_data_directory() {
    let project = TempDir::new("start-data-directory");
    init_fake_project(project.path());
    let project_path = fs::canonicalize(project.path()).unwrap();
    let original = project_path.join("original/data");
    let requested = project_path.join("requested/data");
    fs::create_dir_all(&original).unwrap();
    let starting_new_worker = Arc::new(AtomicBool::new(false));
    let omit_directory = Arc::new(AtomicBool::new(false));
    let server = MockHttpServer::start({
        let original = original.clone();
        let starting_new_worker = Arc::clone(&starting_new_worker);
        let omit_directory = Arc::clone(&omit_directory);
        move |req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/start") if starting_new_worker.load(Ordering::SeqCst) => (
                200,
                json!({"ok": true, "launcherPid": 1001, "observed": "starting"}),
            ),
            ("POST", "/start") => (
                200,
                json!({
                    "ok": true, "alreadyRunning": true, "observed": "starting",
                    "workerDataDir": original, "launcherPid": 1001,
                }),
            ),
            ("GET", "/status") => {
                let mut status = json!({
                    "ok": true, "observed": "running", "running": true, "liveness": true,
                    "ready": true, "storageReady": true, "pid": 1002, "port": 15999,
                });
                if !omit_directory.load(Ordering::SeqCst) {
                    status["workerDataDir"] = json!(original);
                }
                (200, status)
            }
            _ => (404, json!({"ok": false})),
        }
    });
    let start = |args: &[&str], directory: Option<&str>| {
        let mut command = Command::new(tofu_bin());
        command
            .args(["ctl", "start", "--json", "--project"])
            .arg(&project_path)
            .args(["--supervisor-port", &server.port.to_string()])
            .args(args)
            .env_remove("TOFU_DATA_DIR");
        if let Some(directory) = directory {
            command.env("TOFU_DATA_DIR", directory);
        }
        let output = command.output().unwrap();
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), status)
    };

    for args in [&["--no-wait"][..], &["--wait", "2"][..]] {
        let (code, status) = start(args, Some("requested/data"));
        assert_eq!(code, Some(1), "{status}");
        assert_eq!(status["ok"], false);
        assert_eq!(status["workerDataDir"], json!(original));
        assert_eq!(status["requestedWorkerDataDir"], json!(requested));
    }
    assert_eq!(
        server.requests().len(),
        2,
        "known mismatches should finish before polling"
    );
    assert_eq!(start(&["--wait", "2"], None).0, Some(0));
    assert_eq!(start(&["--wait", "2"], Some("original/data")).0, Some(0));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(project_path.join("original"), project_path.join("alias"))
            .unwrap();
        assert_eq!(start(&["--wait", "2"], Some("alias/data")).0, Some(0));
    }

    starting_new_worker.store(true, Ordering::SeqCst);
    let (code, status) = start(&["--wait", "2"], Some("requested/data"));
    assert_eq!(code, Some(1), "{status}");
    assert_eq!(status["requestedWorkerDataDir"], json!(requested));
    assert_eq!(status["workerDataDir"], json!(original));

    omit_directory.store(true, Ordering::SeqCst);
    let (code, status) = start(&["--wait", "2"], Some("original/data"));
    assert_eq!(code, Some(1), "{status}");
    assert!(status["error"].as_str().unwrap().contains("did not report"));
    assert_eq!(start(&["--no-wait"], Some("original/data")).0, Some(0));
}

#[test]
fn ctl_restart_wait_follows_maintenance_through_worker_and_storage_readiness() {
    let project = TempDir::new("restart-maintenance");
    init_fake_project(project.path());
    let polls = Arc::new(AtomicU64::new(0));
    let server_polls = Arc::clone(&polls);
    let server = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/restart") => (
            200,
            json!({
                "ok": true, "observed": "maintenance", "waitingForMaintenance": true,
                "lastRestart": {"restartId": "restart:requested", "outcome": "deferred"},
            }),
        ),
        ("GET", "/status") => {
            assert_eq!(req.query["probe"], "1");
            let poll = server_polls.fetch_add(1, Ordering::SeqCst);
            let receipt = if poll == 0 {
                json!({"restartId": "restart:requested", "outcome": "deferred"})
            } else {
                json!({
                    "restartId": "restart:requested", "outcome": "spawned",
                    "workerPid": 2002, "workerProcessStartTime": 120,
                })
            };
            (
                200,
                json!({
                    "ok": true, "observed": "running", "running": true, "liveness": true,
                    "ready": true, "storageReady": poll != 1, "lastRestart": receipt,
                    "pid": if poll == 0 { 1001 } else { 2002 },
                    "processStartTime": if poll == 0 { 100 } else { 120 },
                    "port": 15999,
                }),
            )
        }
        _ => (404, json!({"ok": false})),
    });

    let restart = |timing: &[&str]| {
        Command::new(tofu_bin())
            .args(["ctl", "restart", "--json", "--project"])
            .arg(project.path())
            .args(["--supervisor-port", &server.port.to_string()])
            .args(timing)
            .env_remove("PORT")
            .env_remove("TOFU_DATA_DIR")
            .output()
            .unwrap()
    };
    let accepted = restart(&["--no-wait"]);
    let status: Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert!(accepted.status.success(), "{status}");
    assert_eq!(status["waitingForMaintenance"], true, "{status}");
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    let output = restart(&["--wait", "3"]);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{status}");
    assert_eq!(status["pid"], 2002, "{status}");
    assert_eq!(status["storageReady"], true);
    assert!(polls.load(Ordering::SeqCst) >= 3);
}

#[test]
fn ctl_restart_wait_rejects_unconfirmed_readiness() {
    let project = TempDir::new("restart-readiness-proof");
    init_fake_project(project.path());
    let requested_dir = project.path().join("requested/data");
    fs::create_dir_all(&requested_dir).unwrap();
    let requested_dir = fs::canonicalize(requested_dir).unwrap();
    let ready = json!({
        "ok": true, "observed": "running", "running": true, "liveness": true,
        "ready": true, "storageReady": true, "lastRestart": {
            "restartId": "restart:requested", "outcome": "spawned",
            "workerPid": 2002, "workerProcessStartTime": 120,
        },
        "pid": 2002, "processStartTime": 120, "port": 15999, "workerDataDir": requested_dir,
    });

    for (case, expected_error) in [
        ("unverified-storage", "storage"),
        ("superseded", "superseded"),
        ("reused-pid", "worker"),
        ("malformed-status", "worker"),
        ("missing-restart", "identity"),
        ("wrong-port", "Requested port"),
        ("wrong-directory", "Requested data directory"),
    ] {
        let mut report = ready.clone();
        match case {
            "unverified-storage" => report["storageReady"] = json!(false),
            "superseded" => report["lastRestart"]["restartId"] = json!("restart:other"),
            "reused-pid" => report["processStartTime"] = json!(125),
            "malformed-status" => report = json!("temporarily missing status"),
            "missing-restart" => {}
            "wrong-port" => report["port"] = json!(15888),
            "wrong-directory" => report["workerDataDir"] = json!(project.path().join("data")),
            _ => unreachable!(),
        }
        let server =
            MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/restart") if case == "missing-restart" => (200, json!({"ok": true})),
                ("POST", "/restart") => (
                    200,
                    json!({
                        "ok": true, "launcherPid": 2002,
                        "lastRestart": {
                            "restartId": "restart:requested", "outcome": "spawned",
                            "workerPid": 2002, "workerProcessStartTime": 120,
                        },
                    }),
                ),
                ("GET", "/status") => (200, report.clone()),
                _ => (404, json!({"ok": false})),
            });
        let output = Command::new(tofu_bin())
            .args(["ctl", "restart", "--json", "--wait", "1", "--project"])
            .arg(project.path())
            .args([
                "--supervisor-port",
                &server.port.to_string(),
                "--",
                "--port",
                "15999",
            ])
            .env("TOFU_DATA_DIR", &requested_dir)
            .env_remove("PORT")
            .output()
            .unwrap();
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{case}: {status}");
        assert_eq!(status["ok"], false);
        assert!(
            status["error"].as_str().unwrap().contains(expected_error),
            "{case}: {status}"
        );
    }
}

#[test]
fn ctl_start_wait_distinguishes_queued_maintenance_from_readiness() {
    let project = TempDir::new("start-maintenance");
    init_fake_project(project.path());
    let polls = Arc::new(AtomicU64::new(0));
    let release_lease = Arc::new(AtomicBool::new(false));
    let server = MockHttpServer::start({
        let polls = Arc::clone(&polls);
        let release_lease = Arc::clone(&release_lease);
        move |req| {
            let pending = json!({
                "ok": true, "desired": "running", "observed": "maintenance",
                "running": false, "storageLease": {"held": true, "kind": "offline_maintenance"}
            });
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/start") => {
                    let mut admitted = pending;
                    admitted["waitingForMaintenance"] = json!(true);
                    (200, admitted)
                }
                ("GET", "/status") => {
                    let n = polls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 || !release_lease.load(Ordering::SeqCst) {
                        return (200, pending);
                    }
                    (
                        200,
                        json!({
                            "ok": true, "observed": "running", "running": true,
                            "liveness": true, "ready": true, "storageReady": n >= 2
                        }),
                    )
                }
                _ => (404, json!({"ok": false})),
            }
        }
    });
    let start = |wait: &[&str]| {
        Command::new(tofu_bin())
            .args(["ctl", "start", "--json", "--project"])
            .arg(project.path())
            .args(["--supervisor-port", &server.port.to_string()])
            .args(wait)
            .output()
            .unwrap()
    };

    let queued = start(&["--no-wait"]);
    assert!(queued.status.success());
    let payload: Value = serde_json::from_slice(&queued.stdout).unwrap();
    assert_eq!(payload["waitingForMaintenance"], true);
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    let timed_out = start(&["--wait", "0.5"]);
    let payload: Value = serde_json::from_slice(&timed_out.stdout).unwrap();
    assert_eq!(timed_out.status.code(), Some(1), "{payload}");
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["observed"], "maintenance");
    assert_eq!(payload["waitingForMaintenance"], true);
    assert_eq!(payload["storageLease"]["kind"], "offline_maintenance");
    assert!(polls.load(Ordering::SeqCst) > 0);

    polls.store(0, Ordering::SeqCst);
    release_lease.store(true, Ordering::SeqCst);
    let resumed = start(&["--wait", "5"]);
    assert!(resumed.status.success(), "{resumed:?}");
    let payload: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(payload["ready"], true);
    assert_eq!(payload["storageReady"], true);
    assert!(polls.load(Ordering::SeqCst) >= 3);
}

#[test]
fn ctl_start_wait_rejects_readiness_after_its_deadline() {
    let project = TempDir::new("start-wait-deadline");
    init_fake_project(project.path());

    for slow_first_response in [true, false] {
        let polls = Arc::new(AtomicU64::new(0));
        let server = MockHttpServer::start({
            let polls = Arc::clone(&polls);
            move |req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/start") => (200, json!({"ok": true, "observed": "starting"})),
                ("GET", "/status") => {
                    let n = polls.fetch_add(1, Ordering::SeqCst);
                    if slow_first_response {
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    let ready = slow_first_response || n > 0;
                    (
                        200,
                        json!({
                            "ok": true, "observed": "running", "running": true,
                            "liveness": true, "ready": true, "storageReady": ready,
                            "storageError": if ready { "" } else { "authority is still starting" }
                        }),
                    )
                }
                _ => (404, json!({"ok": false})),
            }
        });
        let result = Command::new(tofu_bin())
            .args(["ctl", "start", "--wait", "0.2", "--json", "--project"])
            .arg(project.path())
            .args([
                "--supervisor-host",
                "127.0.0.1",
                "--supervisor-port",
                &server.port.to_string(),
            ])
            .output()
            .unwrap();
        let payload: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(result.status.code(), Some(1), "{payload}");
        assert_eq!(payload["ok"], false);
        if slow_first_response {
            assert_eq!(payload["observed"], "starting");
        } else {
            assert_eq!(payload["storageReady"], false);
            assert_eq!(payload["storageError"], "authority is still starting");
        }
        assert_eq!(polls.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn ctl_start_reports_a_launcher_or_scheduled_retry_without_claiming_readiness() {
    let project = TempDir::new("start-admission");
    init_fake_project(project.path());
    let retry_reason = "native storage authority is missing";
    for retrying in [false, true] {
        let server = MockHttpServer::start(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/start") => {
                    if retrying {
                        (
                            200,
                            json!({
                                "ok": true, "retrying": true, "launcherPid": null,
                                "message": format!("replacement start failed; the manager retries in 2s: {retry_reason}")
                            }),
                        )
                    } else {
                        (200, json!({"ok": true, "launcherPid": 8080}))
                    }
                }
                ("GET", "/status") => (503, json!({"ok": false})),
                _ => (404, json!({"ok": false})),
            }
        });
        let start = |args: &[&str]| {
            Command::new(tofu_bin())
                .args(["ctl", "start", "--project"])
                .arg(project.path())
                .args(["--supervisor-host", "127.0.0.1", "--supervisor-port"])
                .arg(server.port.to_string())
                .args(args)
                .output()
                .unwrap()
        };

        let accepted = start(&["--no-wait"]);
        assert!(accepted.status.success(), "{accepted:?}");
        let stdout = String::from_utf8_lossy(&accepted.stdout);
        assert!(stdout.contains("Tofu start accepted"), "{stdout}");
        if retrying {
            assert!(stdout.contains(retry_reason), "{stdout}");
            let expired = start(&["--wait", "0.2"]);
            assert_eq!(expired.status.code(), Some(1));
            let stderr = String::from_utf8_lossy(&expired.stderr);
            assert!(stderr.contains(retry_reason), "{stderr}");
        } else {
            assert!(stdout.contains("launcher PID 8080"), "{stdout}");
        }
    }
}

#[test]
fn ctl_start_wait_finishes_when_the_manager_confirms_the_start_was_stopped() {
    let project = TempDir::new("start-stopped");
    init_fake_project(project.path());
    let polls = Arc::new(AtomicU64::new(0));
    let server = MockHttpServer::start({
        let polls = Arc::clone(&polls);
        move |req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/start") => (200, json!({"ok": true, "launcherPid": 8080})),
            ("GET", "/status") => {
                let n = polls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (
                        200,
                        json!({
                            "ok": true, "desired": "stopped", "observed": "stopped", "running": false
                        }),
                    )
                } else {
                    (
                        200,
                        json!({
                            "ok": true, "desired": "running", "observed": "running", "running": true,
                            "pid": 9090, "liveness": true, "ready": true, "storageReady": true
                        }),
                    )
                }
            }
            _ => (404, json!({"ok": false})),
        }
    });
    let result = Command::new(tofu_bin())
        .args(["ctl", "start", "--wait", "3", "--json", "--project"])
        .arg(project.path())
        .args(["--supervisor-host", "127.0.0.1", "--supervisor-port"])
        .arg(server.port.to_string())
        .output()
        .unwrap();
    let payload: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result.status.code(), Some(1), "{payload}");
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["observed"], "stopped");
    assert_eq!(polls.load(Ordering::SeqCst), 1);
}

#[test]
fn help_and_human_output_and_invalid_cli_arguments() {
    let help = Command::new(tofu_bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("tofu"));
    assert!(help_text.contains("manager"));
    assert!(help_text.contains("ctl"));
    assert!(help_text.contains("doctor"));
    assert!(help_text.contains("sql-authority"));

    let ctl_help = Command::new(tofu_bin())
        .args(["ctl", "--help"])
        .output()
        .unwrap();
    assert!(ctl_help.status.success());
    assert!(String::from_utf8_lossy(&ctl_help.stdout).contains("reload"));

    let mgr_help = Command::new(tofu_bin())
        .args(["manager", "--help"])
        .output()
        .unwrap();
    assert!(mgr_help.status.success());

    let human_ver = Command::new(tofu_bin()).arg("version").output().unwrap();
    assert!(human_ver.status.success());
    assert!(String::from_utf8_lossy(&human_ver.stdout).contains("tofu "));

    let unknown = Command::new(tofu_bin())
        .arg("nonexistent-command")
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(2));

    let bad_port = Command::new(tofu_bin())
        .args(["ctl", "status", "--supervisor-port", "99999"])
        .output()
        .unwrap();
    assert_eq!(bad_port.status.code(), Some(2));
}

#[test]
fn ctl_ensure_checks_allowlist_and_reloads_stale_manager() {
    let project_dir = TempDir::new("ctl-ensure");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let expected_fp = tofu_manager::fingerprint::supervisor_source_fingerprint(&canonical);

    // 1. Foreign manager serving another project -> exit 2
    let foreign = MockHttpServer::start(|req| match req.path.as_str() {
        "/health" => (
            200,
            json!({"ok": true, "projects": ["/srv/other-tofu"], "managerPid": 99}),
        ),
        _ => (404, json!({"ok": false})),
    });
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "ensure",
            "--no-launch",
            "--project",
            &project_str,
            "--supervisor-port",
            &foreign.port.to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("/srv/other-tofu"));

    // 2. Stale fingerprint -> triggers POST /reload and waits for current generation
    let reloaded = Arc::new(AtomicBool::new(false));
    let reloaded_srv = reloaded.clone();
    let proj_srv = project_str.clone();
    let fp_srv = expected_fp.clone();
    let version_one_fingerprint = "1".repeat(64);
    let stale_mgr = MockHttpServer::start(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/health") => {
                let installed = reloaded_srv.load(Ordering::SeqCst);
                let fp = if installed {
                    fp_srv.as_str()
                } else {
                    &version_one_fingerprint
                };
                (
                    200,
                    json!({
                        "ok": true,
                        "projects": [proj_srv],
                        "managerPid": 321,
                        "implementation": "rust",
                        "protocolVersion": if installed { 2 } else { 1 },
                        "sourceFingerprint": fp,
                    }),
                )
            }
            ("POST", "/reload") => {
                if req.body["expectedFingerprint"] != version_one_fingerprint {
                    return (
                        409,
                        json!({"ok":false,"error":"The old manager requires its own disk fingerprint"}),
                    );
                }
                reloaded_srv.store(true, Ordering::SeqCst);
                (202, json!({"ok": true, "reloading": true}))
            }
            _ => (404, json!({"ok": false})),
        }
    });
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "ensure",
            "--project",
            &project_str,
            "--supervisor-port",
            &stale_mgr.port.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let health: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(health["sourceFingerprint"], json!(expected_fp));
    assert!(stale_mgr.requests().iter().any(|r| r.path == "/reload"));
}

#[test]
fn ctl_ensure_skips_reload_without_matching_candidate_and_reloads_once_built() {
    use std::os::unix::fs::PermissionsExt;

    let project_dir = TempDir::new("ctl-ensure-unbuilt");
    init_fake_project(project_dir.path());
    let expected_fp = init_fake_manager_source_checkout(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let old_fp = "2".repeat(64);
    assert_ne!(expected_fp, old_fp);

    // Install a stale published binary so disk candidates exist but none match expected_fp.
    let published_dir = canonical.join("data/releases/manager-current");
    fs::create_dir_all(&published_dir).unwrap();
    let published_bin = published_dir.join("tofu-manager");
    fs::write(
        &published_bin,
        format!("#!/bin/sh\nprintf '%s\\n' '{old_fp}'\n"),
    )
    .unwrap();
    fs::set_permissions(&published_bin, fs::Permissions::from_mode(0o700)).unwrap();

    let reloaded = Arc::new(AtomicBool::new(false));
    let reloaded_srv = reloaded.clone();
    let proj_srv = project_str.clone();
    let fp_srv = expected_fp.clone();
    let old_fp_srv = old_fp.clone();
    let mgr = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => {
            let fp = if reloaded_srv.load(Ordering::SeqCst) {
                fp_srv.as_str()
            } else {
                old_fp_srv.as_str()
            };
            (
                200,
                json!({
                    "ok": true,
                    "projects": [proj_srv],
                    "managerPid": 654,
                    "implementation": "rust",
                    "protocolVersion": 2,
                    "sourceFingerprint": fp,
                }),
            )
        }
        ("POST", "/reload") => {
            assert_eq!(req.body["expectedFingerprint"], json!(fp_srv));
            reloaded_srv.store(true, Ordering::SeqCst);
            (
                202,
                json!({"ok": true, "reloading": true, "sourceFingerprint": fp_srv}),
            )
        }
        _ => (404, json!({"ok": false})),
    });

    // 1. No candidate binary matches expected_fp: `ctl ensure` succeeds without
    //    spamming `POST /reload` (preventing the 60s 409 storm).
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "ensure",
            "--project",
            &project_str,
            "--supervisor-port",
            &mgr.port.to_string(),
            "--json",
        ])
        .env_remove("TOFU_MANAGER_BINARY")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let health: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(health["sourceFingerprint"], json!(old_fp));
    assert!(
        !mgr.requests().iter().any(|r| r.path == "/reload"),
        "ensure must not spam POST /reload when no matching candidate binary is built"
    );

    // 2. Once `target/release/tofu-manager` is built with expected_fp, `ctl ensure`
    //    immediately triggers POST /reload and waits for the refreshed generation.
    let target_release = canonical.join("target/release");
    fs::create_dir_all(&target_release).unwrap();
    let built_bin = target_release.join("tofu-manager");
    fs::write(
        &built_bin,
        format!("#!/bin/sh\nprintf '%s\\n' '{expected_fp}'\n"),
    )
    .unwrap();
    fs::set_permissions(&built_bin, fs::Permissions::from_mode(0o700)).unwrap();

    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "ensure",
            "--project",
            &project_str,
            "--supervisor-port",
            &mgr.port.to_string(),
            "--json",
        ])
        .env_remove("TOFU_MANAGER_BINARY")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let refreshed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refreshed["sourceFingerprint"], json!(expected_fp));
    assert_eq!(
        mgr.requests()
            .iter()
            .filter(|r| r.path == "/reload")
            .count(),
        1
    );
}

/// The measured 2026-12-13 22:16:03 reload: pid 3683 re-exec'd from `77887130`
/// onto a release build written 25.8s earlier, `/health` said `lastRefusal:
/// null`, and nothing anywhere named who asked. A build cannot ask by itself —
/// the only producer of a live reload is a `tofu` command — so the command must
/// name itself in the manager's closed requester set, with a requestId, and say
/// it on the operator's terminal too.
#[test]
fn ctl_ensure_names_itself_as_the_reload_requester() {
    use std::os::unix::fs::PermissionsExt;

    let project_dir = TempDir::new("ctl-ensure-requester");
    init_fake_project(project_dir.path());
    let expected_fp = init_fake_manager_source_checkout(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let old_fp = "3".repeat(64);
    assert_ne!(expected_fp, old_fp);

    // The serving manager is one generation behind the checkout, and a matching
    // release build already exists on disk: `ctl ensure` will promote it.
    let target_release = canonical.join("target/release");
    fs::create_dir_all(&target_release).unwrap();
    let built_bin = target_release.join("tofu-manager");
    fs::write(
        &built_bin,
        format!("#!/bin/sh\nprintf '%s\\n' '{expected_fp}'\n"),
    )
    .unwrap();
    fs::set_permissions(&built_bin, fs::Permissions::from_mode(0o700)).unwrap();

    let reloaded = Arc::new(AtomicBool::new(false));
    let reloaded_srv = reloaded.clone();
    let proj_srv = project_str.clone();
    let fp_srv = expected_fp.clone();
    let old_fp_srv = old_fp.clone();
    let mgr = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => {
            let fp = if reloaded_srv.load(Ordering::SeqCst) {
                fp_srv.as_str()
            } else {
                old_fp_srv.as_str()
            };
            (
                200,
                json!({
                    "ok": true,
                    "projects": [proj_srv],
                    "managerPid": 654,
                    "implementation": "rust",
                    "protocolVersion": 2,
                    "sourceFingerprint": fp,
                }),
            )
        }
        ("POST", "/reload") => {
            reloaded_srv.store(true, Ordering::SeqCst);
            (
                202,
                json!({"ok": true, "reloading": true, "sourceFingerprint": fp_srv}),
            )
        }
        _ => (404, json!({"ok": false})),
    });

    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "ensure",
            "--project",
            &project_str,
            "--supervisor-port",
            &mgr.port.to_string(),
            "--json",
        ])
        .env_remove("TOFU_MANAGER_BINARY")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reload = mgr
        .requests()
        .into_iter()
        .find(|request| request.path == "/reload")
        .expect("ensure must ask the manager before promoting built bytes");
    assert_eq!(
        reload.body["requestedBy"],
        json!("ctl_ensure"),
        "the implicit promotion must name itself in the closed set: {}",
        reload.body
    );
    let request_id = reload.body["requestId"].as_str().unwrap_or("");
    assert!(
        request_id.starts_with("ctl_ensure-"),
        "a reload must carry an id that names one request, got {request_id:?} in {}",
        reload.body
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("requestedBy=ctl_ensure"),
        "the terminal must say who promoted the bytes, not only the log: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ctl_install_recovery_dry_run_and_conflict_refusal() {
    let project_dir = TempDir::new("ctl-install-rec");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let fp = tofu_manager::fingerprint::supervisor_source_fingerprint(&canonical);

    let proj_srv = project_str.clone();
    let fp_srv = fp.clone();
    let conflict = Arc::new(AtomicBool::new(false));
    let conflict_srv = conflict.clone();
    let mgr = MockHttpServer::start(move |req| match req.path.as_str() {
        "/health" => (
            200,
            json!({"ok": true, "projects": [proj_srv], "managerPid": 707, "sourceFingerprint": fp_srv}),
        ),
        "/status" => {
            if conflict_srv.load(Ordering::SeqCst) {
                (
                    200,
                    json!({"ok": true, "observed": "conflict", "lastError": "external process on port"}),
                )
            } else {
                (
                    200,
                    json!({"ok": true, "observed": "running", "running": true, "ready": true}),
                )
            }
        }
        _ => (404, json!({"ok": false})),
    });

    // Dry-run succeeds and previews crontab lines
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "install-recovery",
            "--dry-run",
            "--project",
            &project_str,
            "--supervisor-port",
            &mgr.port.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["dryRun"], json!(true));
    assert!(payload["crontabPreview"]
        .as_str()
        .unwrap()
        .contains("# tofu_manager"));

    // Legacy `install` alias warns and delegates
    let legacy = Command::new(tofu_bin())
        .args([
            "ctl",
            "install",
            "--dry-run",
            "--project",
            &project_str,
            "--supervisor-port",
            &mgr.port.to_string(),
        ])
        .output()
        .unwrap();
    assert!(legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("install-recovery"));

    // Conflict refuses with exit 1
    conflict.store(true, Ordering::SeqCst);
    let refused = Command::new(tofu_bin())
        .args([
            "ctl",
            "install-recovery",
            "--dry-run",
            "--project",
            &project_str,
            "--supervisor-port",
            &mgr.port.to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("cannot take ownership safely"));
}

#[test]
fn ctl_login_url_handles_open_private_and_token_permissions() {
    let project_dir = TempDir::new("ctl-login");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    fs::write(canonical.join(".env"), "PORT=15432\nBIND_HOST=0.0.0.0\n").unwrap();

    // 1. Open mode on loopback needs no token
    let out = Command::new(tofu_bin())
        .args(["ctl", "login-url", "--project", &project_str])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("TOFU_AUTH_MODE", "open")
        .env_remove("PORT")
        .env_remove("TOFU_PUBLIC_URL")
        .env_remove("TOFU_PUBLISHED_PORT")
        .env_remove("TOFU_PUBLIC_HOST")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no login token is required"), "{stdout}");
    assert!(stdout.contains("http://localhost:15432"), "{stdout}");

    // 2. Private mode without token -> exit 1
    let missing = Command::new(tofu_bin())
        .args(["ctl", "login-url", "--project", &project_str])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("TOFU_AUTH_MODE", "private")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("No recoverable first-run token"));

    // 3. Broad permissions (0644) -> refused
    let cfg_dir = canonical.join("data/config");
    fs::create_dir_all(&cfg_dir).unwrap();
    let token_path = cfg_dir.join(".first_run_token");
    fs::write(&token_path, "tofu_admin_tok123456\n").unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
    let broad = Command::new(tofu_bin())
        .args(["ctl", "login-url", "--project", &project_str])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("TOFU_AUTH_MODE", "private")
        .output()
        .unwrap();
    assert_eq!(broad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&broad.stderr).contains("chmod 600"));

    // 4. Mode 0600 -> emits copyable URL
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    let ok = Command::new(tofu_bin())
        .args([
            "ctl",
            "login-url",
            "--project",
            &project_str,
            "--base-url",
            "https://tofu.example.com",
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("TOFU_AUTH_MODE", "private")
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let payload: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["tokenRequired"], json!(true));
    assert_eq!(
        payload["url"],
        json!("https://tofu.example.com/?token=tofu_admin_tok123456")
    );
}

#[test]
fn ctl_support_bundle_redacts_secrets_and_enforces_exclusive_write() {
    let project_dir = TempDir::new("ctl-bundle");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let (_socket, closed_port) = offline_port();

    fs::write(
        canonical.join(".env"),
        "PORT=15555\nLLM_API_KEY=sk-supersecretkey99999\n",
    )
    .unwrap();
    fs::write(
        canonical.join("logs/server-console.log"),
        "boot ok\nAuthorization: Bearer tofu_admin_secret777777\nnormal tail line\n",
    )
    .unwrap();

    let out_file = project_dir.path().join("bundle.json");
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "support-bundle",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed_port.to_string(),
            "--output",
            &out_file.to_string_lossy(),
            "--lines",
            "10",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read_to_string(&out_file).unwrap();
    assert!(!raw.contains("sk-supersecretkey99999"));
    assert!(!raw.contains("tofu_admin_secret777777"));
    let bundle: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(bundle["schema"], json!("tofu.support-bundle/v1"));
    assert_eq!(bundle["privacy"]["credentialsRedacted"], json!(true));
    assert!(bundle["logs"]["worker"]["content"]
        .as_str()
        .unwrap()
        .contains("normal tail line"));

    // Refuses overwrite with exit 2
    let dup = Command::new(tofu_bin())
        .args([
            "ctl",
            "support-bundle",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed_port.to_string(),
            "--output",
            &out_file.to_string_lossy(),
            "--no-logs",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert_eq!(dup.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&dup.stderr).contains("Refusing to overwrite"));
}

#[test]
fn ctl_approval_gate_and_option_validation_on_live_stop_and_restart() {
    let project_dir = TempDir::new("ctl-approval");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();

    let server = MockHttpServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => (
            200,
            json!({"ok": true, "running": true, "observed": "running", "ready": true, "pid": 4444, "port": 15000}),
        ),
        ("POST", "/stop") => (200, json!({"ok": true, "message": "stopped cleanly"})),
        ("POST", "/restart") => (
            200,
            json!({"ok": true, "running": true, "observed": "running", "liveness": true, "ready": true, "pid": 5555, "port": 15000}),
        ),
        _ => (404, json!({"ok": false})),
    });

    // 1. Invalid server option fails closed (exit 2) without contacting manager
    let bad_opt = Command::new(tofu_bin())
        .args([
            "ctl",
            "start",
            "--project",
            &project_str,
            "--supervisor-port",
            &server.port.to_string(),
            "--",
            "--port",
            "70000",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_opt.status.code(), Some(2));
    assert!(server.requests().is_empty());

    // 2. Non-interactive `stop -y --require-approval` against running worker -> exit 3 + pending request
    let blocked = Command::new(tofu_bin())
        .args([
            "ctl",
            "stop",
            "-y",
            "--require-approval",
            "--project",
            &project_str,
            "--supervisor-port",
            &server.port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env_remove("TOFU_LIFECYCLE_GATE_PASSED")
        .env_remove("TOFU_RESTART_GATE_PASSED")
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(3));
    let blocked_json: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(blocked_json["approvalRequired"], json!(true));
    assert!(blocked_json["requestId"].as_str().is_some());
    assert!(!server.requests().iter().any(|r| r.path == "/stop"));

    // 3. Environment handoff passes gate and records audited pass
    let allowed = Command::new(tofu_bin())
        .args([
            "ctl",
            "restart",
            "--require-approval",
            "--project",
            &project_str,
            "--supervisor-port",
            &server.port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("TOFU_RESTART_GATE_PASSED", "1")
        .output()
        .unwrap();
    assert!(
        allowed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert!(server.requests().iter().any(|r| r.path == "/restart"));

    // 4. --deploy-uncertified-engine non-interactive -> exit 2
    let uncert = Command::new(tofu_bin())
        .args([
            "ctl",
            "restart",
            "--deploy-uncertified-engine",
            "hotfix",
            "--project",
            &project_str,
            "--supervisor-port",
            &server.port.to_string(),
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert_eq!(uncert.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&uncert.stderr).contains("interactive terminal"));
}

#[test]
fn healthcheck_runtime_and_checkout_modes_end_to_end() {
    let project_dir = TempDir::new("hc-e2e");
    init_fake_project(project_dir.path());
    fs::write(
        project_dir.path().join("index.html"),
        "<!doctype html><html><body><script src=\"static/app.js\"></script></body></html>",
    )
    .unwrap();
    fs::create_dir_all(project_dir.path().join("static")).unwrap();
    fs::write(
        project_dir.path().join("static/app.js"),
        "console.log('ok');\n",
    )
    .unwrap();
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();

    // Custom HTTP server returning raw HTML on `/` and JSON on `/api/health`
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let managed_data = canonical.join("managed/data");
    fs::create_dir_all(&managed_data).unwrap();
    fs::write(
        managed_data.join(".server.lock"),
        format!("999999999@{}\n", tofu_manager::procfs::hostname()),
    )
    .unwrap();
    let managed_project = canonical.clone();
    let (_other_socket, other_port) = offline_port();
    let supervisor_matches = Arc::new(AtomicBool::new(true));
    let supervisor_matches_bg = Arc::clone(&supervisor_matches);
    let serving_pid = 8080;
    let supervisor_pid = Arc::new(AtomicU64::new(serving_pid));
    let supervisor_pid_bg = Arc::clone(&supervisor_pid);
    let supervisor = MockHttpServer::start(move |req| match req.path.as_str() {
        "/status" => (
            200,
            json!({
                "ok": true,
                "projectPath": managed_project,
                "running": supervisor_pid_bg.load(Ordering::SeqCst) > 0,
                "pid": supervisor_pid_bg.load(Ordering::SeqCst),
                "serverEnv": {"TOFU_DATA_DIR": "managed/data"},
                "port": if supervisor_matches_bg.load(Ordering::SeqCst) { port } else { other_port },
            }),
        ),
        _ => (404, json!({"ok": false})),
    });
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let storage_ok = Arc::new(AtomicBool::new(true));
    let storage_ok_bg = storage_ok.clone();
    let recover_after_health = Arc::new(AtomicBool::new(false));
    let recover_after_health_bg = Arc::clone(&recover_after_health);
    let private = Arc::new(AtomicBool::new(false));
    let private_bg = Arc::clone(&private);
    let publish_new_worker = Arc::new(AtomicBool::new(false));
    let publish_new_worker_bg = Arc::clone(&publish_new_worker);
    let supervisor_pid_for_health = Arc::clone(&supervisor_pid);
    let handle = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Some(req) = read_http_request(&stream) {
                        let (status, ct, body) = match req.path.as_str() {
                            "/api/health" => {
                                let ready = storage_ok_bg.load(Ordering::SeqCst);
                                if recover_after_health_bg.swap(false, Ordering::SeqCst) {
                                    storage_ok_bg.store(true, Ordering::SeqCst);
                                }
                                if publish_new_worker_bg.swap(false, Ordering::SeqCst) {
                                    supervisor_pid_for_health.store(serving_pid, Ordering::SeqCst);
                                }
                                let payload = json!({
                                    "ok": true,
                                    "pid": serving_pid,
                                    "version": "0.19.4",
                                    "bootId": "abc123def456",
                                    "storage": {
                                        "ready": ready,
                                        "backend": "tofudb",
                                        "state": if ready { "ready" } else { "restarting" },
                                        "pid": 42,
                                        "last_error": if ready { "" } else { "sidecar exited" },
                                    },
                                });
                                (200, "application/json", payload.to_string())
                            }
                            "/" if private_bg.load(Ordering::SeqCst) => {
                                (401, "text/html", "<html>Sign in required</html>".to_owned())
                            }
                            "/login" => {
                                (200, "text/html", "<html>Sign in to Tofu</html>".to_owned())
                            }
                            "/" => (
                                200,
                                "text/html",
                                "<html><head></head><body>tofu</body></html>".to_owned(),
                            ),
                            _ => (404, "application/json", "{\"ok\":false}".to_owned()),
                        };
                        let reply = format!(
                            "HTTP/1.0 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                        let _ = stream.flush();
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // 1. Healthy runtime probe -> exit 0
    let ok = Command::new(tofu_bin())
        .args([
            "healthcheck",
            "--runtime",
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--project",
            &project_str,
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("PORT", "0")
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let payload: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(payload["healthy"], json!(true));
    assert_eq!(payload["port"], json!(port));
    assert_eq!(payload["lock"]["stale"], true);
    assert_eq!(payload["storageReady"], json!(true));
    assert_eq!(payload["indexHtmlOk"], json!(true));

    let check_managed = |wait: &[&str]| {
        Command::new(tofu_bin())
            .args(["healthcheck", "--runtime", "--json", "--project"])
            .arg(&project_str)
            .args(["--supervisor-host", "127.0.0.1", "--supervisor-port"])
            .arg(supervisor.port.to_string())
            .args(wait)
            .env("TOFU_DATA_LAYOUT", "intree")
            .output()
            .unwrap()
    };
    supervisor_pid.store(7070, Ordering::SeqCst);
    let wrong_worker = check_managed(&[]);
    let payload: Value = serde_json::from_slice(&wrong_worker.stdout).unwrap();
    assert_eq!(wrong_worker.status.code(), Some(1), "{payload}");
    assert_eq!(payload["healthy"], false);
    assert!(payload["storageReady"].is_null());
    assert!(payload["error"].as_str().unwrap().contains("expected 7070"));

    supervisor_pid.store(0, Ordering::SeqCst);
    let no_worker = check_managed(&[]);
    let payload: Value = serde_json::from_slice(&no_worker.stdout).unwrap();
    assert_eq!(no_worker.status.code(), Some(1), "{payload}");
    assert!(payload["storageReady"].is_null());

    publish_new_worker.store(true, Ordering::SeqCst);
    let confirmed = check_managed(&["--wait", "3"]);
    assert!(confirmed.status.success(), "{confirmed:?}");
    let payload: Value = serde_json::from_slice(&confirmed.stdout).unwrap();
    assert_eq!(payload["storageReady"], true);

    supervisor_pid.store(7070, Ordering::SeqCst);
    supervisor_matches.store(false, Ordering::SeqCst);
    private.store(true, Ordering::SeqCst);
    let locked = Command::new(tofu_bin())
        .args([
            "healthcheck",
            "--runtime",
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--port",
            &port.to_string(),
            "--project",
            &project_str,
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(
        locked.status.success(),
        "{}",
        String::from_utf8_lossy(&locked.stdout)
    );
    let payload: Value = serde_json::from_slice(&locked.stdout).unwrap();
    assert_eq!(payload["indexHtmlOk"], true);
    assert_eq!(payload["port"], json!(port));
    assert_eq!(payload["lock"]["lockPresent"], false);

    // 2. Unhealthy storage -> exit 1
    storage_ok.store(false, Ordering::SeqCst);
    let bad = Command::new(tofu_bin())
        .args([
            "healthcheck",
            "--runtime",
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--port",
            &port.to_string(),
            "--project",
            &project_str,
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stdout).contains("storage sidecar NOT ready"));

    let probe_with_wait = |seconds| {
        Command::new(tofu_bin())
            .args([
                "healthcheck",
                "--runtime",
                "--supervisor-port",
                &supervisor.port.to_string(),
                "--port",
                &port.to_string(),
                "--project",
                &project_str,
                "--wait",
                seconds,
                "--json",
            ])
            .env("TOFU_DATA_LAYOUT", "intree")
            .output()
            .unwrap()
    };
    let expired = probe_with_wait("0.3");
    assert_eq!(expired.status.code(), Some(1));
    let payload: Value = serde_json::from_slice(&expired.stdout).unwrap();
    assert_eq!(payload["reachable"], true);
    assert_eq!(payload["storageReady"], false);
    assert_eq!(payload["storage"]["last_error"], "sidecar exited");

    recover_after_health.store(true, Ordering::SeqCst);
    let recovered = probe_with_wait("3");
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stdout)
    );
    let payload: Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(payload["reachable"], true);
    assert_eq!(payload["storageReady"], true);

    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(("127.0.0.1", port));
    let _ = handle.join();

    // 3. Checkout healthcheck mode -> exit 0 on clean tree, exit 1 on CDN leak
    let (_socket, closed) = offline_port();
    let checkout_ok = Command::new(tofu_bin())
        .args([
            "healthcheck",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed.to_string(),
            "--port",
            &closed.to_string(),
            "--front-port",
            &closed.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(
        checkout_ok.status.success(),
        "stdout={}",
        String::from_utf8_lossy(&checkout_ok.stdout)
    );
    let co_json: Value = serde_json::from_slice(&checkout_ok.stdout).unwrap();
    assert_eq!(co_json["healthy"], json!(true));
    assert_eq!(co_json["htmlAssets"]["ok"], json!(true));
    assert_eq!(co_json["cdnLeaks"]["ok"], json!(true));

    // Introduce CDN leak -> exit 1
    fs::write(
        canonical.join("index.html"),
        "<html><script src=\"https://unpkg.com/bad.js\"></script></html>",
    )
    .unwrap();
    let leak = Command::new(tofu_bin())
        .args([
            "healthcheck",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed.to_string(),
            "--port",
            &closed.to_string(),
            "--front-port",
            &closed.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert_eq!(leak.status.code(), Some(1));
    let leak_json: Value = serde_json::from_slice(&leak.stdout).unwrap();
    assert_eq!(leak_json["cdnLeaks"]["ok"], json!(false));
}

#[test]
fn bootstrap_cli_help_version_validation_and_busy_port_refusal() {
    let dir = TempDir::new("boot-cli");
    fs::write(dir.path().join("VERSION"), "0.20.0-test\n").unwrap();

    // --help exits 0 quickly
    let help = Command::new(tofu_bin())
        .args(["bootstrap", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("normal managed startup"));

    // --version prints Tofu <VERSION>
    let ver = Command::new(tofu_bin())
        .args([
            "bootstrap",
            "--project",
            &dir.path().to_string_lossy(),
            "--version",
        ])
        .output()
        .unwrap();
    assert!(ver.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ver.stdout).trim(),
        "Tofu 0.20.0-test"
    );

    // Server CLI options rejected with exit 2
    let bad_opt = Command::new(tofu_bin())
        .args(["bootstrap", "--port", "16000"])
        .output()
        .unwrap();
    assert_eq!(bad_opt.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_opt.stderr)
        .contains("server command-line options are not supported"));

    let retired = Command::new(tofu_bin())
        .args(["bootstrap", "--python=/unused/python3"])
        .output()
        .unwrap();
    assert_eq!(retired.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&retired.stderr).contains("--python was removed"));

    // Invalid PORT rejected with exit 2
    let bad_port = Command::new(tofu_bin())
        .args(["bootstrap", "--project", &dir.path().to_string_lossy()])
        .env("PORT", "not-a-port")
        .output()
        .unwrap();
    assert_eq!(bad_port.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_port.stderr).contains("Invalid startup configuration"));

    // Corrupt .env rejected with exit 2 without traceback
    fs::write(dir.path().join(".env"), b"PORT=15000\n\xff").unwrap();
    let bad_env = Command::new(tofu_bin())
        .args(["bootstrap", "--project", &dir.path().to_string_lossy()])
        .output()
        .unwrap();
    assert_eq!(bad_env.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_env.stderr).contains("Invalid project .env"));

    // Busy configured port refuses implicit shift (exit 1)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = listener.local_addr().unwrap().port();
    fs::write(
        dir.path().join(".env"),
        format!("BIND_HOST=127.0.0.1\nPORT={busy}\n"),
    )
    .unwrap();
    let busy_res = Command::new(tofu_bin())
        .args(["bootstrap", "--project", &dir.path().to_string_lossy()])
        .env_remove("PORT")
        .env_remove("BIND_HOST")
        .output()
        .unwrap();
    assert_eq!(busy_res.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&busy_res.stderr).contains("Refusing to switch ports implicitly")
    );
    drop(listener);
}

#[test]
fn bootstrap_starts_the_native_server_without_probing_a_python_interpreter() {
    let dir = TempDir::new("bootstrap-native-only");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fs::write(
        dir.path().join(".env"),
        format!("BIND_HOST=127.0.0.1\nPORT={port}\nTOFU_DATA_DIR=runtime/data\n"),
    )
    .unwrap();
    let server = dir.path().join("tofu-server");
    let interpreter = dir.path().join("python-probe");
    for (path, script) in [
        (
            &server,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > native-argv\nprintf '%s' \"$TOFU_DATA_DIR\" > native-data-dir\n",
        ),
        (
            &interpreter,
            "#!/bin/sh\nprintf probed > \"$TOFU_TEST_PYTHON_PROBE\"\n",
        ),
    ] {
        write_executable_fixture(path, script, 0o700);
    }
    fs::write(
        dir.path().join(".tofu_env.json"),
        json!({"python": interpreter}).to_string(),
    )
    .unwrap();

    let output = Command::new(tofu_bin())
        .args(["bootstrap", "--project"])
        .arg(dir.path())
        .env_remove("PORT")
        .env_remove("BIND_HOST")
        .env_remove("TOFU_DATA_DIR")
        .env("TOFU_SERVER_BINARY", &server)
        .env(
            "TOFU_TEST_PYTHON_PROBE",
            dir.path().join("python-was-invoked"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let argv = fs::read_to_string(dir.path().join("native-argv")).unwrap();
    assert_eq!(argv, format!("serve\n--listen\n127.0.0.1:{port}\n"));
    assert_eq!(
        fs::read_to_string(dir.path().join("native-data-dir")).unwrap(),
        dir.path()
            .canonicalize()
            .unwrap()
            .join("runtime/data")
            .to_string_lossy()
    );
    assert!(!dir.path().join("python-was-invoked").exists());
}

#[test]
fn bootstrap_reports_the_native_failure_and_restarts_with_saved_config() {
    struct BootstrapChild(std::process::Child);
    impl BootstrapChild {
        fn exit_code(&mut self) -> Option<i32> {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    return status.code();
                }
                assert!(Instant::now() < deadline, "bootstrap did not exit");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    impl Drop for BootstrapChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = TempDir::new("bootstrap-native-failure");
    let endpoint = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let port = endpoint.port();
    let secret = "private-bootstrap-credential";
    fs::write(
        dir.path().join(".env"),
        format!(
            "BIND_HOST=127.0.0.1\nPORT={port}\nLLM_API_KEY={secret}\nTOFU_DATA_DIR=runtime/data\n"
        ),
    )
    .unwrap();
    let templates = dir.path().join("runtime/data/config/provider_templates");
    fs::create_dir_all(&templates).unwrap();
    fs::write(
        templates.join("fixture.json"),
        r#"{"key":"recovery-provider-fixture","models":[{"model_id":"fixture"}]}"#,
    )
    .unwrap();
    let server = dir.path().join("tofu-server");
    write_executable_fixture(
        &server,
        r#"#!/bin/sh
if [ "$LLM_API_KEYS" = "new-bootstrap-key" ] && [ "$LLM_MODEL" = "fixture-model" ]; then
  exit 0
fi
printf 'startup fixture: %s\n' "$LLM_API_KEY" >&2
exit 47
"#,
        0o700,
    );
    let start = || {
        BootstrapChild(
            Command::new(tofu_bin())
                .args(["bootstrap", "--project"])
                .arg(dir.path())
                .env_remove("PORT")
                .env_remove("BIND_HOST")
                .env_remove("LLM_API_KEY")
                .env_remove("LLM_API_KEYS")
                .env_remove("LLM_MODEL")
                .env_remove("TOFU_DATA_DIR")
                .env_remove("TOFU_DATA_LAYOUT")
                .env_remove("XDG_DATA_HOME")
                .env("HOME", dir.path())
                .env("TOFU_SERVER_BINARY", &server)
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let status_request = |request: &str| -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(&endpoint, Duration::from_millis(100))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(request.as_bytes())?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    };
    let events_request =
        format!("GET /bootstrap/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    let read_events = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // The launcher briefly listens on this port during its preflight check.
            // Wait for the HTTP status stream itself before sending a config write.
            if let Ok(response) = status_request(&events_request) {
                if response.starts_with("HTTP/1.1 200") {
                    break response;
                }
            }
            assert!(Instant::now() < deadline, "status page unavailable");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let mut failed = start();
    let events = read_events();
    assert!(events.contains("event: done"), "{events}");
    assert!(
        events.contains("tofu-server exited with code 47"),
        "{events}"
    );
    assert!(events.contains("tofu doctor"), "{events}");
    assert!(events.contains("startup fixture: [redacted]"), "{events}");
    assert!(!events.contains(secret));
    let response = status_request(&format!(
        "GET /bootstrap/provider-templates HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    ))
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("recovery-provider-fixture"), "{response}");
    assert_eq!(
        unsafe { libc::kill(failed.0.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    assert_eq!(failed.exit_code(), Some(47));

    let mut restarted = start();
    read_events();
    let body = r#"{"api_key":"new-bootstrap-key","model":"fixture-model"}"#;
    let response = status_request(&format!(
        "POST /bootstrap/save-config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ))
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains(r#""ok":true"#), "{response}");
    assert_eq!(restarted.exit_code(), Some(0));
}

#[test]
fn install_exec_and_retired_python_install_subcommands() {
    let dir = TempDir::new("install-e2e");

    // Retired Python subcommands fail closed with exit code 2
    for args in [
        vec!["install", "validate-pkgs", "--project"],
        vec!["install", "tx", "commit", "--root"],
    ] {
        let out = Command::new(tofu_bin())
            .args(&args)
            .arg(dir.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Python runtime was retired"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // install exec redacts secrets and enforces wall-clock timeout
    let redacted = Command::new(tofu_bin())
        .args([
            "install",
            "exec",
            "--timeout",
            "5",
            "--",
            "sh",
            "-c",
            "echo https://u:pass@example.test/?token=tok123 && echo $LLM_API_KEY",
        ])
        .env("LLM_API_KEY", "super-secret-xyz")
        .output()
        .unwrap();
    assert!(redacted.status.success());
    let out = String::from_utf8_lossy(&redacted.stdout);
    assert!(!out.contains("pass"));
    assert!(!out.contains("tok123"));
    assert!(!out.contains("super-secret-xyz"));
    assert!(out.contains("[redacted]"));
}

#[test]
fn retired_python_install_and_repair_commands_fail_closed_without_spawning_python() {
    let dir = TempDir::new("retired-python-cli");
    let marker = dir.path().join("python-was-invoked");
    let fake_python = dir.path().join("fake-python");
    write_executable_fixture(
        &fake_python,
        &format!("#!/bin/sh\nprintf invoked > '{}'\n", marker.display()),
        0o755,
    );
    let py = fake_python.to_string_lossy().into_owned();
    let project = dir.path().to_string_lossy().into_owned();

    let cases: Vec<Vec<&str>> = vec![
        vec![
            "install",
            "pip",
            "--project",
            &project,
            "--python",
            &py,
            "requests",
        ],
        vec![
            "install",
            "conda-deps",
            "--project",
            &project,
            "--python",
            &py,
        ],
        vec![
            "install",
            "requirements",
            "--project",
            &project,
            "--python",
            &py,
        ],
        vec!["install", "mypyc", "--project", &project, "--python", &py],
        vec!["install", "wheels", "identity", &py],
        vec![
            "install",
            "artifacts",
            "prepare-search",
            "--root",
            &project,
            "--python",
            &py,
        ],
        vec!["install", "deps-json"],
        vec!["repair", "--repair", "--project", &project, "--python", &py],
    ];

    for argv in cases {
        let out = Command::new(tofu_bin()).args(&argv).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {argv:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Python runtime was retired"),
            "missing retirement notice for {argv:?}: {stderr}"
        );
        assert!(
            stderr.contains("tofu install source") && stderr.contains("install.sh"),
            "missing native install hint for {argv:?}: {stderr}"
        );
    }

    assert!(
        !marker.exists(),
        "retired CLI subcommands must never spawn Python"
    );
}

#[test]
fn status_page_cli_enforces_security_and_writes_private_dotenv() {
    let dir = TempDir::new("status-page-cli");
    let mut child = Command::new(tofu_bin())
        .args([
            "status-page",
            "--project",
            &dir.path().to_string_lossy(),
            "--host",
            "0.0.0.0",
            "--port",
            "0",
            "--skip-discovery",
            "--empty-templates",
            "--print-ready",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut ready_line = String::new();
    reader.read_line(&mut ready_line).unwrap();
    let ready: Value = serde_json::from_str(&ready_line).unwrap();
    assert_eq!(ready["host"], json!("127.0.0.1"));
    let port = ready["port"].as_u64().unwrap() as u16;

    // Cross-origin POST denied (403)
    let mut s1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let req1 = format!(
        "POST /bootstrap/save-config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.test\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n{{\"api_key\":\"ok\"}}"
    );
    s1.write_all(req1.as_bytes()).unwrap();
    let mut r1 = String::new();
    let _ = s1.read_to_string(&mut r1);
    assert!(r1.starts_with("HTTP/1.1 403"), "{r1}");

    // Same-origin valid POST writes 0600 .env
    let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let body = r#"{"api_key":"rust-key","model":"gpt-test"}"#;
    let req2 = format!(
        "POST /bootstrap/save-config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s2.write_all(req2.as_bytes()).unwrap();
    let mut r2 = String::new();
    let _ = s2.read_to_string(&mut r2);
    assert!(r2.starts_with("HTTP/1.1 200"), "{r2}");
    let env_path = dir.path().join(".env");
    assert_eq!(
        fs::metadata(&env_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let content = fs::read_to_string(&env_path).unwrap();
    assert!(content.contains("LLM_API_KEYS=rust-key"));
    assert!(content.contains("LLM_MODEL=gpt-test"));

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn packaged_storage_preflight_checks_features_of_the_selected_data_root() {
    let dir = TempDir::new("packaged-storage-features");
    let project = dir.path();
    fs::create_dir(project.join("data")).unwrap();
    fs::create_dir(project.join("bin")).unwrap();
    let data_dir = project.join("custom-runtime/data");
    let marker = data_dir.join("tofudb-authority/blocks-overflow");
    fs::create_dir_all(&marker).unwrap();
    let source = "a".repeat(64);
    let engine = project.join("bin/tofu-db");
    write_executable_fixture(
        &engine,
        &format!(
            "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
        ),
        0o700,
    );

    let prepare = || {
        Command::new(tofu_bin())
            .args([
                "ctl",
                "prepare-frontend",
                "--parts",
                "storage-engine",
                "--project",
            ])
            .arg(project)
            .env_clear()
            .env("TOFU_DATA_DIR", &data_dir)
            .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb")
            .output()
            .unwrap()
    };
    let result = prepare();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains("loose-overflow-v1"), "{error}");
    assert!(error.contains(marker.to_str().unwrap()), "{error}");
    write_executable_fixture(
        &engine,
        &format!(
            "#!/bin/sh\necho '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\",\"store_features\":[\"loose-overflow-v1\"]}}'\n"
        ),
        0o700,
    );
    let compatible = prepare();
    assert!(compatible.status.success(), "{compatible:?}");
    assert!(String::from_utf8_lossy(&compatible.stdout).contains(r#""decision":"current""#));
}

#[test]
fn manager_storage_preflight_keeps_the_environment_selected_before_spawn() {
    use tofu_manager::{
        certification::sha256_file,
        envpolicy::Env,
        preparation::{run_frontend_preflight, Parts},
    };

    let fixture = TempDir::new("manager-preflight-environment");
    let project = fixture.path();
    let data = project.join("data");
    fs::create_dir(&data).unwrap();
    let engine = project.join("tofu-db");
    let source = "a".repeat(64);
    write_executable_fixture(
        &engine,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
        ),
        0o700,
    );
    fs::write(project.join(".env"), "TOFU_DATA_LAYOUT=intree\n").unwrap();
    let wrapper = project.join("preflight-tofu");
    write_executable_fixture(
        &wrapper,
        "#!/bin/sh\nset -eu\n\
         printf 'TOFU_STORAGE_CONNECTION_FILE=external.json\\n' >> .env\n\
         printf 'TOFUDB_EXPECTED_SHA256=%064d\\n' 0 >> .env\n\
         exec \"$TOFU_TEST_REAL_CLI\" \"$@\"\n",
        0o700,
    );
    let mut env = Env::from([
        (
            "TOFU_CLI_BINARY".into(),
            wrapper.to_string_lossy().into_owned(),
        ),
        ("TOFU_TEST_REAL_CLI".into(), tofu_bin().into()),
        ("TOFU_DATA_DIR".into(), data.to_string_lossy().into_owned()),
        ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into()),
        ("TOFUDB_BIN".into(), engine.to_string_lossy().into_owned()),
    ]);

    let result = run_frontend_preflight(
        project,
        project,
        &mut env,
        "test",
        Parts::StorageEngine,
        None,
    );
    assert!(result.ready, "{}", result.error);
    assert_eq!(
        result.engine_decision.get("deployedBinarySha256"),
        Some(&json!(sha256_file(&engine).unwrap())),
        "the manager selected local TofuDB before the external slot was written"
    );
    assert!(!env.contains_key("TOFUDB_EXPECTED_SHA256"));

    let standalone = Command::new(tofu_bin())
        .args([
            "ctl",
            "prepare-frontend",
            "--parts",
            "storage-engine",
            "--project",
        ])
        .arg(project)
        .env_clear()
        .output()
        .unwrap();
    assert!(standalone.status.success(), "{standalone:?}");
    assert!(String::from_utf8_lossy(&standalone.stdout)
        .contains("External storage connection is configured"));
}

#[test]
fn storage_preflight_requires_contract_evidence_and_deploys_a_verified_record() {
    use tofu_manager::{certification, native_engine};

    let dir = TempDir::new("storage-preflight");
    let crate_dir = dir.path().join("packages/tofu-db");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::create_dir_all(dir.path().join("target/release")).unwrap();
    fs::create_dir_all(dir.path().join("contracts")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"tofu-db\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "pub fn fixture() {}\n").unwrap();
    for filename in [
        "storage_v2.json",
        "native_storage_connection_v2.json",
        "tofudb_ir_v1.json",
    ] {
        fs::write(dir.path().join("contracts").join(filename), "{}\n").unwrap();
    }

    let binary = dir.path().join("target/release/tofu-db");
    fs::write(
        &binary,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{}\"}}'\n",
            "a".repeat(64)
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(tofu_bin());
    command
        .args([
            "ctl",
            "prepare-frontend",
            "--parts",
            "storage-engine",
            "--project",
        ])
        .arg(dir.path())
        .env("TOFUDB_BIN", &binary)
        .env_remove("TOFUDB_EXPECTED_SHA256")
        .env("TOFUDB_ENGINE_CERTIFICATION", "on")
        .env("TOFU_DEPLOYMENT_MODE", "personal")
        .env("TOFU_PROCESS_ROLE", "all")
        .env("TOFUDB_TRANSPORT", "daemon")
        .env("TOFU_PERSONAL_STORAGE_BACKEND", "tofudb");
    let result = command.output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    let diagnostic = String::from_utf8_lossy(&result.stderr);
    assert!(diagnostic.contains("storage contract"), "{diagnostic}");
    assert!(
        diagnostic.contains(r#""decision":"refused""#),
        "{diagnostic}"
    );

    let source = native_engine::source_fingerprint(dir.path())
        .unwrap()
        .unwrap();
    let contract = native_engine::storage_contract_sha256(dir.path()).unwrap();
    let receipt = binary.with_file_name("build.json");
    fs::write(
        &receipt,
        json!({
            "binary_sha256": certification::sha256_file(&binary).unwrap(),
            "storage_contract_sha256": contract,
        })
        .to_string(),
    )
    .unwrap();
    let kept = command.output().unwrap();
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    assert!(String::from_utf8_lossy(&kept.stdout).contains(r#""decision":"kept""#));

    let record_dir = certification::record_directory(dir.path(), &source, &contract).unwrap();
    fs::create_dir_all(&record_dir).unwrap();
    let candidate = record_dir.join(certification::BINARY_NAME);
    fs::write(
        &candidate,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{{\"format\":\"tofu-db-build.v1\",\"source_sha256\":\"{source}\"}}'\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755)).unwrap();
    let digest = certification::sha256_file(&candidate).unwrap();
    let record = json!({
        "format": certification::RECORD_FORMAT,
        "source_sha256": source,
        "storage_contract_sha256": contract,
        "binary_sha256": digest,
        "verdict": "pass",
        "checks": certification::REQUIRED_CHECKS.map(|id| json!({"id":id,"verdict":"pass"})),
    });
    fs::write(
        record_dir.join(certification::RECORD_FILE),
        record.to_string(),
    )
    .unwrap();
    let deployed = command.output().unwrap();
    assert!(
        deployed.status.success(),
        "{}",
        String::from_utf8_lossy(&deployed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&deployed.stdout).contains(r#""decision":"deployed-certified""#)
    );
    assert_eq!(certification::sha256_file(&binary).unwrap(), digest);
    assert_eq!(
        fs::read_to_string(binary.with_file_name("tofu-db.sha256")).unwrap(),
        format!("{digest}  tofu-db\n")
    );
    let current = command.output().unwrap();
    assert!(
        current.status.success(),
        "{}",
        String::from_utf8_lossy(&current.stderr)
    );
    assert!(String::from_utf8_lossy(&current.stdout).contains(r#""decision":"current""#));
}

#[test]
fn ctl_prepare_frontend_help_invalid_parts_and_fresh_artifact() {
    let help = Command::new(tofu_bin())
        .args(["ctl", "prepare-frontend", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("storage-engine"), "{help_text}");

    let bad = Command::new(tofu_bin())
        .args(["ctl", "prepare-frontend", "--parts", "nope"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("invalid choice"));

    let dir = TempDir::new("prepare-fresh");
    write_fresh_frontend(dir.path());
    let fresh = Command::new(tofu_bin())
        .args([
            "ctl",
            "--project",
            dir.path().to_str().unwrap(),
            "prepare-frontend",
            "--parts",
            "frontend",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(
        fresh.status.success(),
        "{}{}",
        String::from_utf8_lossy(&fresh.stdout),
        String::from_utf8_lossy(&fresh.stderr)
    );
    assert!(String::from_utf8_lossy(&fresh.stdout).contains("Frontend artifact is ready."));
}

#[test]
fn managed_prepare_frontend_validates_the_attested_bundle_and_never_rebuilds() {
    let dir = TempDir::new("managed-frontend-preflight");
    let project = dir.path();
    write_fresh_frontend(project);
    // Declare the `.ts` authoring source so the shipped bundle is genuinely
    // stale against the checkout (the trigger that a restart rebuilt on).
    fs::write(
        project.join("frontend/authoring-inputs.json"),
        r#"{"configPaths":[],"sourceSuffixes":[".ts"],"entries":{"main":"frontend/src/main.ts"}}"#,
    )
    .unwrap();
    let manifest_path = project.join("static/vite/manifest.json");
    let original_manifest = fs::read(&manifest_path).unwrap();

    // A builder that WOULD rewrite static/vite if the preflight invoked it.
    fs::create_dir_all(project.join("scripts")).unwrap();
    fs::create_dir_all(project.join("node_modules/vite")).unwrap();
    fs::write(project.join("node_modules/vite/package.json"), "{}").unwrap();
    fs::write(
        project.join("scripts/build_frontend.mjs"),
        "import fs from 'node:fs';\nfs.appendFileSync(process.env.BUILDER_MARKER, 'invoked\\n');\n",
    )
    .unwrap();
    // Change an authoring input so the published bundle is stale against HEAD:
    // the trigger that used to make a plain restart silently rebuild static/vite.
    fs::write(
        project.join("frontend/src/main.ts"),
        "export const changed = 1;\n",
    )
    .unwrap();
    let fresh_digest = tofu_cli::frontend_artifact::authoring_digest(project).unwrap();
    let marker = project.join("builder-invoked");
    // The builder writes a fresh manifest (matching the current authoring
    // digest) plus a marker, so a preflight that invokes it both changes the
    // served bundle and proves the rebuild happened.
    fs::write(
        project.join("scripts/build_frontend.mjs"),
        format!(
            "import fs from 'node:fs';\n\
             fs.appendFileSync('{}', 'invoked\\n');\n\
             fs.writeFileSync('{}', JSON.stringify({{'frontend/src/main.ts':{{isEntry:true,file:'assets/main.js',tofuAuthoringSha256:'{}'}}}}));\n",
            marker.display(),
            manifest_path.display(),
            fresh_digest,
        ),
    )
    .unwrap();

    let manifest_sha = tofu_manager::certification::sha256_file(&manifest_path).unwrap();
    let slot = project.join("data/releases/slot-published");
    fs::create_dir_all(&slot).unwrap();
    fs::write(
        slot.join("deploy-receipt.json"),
        json!({
            "schema": "tofu.deploy-receipt/v2",
            "state": "published",
            "releaseSha256": "slot-published",
            "frontend": { "manifestSha256": manifest_sha },
        })
        .to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink("slot-published", project.join("data/releases/current")).unwrap();

    let run = |managed: bool| {
        let mut command = Command::new(tofu_bin());
        command
            .args([
                "ctl",
                "--project",
                project.to_str().unwrap(),
                "prepare-frontend",
                "--parts",
                "frontend",
            ])
            .env_clear()
            .env("TOFU_DATA_LAYOUT", "intree")
            .env("TOFU_PROJECT_PATH", project)
            .env("BUILDER_MARKER", &marker)
            .env("TMPDIR", std::env::temp_dir())
            .env("PATH", "/usr/bin:/bin");
        if managed {
            command.env("TOFU_MANAGED_BY", "supervisor-preflight");
        }
        command.output().unwrap()
    };

    // Manager-driven preflight: the receipt matches the shipped graph, so the
    // stale authoring inputs are NOT rebuilt against the attested bundle.
    let managed = run(true);
    assert!(
        managed.status.success(),
        "{}{}",
        String::from_utf8_lossy(&managed.stdout),
        String::from_utf8_lossy(&managed.stderr)
    );
    assert!(
        !marker.exists(),
        "managed restart preflight must not invoke the Vite builder"
    );
    assert_eq!(
        fs::read(&manifest_path).unwrap(),
        original_manifest,
        "static/vite/manifest.json must not be modified by a restart"
    );

    // A deploy receipt that records a different graph must be refused by name,
    // never repaired by a restart, and must name the unverified receipt recovery.
    let mismatch_slot = project.join("data/releases/slot-mismatch");
    fs::create_dir_all(&mismatch_slot).unwrap();
    fs::write(
        mismatch_slot.join("deploy-receipt.json"),
        json!({
            "schema": "tofu.deploy-receipt/v2",
            "state": "published",
            "releaseSha256": "slot-mismatch",
            "frontend": { "manifestSha256": "b".repeat(64) },
        })
        .to_string(),
    )
    .unwrap();
    fs::remove_file(project.join("data/releases/current")).unwrap();
    std::os::unix::fs::symlink("slot-mismatch", project.join("data/releases/current")).unwrap();
    let refused = run(true);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("frontend-bundle-mismatch"), "{stderr}");
    assert!(stderr.contains("refuses to rebuild"), "{stderr}");
    assert!(stderr.contains("reverify --release-dir"), "{stderr}");
    assert!(!marker.exists(), "a mismatched receipt must not be rebuilt");
    assert_eq!(fs::read(&manifest_path).unwrap(), original_manifest);

    // Non-managed repair (manual prepare-frontend / source install) still builds.
    let manual = run(false);
    assert!(
        manual.status.success(),
        "{}{}",
        String::from_utf8_lossy(&manual.stdout),
        String::from_utf8_lossy(&manual.stderr)
    );
    assert!(marker.exists(), "manual preflight keeps its repair path");
}

#[test]
fn inspect_conversation_reads_the_application_api_and_log_evidence_natively() {
    let dir = TempDir::new("inspect-api");
    init_fake_project(dir.path());
    // Legacy short-id and full-id log lines both count as matching evidence.
    fs::write(
        dir.path().join("logs/app.log"),
        "INFO conv=mt18xr3w unrelated\nINFO conversation=mt18xr3wfs0rbq active\n",
    )
    .unwrap();
    let server = MockHttpServer::start(|request| match request.path.as_str() {
        "/api/v4/conversations/mt18xr3wfs0rbq" => (
            200,
            json!({
                "data": {
                    "metadata": {"id": "mt18xr3wfs0rbq", "title": "Owned inspection"},
                    "messages": [
                        {"role": "user", "content": "hi"},
                        {"role": "assistant", "content": "hello"},
                    ],
                },
                "meta": {"requestId": "r1"},
            }),
        ),
        "/api/v4/conversations/mt18xr3wfs0rbq/compactions" => {
            (200, json!({"data": {"archives": [{"id": "archive-1"}]}}))
        }
        _ => (404, json!({"detail": "not found"})),
    });
    let api = format!("http://127.0.0.1:{}", server.port);

    // The documented top-level alias and the `tofu ctl` form share one owner.
    for argv in [
        vec!["inspect-conversation"],
        vec!["ctl", "inspect-conversation"],
    ] {
        let mut command = Command::new(tofu_bin());
        command.args(&argv);
        command.args([
            "mt18xr3wfs0rbq",
            "--api-url",
            &api,
            "--project",
            dir.path().to_str().unwrap(),
            "--json",
            "--lines",
            "10",
        ]);
        let out = command.output().unwrap();
        assert!(
            out.status.success(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(payload["source"], json!("authenticated-application-api"));
        assert_eq!(
            payload["conversation"]["data"]["metadata"]["title"],
            json!("Owned inspection")
        );
        assert_eq!(
            payload["compactions"]["data"]["archives"][0]["id"],
            json!("archive-1")
        );
        let logs = payload["logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert!(logs.iter().all(|row| row["file"] == json!("app.log")));
    }

    // A non-loopback target is refused before any request is made.
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "inspect-conversation",
            "mt18xr3wfs0rbq",
            "--api-url",
            "http://example.com:80",
            "--project",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("loopback"));
    assert!(server
        .requests()
        .iter()
        .all(|request| request.path.starts_with("/api/v4/conversations/")));
}

#[test]
fn inspect_llm_reads_audit_jsonl_and_enriches_routing_provenance() {
    let dir = TempDir::new("inspect-llm-cli");
    let logs = dir.path().join("logs");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(tofu_core_utils::llm_audit::record_to_dir(
        tofu_core_utils::llm_audit::LlmAuditRecord {
            ts: now_ms,
            owner_user_id: 1,
            process: "tofu-engine".into(),
            caller: "paper_panel_review:area_chair".into(),
            selection_reason: "auto_area_chair".into(),
            conversation_id: "conv-panel-1".into(),
            provider_id: "opencode_go".into(),
            logical_model: "glm-5.3-fast".into(),
            wire_model: "glm-5.3-fast".into(),
            protocol: "openai".into(),
            endpoint_host: "opencode.ai".into(),
            status: "ok".into(),
            http_status: Some(200),
            input_tokens: 9000,
            output_tokens: 400,
            total_tokens: 9400,
            elapsed_ms: Some(1234),
            ..Default::default()
        },
        &logs,
    ));

    let server = MockHttpServer::start(|request| {
        if request.path == "/api/v4/model-routing" {
            (
                200,
                json!({
                    "data": {
                        "model_routing": {
                            "provider_accesses": [
                                {"provider_access_id": "access_go", "provider_id": "opencode_go"}
                            ],
                            "offerings": [
                                {
                                    "offering_id": "off_disc_glm",
                                    "provider_access_id": "access_go",
                                    "model": {"creator_id": "zhipu", "model_id": "glm-5.3-fast"},
                                    "enabled": true,
                                    "enablement_source": "auto_admitted",
                                    "metadata_provenance": "upstream_reported",
                                    "priority": 100
                                }
                            ]
                        }
                    }
                }),
            )
        } else {
            (404, json!({"error": "not found"}))
        }
    });
    let api = format!("http://127.0.0.1:{}", server.port);

    for argv in [vec!["inspect-llm"], vec!["ctl", "inspect-llm"]] {
        let out = Command::new(tofu_bin())
            .args(&argv)
            .args([
                "--model",
                "glm-5.3-fast",
                "--provider",
                "opencode_go",
                "--logs-dir",
                logs.to_str().unwrap(),
                "--api-url",
                &api,
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(payload["audit"]["matched_records"], json!(1));
        assert_eq!(payload["audit"]["totals"]["total_tokens"], json!(9400));
        assert_eq!(
            payload["audit"]["groups"][0]["caller"],
            json!("paper_panel_review:area_chair")
        );
        assert_eq!(
            payload["audit"]["groups"][0]["selection_reason"],
            json!("auto_area_chair")
        );
        assert_eq!(
            payload["routing_provenance"][0]["enablement_source"],
            json!("auto_admitted")
        );
        assert_eq!(
            payload["routing_provenance"][0]["provider_id"],
            json!("opencode_go")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bootstrap_provider_tools_use_the_project_data_root() {
    use std::process::Stdio;

    let fixture = TempDir::new("bootstrap-provider-data-root");
    let root = fixture.path().canonicalize().unwrap();
    let project = root.join("project");
    let data_root = project.join("runtime/data");
    let templates = data_root.join("config/provider_templates");
    fs::create_dir_all(&templates).unwrap();
    fs::write(project.join(".env"), "TOFU_DATA_DIR=runtime/data\n").unwrap();
    fs::write(
        templates.join("fixture.json"),
        r#"{"key":"runtime-provider-fixture","models":[{"model_id":"fixture"}]}"#,
    )
    .unwrap();
    let tofu = || {
        let mut process = Command::new(tofu_bin());
        process.current_dir(&root).env_clear().env("HOME", &root);
        process
    };
    let listed = tofu()
        .args(["bootstrap", "providers", "list", "--project"])
        .arg(&project)
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let listed: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(listed
        .iter()
        .any(|item| item["key"] == "runtime-provider-fixture"));

    let overridden = tofu()
        .args(["bootstrap", "providers", "data-root", "--project"])
        .arg(&project)
        .env("TOFU_DATA_DIR", "override/data")
        .output()
        .unwrap();
    assert!(overridden.status.success(), "{overridden:?}");
    assert_eq!(
        String::from_utf8(overridden.stdout).unwrap().trim_end(),
        project.join("override/data").to_string_lossy()
    );

    let mut persist = tofu()
        .args(["bootstrap", "providers", "persist"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = json!({
        "project": project,
        "base_url": "https://fixture.invalid/v1",
        "models": [{"model_id": "fixture"}],
        "default_model": "fixture",
    });
    serde_json::to_writer(persist.stdin.take().unwrap(), &payload).unwrap();
    let output = persist.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(data_root
        .join("config/.bootstrap-provider-pending.json")
        .is_file());
    assert!(data_root.join("config/server_config.json").is_file());
    assert!(!root.join(".local/share/Tofu/data/config").exists());
}

#[test]
fn bootstrap_provider_waits_for_the_shared_server_configuration_writer() {
    use rustix::fs::{flock, FlockOperation};
    use std::process::Stdio;

    let temp = TempDir::new("bootstrap settings writer");
    let root = temp.path().canonicalize().unwrap();
    let dir = root.join("config");
    fs::create_dir(&dir).unwrap();
    let config = dir.join("server_config.json");
    let lock_path = dir.join("server_config.json.lock");
    fs::write(&config, "{}").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let lock = fs::File::create(&lock_path).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();

    let payload = json!({
        "project":root,"data_root":root,"base_url":"https://fixture.invalid/v1",
        "templates":[],"models":[{"model_id":"bootstrap-fixture"}],"default_model":"bootstrap-fixture",
    });
    let persist = || {
        let mut child = Command::new(tofu_bin())
            .args(["bootstrap", "providers", "persist"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        child
    };
    let mut child = persist();
    let fd_path = format!("/proc/{}/fd", child.id());
    let deadline = Instant::now() + Duration::from_secs(10);
    let waited = loop {
        if child.try_wait().unwrap().is_some() {
            break false;
        }
        if fs::read_dir(&fd_path)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| fs::read_link(entry.path()).ok().as_ref() == Some(&lock_path))
        {
            break true;
        }
        assert!(
            Instant::now() < deadline,
            "CLI never reached the writer lock"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let pending = dir.join("fixture-pending.json");
    fs::write(&pending, r#"{"hidden_models":["concurrent-owner-write"]}"#).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(pending, &config).unwrap();
    drop(lock);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(saved["hidden_models"], json!(["concurrent-owner-write"]));
    assert_eq!(
        saved["model_defaults"]["default_model"],
        "bootstrap-fixture"
    );
    assert!(
        waited,
        "CLI exited while another writer held the configuration lock"
    );
    assert_eq!(
        fs::metadata(&config).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let corrupt = b"{unfinished";
    fs::write(&config, corrupt).unwrap();
    let output = persist().wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid server configuration"));
    assert_eq!(fs::read(&config).unwrap(), corrupt);
}

#[test]
fn tofu_run_and_chat_help_document_reasoning_effort_and_atif_v17() {
    let run_help = Command::new(tofu_bin())
        .args(["run", "--help"])
        .output()
        .expect("run tofu run --help");
    assert!(run_help.status.success());
    let run_stdout = String::from_utf8_lossy(&run_help.stdout);
    assert!(
        run_stdout.contains("--reasoning-effort"),
        "tofu run --help must document --reasoning-effort:\n{run_stdout}"
    );
    assert!(
        run_stdout.contains("off | none | minimal | low | medium | high | xhigh | max"),
        "tofu run --help must list all reasoning effort levels:\n{run_stdout}"
    );
    assert!(
        run_stdout.contains("ATIF-v1.7") && run_stdout.contains("SIGTERM"),
        "tofu run --help must document ATIF-v1.7 SIGTERM flush:\n{run_stdout}"
    );

    let chat_help = Command::new(tofu_bin())
        .args(["chat", "--help"])
        .output()
        .expect("run tofu chat --help");
    assert!(chat_help.status.success());
    let chat_stdout = String::from_utf8_lossy(&chat_help.stdout);
    assert!(
        chat_stdout.contains("--reasoning-effort") && chat_stdout.contains("/reasoning"),
        "tofu chat --help must document --reasoning-effort and /reasoning:\n{chat_stdout}"
    );

    let bad_run = Command::new(tofu_bin())
        .args(["run", "-p", "hi", "--reasoning-effort", "bogus"])
        .output()
        .expect("run invalid --reasoning-effort");
    assert_eq!(bad_run.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_run.stderr).contains("--reasoning-effort"));

    let bad_chat = Command::new(tofu_bin())
        .args(["chat", "--reasoning-effort", "bogus"])
        .output()
        .expect("chat invalid --reasoning-effort");
    assert_eq!(bad_chat.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_chat.stderr).contains("--reasoning-effort"));
}

#[test]
fn tofu_run_flushes_valid_atif_v17_atomically_on_sigterm() {
    use std::process::Stdio;
    use std::sync::mpsc;

    let temp = TempDir::new("tofu-run-sigterm-atif");
    let root = temp.path().canonicalize().unwrap();
    let ws = root.join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let atif_dir = root.join("artifacts");
    let atif_path = atif_dir.join("trajectory.atif.json");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (r2_tx, r2_rx) = mpsc::channel::<()>();
    let release_r2 = Arc::new(AtomicBool::new(false));
    let release_r2_srv = Arc::clone(&release_r2);
    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_reqs);

    let server = std::thread::spawn(move || {
        fn read_http_json(stream: &mut TcpStream) -> Value {
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                for line in String::from_utf8_lossy(&raw[..pos]).lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(he) = header_end {
                            if raw.len() >= he + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let body = header_end.map_or(&[][..], |he| &raw[he..]);
            serde_json::from_slice(body).unwrap_or_else(|e| {
                panic!(
                    "mock OpenAI failed to parse request body ({e}): {}",
                    String::from_utf8_lossy(body)
                )
            })
        }

        // Round 1: return a write_file tool call + full usage (cached + reasoning tokens).
        let (mut s1, _) = listener.accept().unwrap();
        let req1 = read_http_json(&mut s1);
        captured_srv.lock().unwrap().push(req1);
        let r1_c1 = json!({
            "id": "cmpl-sigterm-1",
            "object": "chat.completion.chunk",
            "model": "deepseek-v4.1-flash",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_sigterm_1",
                        "type": "function",
                        "function": {
                            "name": "write_file",
                            "arguments": json!({"path":"step1.txt","content":"round1 done\n"}).to_string()
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let r1_c2 = json!({
            "id": "cmpl-sigterm-1",
            "object": "chat.completion.chunk",
            "model": "deepseek-v4.1-flash",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            "usage": {
                "prompt_tokens": 420,
                "completion_tokens": 35,
                "total_tokens": 455,
                "prompt_tokens_details": { "cached_tokens": 128 },
                "completion_tokens_details": { "reasoning_tokens": 19 }
            }
        });
        let r1_body = format!("data: {r1_c1}\n\ndata: {r1_c2}\n\ndata: [DONE]\n\n");
        let r1_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            r1_body.len(),
            r1_body
        );
        s1.write_all(r1_resp.as_bytes()).unwrap();
        drop(s1);

        // Keep Round 2 open before its first token so only Round 1 contributes usage.
        // Interrupted output estimates are covered by golden_streaming_e2e.rs, scenario 7b.
        let (mut s2, _) = listener.accept().unwrap();
        let req2 = read_http_json(&mut s2);
        captured_srv.lock().unwrap().push(req2);
        s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: waiting\n\n")
            .unwrap();
        s2.flush().unwrap();
        r2_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !release_r2_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let mut child = Command::new(tofu_bin())
        .args([
            "run",
            "--cwd",
            ws.to_str().unwrap(),
            "--model",
            "deepseek-v4.1-flash",
            "--provider-url",
            &format!("http://127.0.0.1:{}/v1", addr.port()),
            "--protocol",
            "openai",
            "--profile",
            "minimal",
            "--reasoning-effort",
            "low",
            "--mode",
            "json",
            "--export-atif",
            atif_path.to_str().unwrap(),
            "-p",
            "Write step1.txt then summarize.",
        ])
        .env("OPENAI_API_KEY", "sk-sigterm-test")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn real tofu run child");

    r2_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("tofu run must finish Round 1 and reach Round 2 before SIGTERM");
    assert_eq!(
        fs::read_to_string(ws.join("step1.txt")).unwrap(),
        "round1 done\n",
        "Round 1 write_file must already be on disk before SIGTERM"
    );

    // Send real POSIX SIGTERM (exact signal Harbor sends on trial timeout).
    // SAFETY: sending SIGTERM to our owned child process.
    let kill_rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(kill_rc, 0, "libc::kill(SIGTERM) failed");

    let wait_deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < wait_deadline,
            "tofu run did not exit promptly after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    release_r2.store(true, Ordering::Release);
    server.join().unwrap();

    let mut stderr = String::new();
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut stderr);
    }
    assert_eq!(
        status.code(),
        Some(128 + libc::SIGTERM),
        "tofu run must exit 143 (128+SIGTERM) after graceful ATIF flush; stderr:\n{stderr}"
    );

    // Verify wire invariants captured before SIGTERM.
    let reqs = captured_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0]["reasoning_effort"], "low");
    assert_eq!(reqs[1]["reasoning_effort"], "low");
    assert!(
        !reqs[0].to_string().contains("cache_control")
            && !reqs[1].to_string().contains("cache_control"),
        "OpenAI wire must never contain cache_control"
    );
    assert_eq!(
        serde_json::to_vec(&reqs[0]["messages"][0]).unwrap(),
        serde_json::to_vec(&reqs[1]["messages"][0]).unwrap(),
        "Round 1 -> Round 2 system prefix must be 100% byte-identical"
    );
    assert_eq!(
        serde_json::to_vec(&reqs[0]["messages"][1]).unwrap(),
        serde_json::to_vec(&reqs[1]["messages"][1]).unwrap(),
        "Round 1 -> Round 2 user prefix must be 100% byte-identical"
    );

    // Verify atomic ATIF-v1.7 flush on disk with zero leftover temp files.
    assert!(
        atif_path.is_file(),
        "SIGTERM must atomically flush --export-atif to {}",
        atif_path.display()
    );
    let leftovers: Vec<_> = fs::read_dir(&atif_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "leftover atomic temp files: {leftovers:?}"
    );

    let atif: Value =
        serde_json::from_str(&fs::read_to_string(&atif_path).unwrap()).expect("valid ATIF JSON");
    assert_eq!(atif["schema_version"], "ATIF-v1.7");
    assert!(atif["trajectory_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert_eq!(atif["agent"]["name"], "tofu");
    assert_eq!(atif["agent"]["extra"]["reasoning_effort"], "low");
    assert_eq!(atif["extra"]["exit_reason"], "sigterm");
    assert_eq!(atif["extra"]["terminal_kind"], "aborted");
    assert_eq!(atif["extra"]["interrupted"], true);
    assert_eq!(atif["final_metrics"]["extra"]["terminal_kind"], "aborted");
    assert_eq!(atif["final_metrics"]["total_prompt_tokens"], 420);
    assert_eq!(atif["final_metrics"]["total_completion_tokens"], 35);
    assert_eq!(atif["final_metrics"]["total_cached_tokens"], 128);
    assert_eq!(atif["final_metrics"]["extra"]["total_reasoning_tokens"], 19);
    assert_eq!(atif["final_metrics"]["extra"]["exit_reason"], "sigterm");

    let steps = atif["steps"].as_array().unwrap();
    assert!(
        steps.len() >= 3,
        "expected system+user+round1 steps: {atif}"
    );
    let agent_step = steps
        .iter()
        .find(|s| s["source"] == "agent")
        .expect("Round 1 agent step must be preserved on SIGTERM");
    assert_eq!(agent_step["reasoning_effort"], "low");
    assert_eq!(agent_step["llm_call_count"], 1);
    assert_eq!(agent_step["tool_calls"][0]["function_name"], "write_file");
    let obs = &agent_step["observation"]["results"][0];
    assert!(
        obs.get("is_error").is_none(),
        "ObservationResult forbids top-level is_error"
    );
    assert_eq!(obs["extra"]["is_error"], false);
    assert_eq!(agent_step["metrics"]["cached_tokens"], 128);
    assert_eq!(agent_step["metrics"]["extra"]["reasoning_tokens"], 19);
}
