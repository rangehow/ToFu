#![cfg(target_os = "linux")]
//! The receipt names PUBLISHED bytes; the process serving them names ITSELF.
//!
//! `managerActive` is a measurement the deploy made once. Nothing re-measures
//! it, so on 2026-12-13 the receipt of slot `14197e8d…` said "manager
//! 16c76f0170c3 executing as pid 3683" while pid 3683 ran a 17.7 MB debug build
//! out of `target/debug/`. No external prover could correct that record: the
//! manager is non-dumpable, so `/proc/3683/exe` is EACCES even for its own uid
//! (`sha256sum /proc/3683/exe` → Permission denied, measured on this host).
//!
//! These tests hold one receipt fixed and vary only the answer to "which image
//! serves?", through the two real readers:
//!
//! 1. a real debug `tofu-manager` (`CARGO_BIN_EXE_tofu-manager`) answers
//!    `/health` about itself — its `/proc/self/exe` path, digest, compile-time
//!    profile and mtime — and the receipt reads `dev-host`, never `verified`;
//! 2. a supervisor reporting the published manager at the published path reads
//!    `verified` — the fix must not refuse an honest host;
//! 3. the published bytes from another path stay `verified` and say the swap
//!    out loud;
//! 4. a supervisor that answers nothing leaves the receipt `unverified`
//!    (`serving-artefact-unmeasured`) instead of falling back to the record;
//! 5. a reader that looks at nothing (`--serving off`) keeps the tree-only
//!    verdict, which is what makes the gate the measurement.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const REVISION: &str = "f2527d3ea2174a79fbf71d806072b254e2883564";

fn scratch(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "tofu-serving-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sha256(path: &Path) -> String {
    let output = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(output.status.success(), "sha256sum {}", path.display());
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(name)
}

/// One project tree with a slot whose receipt reads `verified` and names a
/// published manager, exactly as `release_server.sh` + `confirm` leave it.
/// Returns the slot and the published manager's digest.
fn fixture(label: &str) -> (PathBuf, PathBuf, String) {
    let root = scratch(label);
    let releases = root.join("data/releases");
    let slot_name = "14197e8d8d49f4188795c4cb04437018a11cf1b415f849b7bbefffbed5e5bac1";
    let slot = releases.join(slot_name);
    std::fs::create_dir_all(&slot).unwrap();
    let server = slot.join("tofu-server");
    std::fs::write(&server, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(
        slot.join("manifest.json"),
        json!({"sha256": slot_name, "sourceRevision": REVISION}).to_string(),
    )
    .unwrap();

    // The published manager: the bytes a deploy would have put in the slot.
    let manager_dir = releases
        .join("manager")
        .join("16c76f0170c37bdd2f122355d09bc150bac987cfee439eadcf1ed7ba7ca11b1b");
    std::fs::create_dir_all(&manager_dir).unwrap();
    let manager = manager_dir.join("tofu-manager");
    let source = ["/bin/sleep", "/usr/bin/sleep"]
        .iter()
        .map(Path::new)
        .find(|candidate| candidate.is_file())
        .expect("a binary to build the published manager from");
    std::fs::copy(source, &manager).unwrap();
    let mut bytes = std::fs::read(&manager).unwrap();
    bytes.extend_from_slice(b"\n# published manager\n");
    std::fs::write(&manager, bytes).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&manager, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&manager_dir, releases.join("manager-current")).unwrap();
    let published_sha = sha256(&manager);

    std::fs::write(
        slot.join("deploy-receipt.json"),
        json!({
            "schema": "tofu.deploy-receipt/v2",
            "state": "verified",
            "deployId": "20261213T175354-1455905-335fa2",
            "releaseSha256": slot_name,
            "serverSha256": slot_name,
            "sourceRevision": REVISION,
            "startedAt": "2026-12-13T17:53:54+0800",
            "finishedAt": "2026-12-13T17:56:11+0800",
            "updatedAt": "2026-12-13T17:56:11+0800",
            "smoke": {"ran": true, "ok": true, "detail": "smoke_server.sh 0"},
            "managerSha256": published_sha,
            "managerRunningSha256": published_sha,
            "managerRunningPid": 3683,
            "managerRunningExe": manager.to_string_lossy(),
            "managerActive": true,
            "managerActivation": "active",
            "managerEvidence": {
                "pid": 3683,
                "exe": manager.to_string_lossy(),
                "evidence": "health-self-report",
                "measuredAt": "2026-12-13T17:53:56+0800",
            },
            "history": [],
        })
        .to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&slot, releases.join("current")).unwrap();
    (root, slot, published_sha)
}

fn show(arguments: &[String]) -> Output {
    Command::new("bash")
        .arg(script("deploy_receipt.sh"))
        .args(arguments)
        .output()
        .unwrap()
}

fn show_json(arguments: &[String]) -> (Value, i32) {
    let output = show(arguments);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let document: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "show --json did not print a verdict ({error}): {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (document, output.status.code().unwrap_or(-1))
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A supervisor that answers `/health` with `body` on every request, standing
/// in for a manager the test does not need to run.
struct StubSupervisor {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StubSupervisor {
    fn start(body: Value) -> StubSupervisor {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let body = Arc::new(body.to_string());
        let handle = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = [0u8; 2048];
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = stream.read(&mut request);
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(reply.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        StubSupervisor {
            url: format!("http://127.0.0.1:{port}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for StubSupervisor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The `/health` an honest manager publishes for itself: `executable` names the
/// bytes, the path, the build profile and the mtime that path carries.
fn executable_object(path: &Path, sha: &str, profile: &str, path_class: &str) -> Value {
    json!({
        "path": path,
        "exeLink": path,
        "sha256": sha,
        "profile": profile,
        "flavour": if profile == "debug" { "dev-host" } else { "published-release" },
        "pathClass": path_class,
        "published": path_class == "published-release",
        "mtime": "2026-12-13T19:09:27+0800",
        "mtimeMs": 1_797_160_167_000i64,
        "size": 17_765_352,
        "pid": 3683,
    })
}

fn health_body(executable: Value) -> Value {
    json!({
        "ok": true,
        "managerPid": 3683,
        "binarySha256": executable["sha256"],
        "supervisorPort": 15001,
        "executable": executable,
    })
}

fn show_arguments(root: &Path, url: &str) -> Vec<String> {
    vec![
        "show".to_owned(),
        "--release-root".to_owned(),
        root.join("data/releases").to_string_lossy().into_owned(),
        "--serving".to_owned(),
        "live".to_owned(),
        "--supervisor".to_owned(),
        url.to_owned(),
        "--json".to_owned(),
    ]
}

/// A real debug manager, executing from this build's `target/debug/`, answering
/// about itself. Returns the child, its port and its `/health` reply.
fn running_debug_manager() -> (std::process::Child, u16, Value) {
    let root = scratch("manager-home");
    let port = free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-manager"))
        .arg("manager")
        .arg("--source-root")
        .arg(&root)
        .env("TOFU_SUPERVISOR_PORT", port.to_string())
        .env("TOFU_SUPERVISOR_HOST", "127.0.0.1")
        .env_remove("TOFU_SUPERVISOR_PROJECTS")
        .env_remove("TOFU_SUPERVISOR_OWNER_PID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let request = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();
            let _ = stream.write_all(&request);
            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply);
            if let Some(body) = reply.split("\r\n\r\n").nth(1) {
                if let Ok(document) = serde_json::from_str::<Value>(body.trim()) {
                    return (child, port, document);
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("the debug manager exited early: {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("the debug manager never answered /health");
}

#[test]
fn a_running_debug_manager_names_itself_and_the_receipt_it_serves_is_a_dev_host() {
    let (mut manager, port, health) = running_debug_manager();
    let (root, slot, published_sha) = fixture("dev-host");

    // 1. The manager's own answer: bytes, path, build, mtime — all about the
    //    image it is executing, none of it copied from a receipt.
    // This reader cannot hash `/proc/<pid>/exe` (a non-dumpable manager is
    // EACCES even for uid-equal readers), which is exactly why the self-report
    // has to carry the answer.
    let executable = &health["executable"];
    assert_eq!(
        executable["profile"], "debug",
        "a debug build must report itself as debug: {health}"
    );
    let expected_bin = std::fs::canonicalize(env!("CARGO_BIN_EXE_tofu-manager"))
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_tofu-manager")));
    let path = executable["path"].as_str().unwrap_or_default();
    assert!(
        Path::new(path) == expected_bin && path.ends_with("tofu-manager"),
        "the manager must name the path it executes (expected {}): {health}",
        expected_bin.display()
    );
    let expected_path_class = if path.contains("/target/debug/") {
        "workspace-debug"
    } else {
        "other"
    };
    assert_eq!(executable["pathClass"], expected_path_class, "{health}");
    assert_eq!(
        executable["sha256"].as_str().unwrap_or_default().len(),
        64,
        "{health}"
    );
    assert_eq!(executable["sha256"], health["binarySha256"], "{health}");
    assert_eq!(
        executable["pid"].as_u64(),
        Some(u64::from(manager.id())),
        "{health}"
    );
    assert!(
        !executable["mtime"].as_str().unwrap_or_default().is_empty(),
        "a path without its mtime cannot be told apart from a rebuild: {health}"
    );
    assert!(executable["published"].as_bool() == Some(false), "{health}");

    // 2. The receipt for that release may not read verified while a debug build
    //    serves it — and it must NAME what serves, not merely refuse.
    let url = format!("http://127.0.0.1:{port}");
    let (verdict, code) = show_json(&show_arguments(&root, &url));
    assert_eq!(
        verdict["trust"], "dev-host",
        "a debug manager must not read as verified: {verdict}"
    );
    assert_eq!(verdict["reason"], "serving-debug-binary", "{verdict}");
    assert_eq!(verdict["servingRelation"], "debug-build", "{verdict}");
    assert_eq!(verdict["serving"]["path"], json!(path), "{verdict}");
    assert_eq!(
        verdict["serving"]["sha256"], executable["sha256"],
        "{verdict}"
    );
    assert_eq!(
        verdict["managerSha256"],
        json!(published_sha),
        "the receipt still names what was published: {verdict}"
    );
    assert_eq!(code, 3, "a dev-host is not a verified release: {verdict}");
    let summary = verdict["summary"].as_str().unwrap_or_default();
    assert!(
        summary.contains("DEVELOPMENT build") && summary.contains("dev-host"),
        "the verdict must label the host it is on: {summary}"
    );
    assert!(
        summary.contains(path),
        "the verdict must name the image that serves: {summary}"
    );
    assert!(
        !summary.contains("is VERIFIED"),
        "no receipt may read verified while a debug build serves: {summary}"
    );
    assert_eq!(
        verdict["retry"]["policy"], "none",
        "re-deploying the release bytes cannot fix a dev host: {verdict}"
    );
    assert!(
        verdict["retry"]["why"]
            .as_str()
            .unwrap_or_default()
            .contains("development build"),
        "the retry rule must say why nothing can be retried: {verdict}"
    );
    // The slot itself was never modified by a read.
    assert!(slot.join("deploy-receipt.json").is_file());

    let _ = manager.kill();
    let _ = manager.wait();
}

#[test]
fn the_published_release_at_the_published_path_still_reads_verified() {
    let (root, _, published_sha) = fixture("aligned");
    let published = root
        .join("data/releases/manager")
        .join("16c76f0170c37bdd2f122355d09bc150bac987cfee439eadcf1ed7ba7ca11b1b")
        .join("tofu-manager");
    let supervisor = StubSupervisor::start(health_body(executable_object(
        &published,
        &published_sha,
        "release",
        "published-release",
    )));

    let (verdict, code) = show_json(&show_arguments(&root, &supervisor.url));
    assert_eq!(
        verdict["trust"], "verified",
        "an honest host must not be refused: {verdict}"
    );
    assert_eq!(code, 0, "{verdict}");
    assert_eq!(verdict["servingRelation"], "aligned", "{verdict}");
    assert_eq!(verdict["servingPathSwap"], false, "{verdict}");
    let summary = verdict["summary"].as_str().unwrap_or_default();
    assert!(
        summary.contains("is VERIFIED") && summary.contains("the published manager, in place"),
        "{summary}"
    );
}

#[test]
fn the_published_bytes_from_another_path_stay_verified_and_say_so() {
    let (root, _, published_sha) = fixture("path-swap");
    let elsewhere = scratch("path-swap-copy").join("tofu-manager");
    std::fs::copy(
        root.join("data/releases/manager")
            .join("16c76f0170c37bdd2f122355d09bc150bac987cfee439eadcf1ed7ba7ca11b1b")
            .join("tofu-manager"),
        &elsewhere,
    )
    .unwrap();
    assert_eq!(sha256(&elsewhere), published_sha);
    let supervisor = StubSupervisor::start(health_body(executable_object(
        &elsewhere,
        &published_sha,
        "release",
        "other",
    )));

    let (verdict, code) = show_json(&show_arguments(&root, &supervisor.url));
    assert_eq!(
        verdict["trust"], "verified",
        "the published bytes are serving, whoever moved them: {verdict}"
    );
    assert_eq!(code, 0, "{verdict}");
    assert_eq!(
        verdict["servingPathSwap"], true,
        "a path swap must be visible: {verdict}"
    );
    assert_eq!(
        verdict["servingRelation"], "same-bytes-other-path",
        "{verdict}"
    );
    let summary = verdict["summary"].as_str().unwrap_or_default();
    assert!(
        summary.contains("not from the published path"),
        "the swap must be said out loud: {summary}"
    );
}

#[test]
fn a_supervisor_that_answers_nothing_does_not_fall_back_to_the_record() {
    let (root, _, _) = fixture("unreachable");
    // Reserve the endpoint so a concurrent supervisor cannot answer this probe.
    let offline = tokio::net::TcpSocket::new_v4().unwrap();
    offline.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", offline.local_addr().unwrap());

    let (verdict, code) = show_json(&show_arguments(&root, &url));
    assert_eq!(verdict["trust"], "unverified", "{verdict}");
    assert_eq!(
        verdict["reason"], "serving-artefact-unmeasured",
        "{verdict}"
    );
    assert_eq!(code, 3, "{verdict}");
    assert_eq!(verdict["serving"]["reachable"], false, "{verdict}");
    let summary = verdict["summary"].as_str().unwrap_or_default();
    assert!(
        summary.contains("nothing answered the supervisor"),
        "the reader must say it measured nothing: {summary}"
    );
    assert!(
        !summary.contains("executing as pid"),
        "a measurement that failed may not be repeated as present tense: {summary}"
    );
    assert_eq!(
        verdict["retry"]["policy"], "none",
        "no gate can confirm this release until the manager answers: {verdict}"
    );
}

#[test]
fn a_reader_that_measures_nothing_keeps_the_tree_only_verdict() {
    let (root, _, _) = fixture("tree-only");
    let (verdict, code) = show_json(&[
        "show".to_owned(),
        "--release-root".to_owned(),
        root.join("data/releases").to_string_lossy().into_owned(),
        "--serving".to_owned(),
        "off".to_owned(),
        "--json".to_owned(),
    ]);
    assert_eq!(
        verdict["trust"], "verified",
        "the gate is the measurement, not the fixture: {verdict}"
    );
    assert_eq!(code, 0, "{verdict}");
    assert_eq!(verdict["serving"], Value::Null, "{verdict}");
    assert_eq!(verdict["servingRelation"], "unmeasured", "{verdict}");
    let summary = verdict["summary"].as_str().unwrap_or_default();
    assert!(
        summary.contains("recorded executing as pid 3683")
            && summary.contains("not re-measured since"),
        "a stored measurement may only be reported as recorded: {summary}"
    );
}
