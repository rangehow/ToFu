#![cfg(unix)]
//! The manager-activation prover may only call a manager active on a
//! `/proc/self/exe`-derived digest that equals the published file's digest.
//!
//! Publishing a manager is a `manager-current` flip; the executing image stays
//! whatever the supervisor last exec'd. On 2026-12-12 that gap was measured on
//! this host: published `226497ed…`, `/health` `binarySha256` `1c88ccd3…`, and
//! `/proc/<pid>/cmdline[0]` naming a path whose bytes were `226497ed…` — so the
//! prover's `argv-launch-path` rung reported `active: true` and the deploy
//! receipt recorded `managerActive: true, managerActivation: active` for an
//! image that was not the published one. `/reload` re-execs in place with
//! `arg0` pinned to the launch slot (`packages/tofu-manager/src/main.rs`), so
//! the launch path can match the published digest forever while the process
//! runs something else.
//!
//! These tests drive `scripts/manager_activation.sh` — the real prover — with a
//! stub supervisor on a loopback port and a synthetic `/proc` root
//! (`--proc-root`), so every case is decided without a live manager:
//!
//! 1. a launch path that HAS the published bytes cannot make a mismatched
//!    self-report active (the measured live failure),
//! 2. a self-report that equals the published digest is active,
//! 3. an unreachable supervisor is `unmeasurable` — never active, never stale,
//! 4. a stale launch path is a note, not a verdict, when the executing image is
//!    the published one,
//! 5. `/proc/<pid>/exe` is the rung when `/health` reports no digest,
//! 6. two disagreeing self-exe sources are `unmeasurable`,
//! 7. `activate` reloads a stale manager and reports the new digest, and
//! 8. a reload that does not change the executing image reports both digests
//!    with `active: false`,
//! 9. the receipt keeps such a measurement unverified (`confirm` refuses).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

const FINGERPRINT: &str = "8a8e581246de81e94f199c0f03c19b35df0cc64fdd1e36a2a44c169d37199dd8";
const SERVER_SHA: &str = "448118369d471fcafb9dad6479e73b53aad7c06abdca9bfc7edc5353f3b54fa5";

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(name)
}

fn scratch(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "tofu-manager-activation-{label}-{}-{unique}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn sha256(path: &Path) -> String {
    tofu_manager::certification::sha256_file(path).unwrap()
}

fn write_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

fn write_executable(path: &Path, body: &str) {
    write_file(path, body);
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

/// The published manager: a real executable that answers the prover's
/// `source-fingerprint` probe, exactly where `manager-current` would put it.
fn published_manager(root: &Path) -> PathBuf {
    let path = root
        .join("data")
        .join("releases")
        .join("manager-current")
        .join("tofu-manager");
    write_executable(&path, &format!("#!/bin/sh\nprintf '%s\\n' {FINGERPRINT}\n"));
    path
}

/// The image the manager actually executes: different bytes, same idea.
fn running_image(root: &Path) -> PathBuf {
    let path = root.join("target").join("release").join("tofu-manager");
    write_executable(
        &path,
        "#!/bin/sh\nexit 0\n# the image the manager executes\n",
    );
    path
}

/// A synthetic `/proc` entry: argv as the kernel would report it, an optional
/// `exe` link, and no `exe` at all when the image is unreadable (the live
/// manager is non-dumpable, so reading `/proc/<pid>/exe` is refused).
fn fake_proc(root: &Path, pid: u32, argv_path: &Path, exe_image: Option<&Path>) -> PathBuf {
    let proc_root = root.join("proc");
    let entry = proc_root.join(pid.to_string());
    fs::create_dir_all(&entry).unwrap();
    let mut cmdline = argv_path.to_string_lossy().into_owned().into_bytes();
    cmdline.push(0);
    fs::write(entry.join("cmdline"), cmdline).unwrap();
    fs::write(entry.join("status"), "Name:\ttofu-manager\nPPid:\t1\n").unwrap();
    if let Some(image) = exe_image {
        std::os::unix::fs::symlink(image, entry.join("exe")).unwrap();
    }
    proc_root
}

#[derive(Clone, Default)]
struct StubState {
    manager_pid: u32,
    /// The digest `/health` reports; `None` simulates a manager that does not
    /// report one.
    reported: Option<String>,
    /// The digest `/health` reports once a `/reload` has been accepted; `None`
    /// means the reload is accepted but the executing image does not change.
    after_reload: Option<String>,
    reload_status: u16,
    reload_calls: u32,
    reload_payload: String,
}

struct Stub {
    url: String,
    state: Arc<Mutex<StubState>>,
}

impl Stub {
    fn calls(&self) -> u32 {
        self.state.lock().unwrap().reload_calls
    }
}

fn supervisor(initial: StubState) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(initial));
    let shared = Arc::clone(&state);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = serve(stream, &shared);
        }
    });
    Stub {
        url: format!("http://127.0.0.1:{port}"),
        state,
    }
}

fn serve(mut stream: TcpStream, state: &Arc<Mutex<StubState>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        let lowered = header.to_ascii_lowercase();
        if let Some(value) = lowered.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let method = request_line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();

    let mut guard = state.lock().unwrap();
    let (status, reason, payload) = match (method.as_str(), path.as_str()) {
        ("GET", "/health") => {
            let mut document = json!({"ok": true, "managerPid": guard.manager_pid});
            if let Some(reported) = guard.reported.clone() {
                document["binarySha256"] = json!(reported);
            }
            (200u16, "OK", document.to_string())
        }
        ("POST", "/reload") => {
            guard.reload_calls += 1;
            guard.reload_payload = String::from_utf8_lossy(&body).into_owned();
            if guard.reload_status == 202 {
                if let Some(after) = guard.after_reload.clone() {
                    guard.reported = Some(after);
                }
                let sha = guard.reported.clone().unwrap_or_default();
                (
                    202,
                    "Accepted",
                    json!({"ok": true, "reloading": true, "binarySha256": sha}).to_string(),
                )
            } else {
                (
                    guard.reload_status,
                    "Refused",
                    json!({"ok": false, "error": "reload refused by the stub"}).to_string(),
                )
            }
        }
        _ => (
            404,
            "Not Found",
            json!({"ok": false, "error": "not found"}).to_string(),
        ),
    };
    drop(guard);
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    )?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

/// A port nothing listens on: the supervisor surface is down.
fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

fn measure(root: &Path, supervisor_url: &str, proc_root: &Path, pid: Option<u32>) -> Output {
    let mut command = Command::new("bash");
    command.arg(script("manager_activation.sh")).args([
        "measure".to_owned(),
        "--project".to_owned(),
        root.to_string_lossy().into_owned(),
        "--supervisor".to_owned(),
        supervisor_url.to_owned(),
        "--proc-root".to_owned(),
        proc_root.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ]);
    if let Some(pid) = pid {
        command.args(["--pid".to_owned(), pid.to_string()]);
    }
    command.output().unwrap()
}

fn activate(root: &Path, supervisor_url: &str, proc_root: &Path, timeout: u32) -> Output {
    Command::new("bash")
        .arg(script("manager_activation.sh"))
        .args([
            "activate".to_owned(),
            "--project".to_owned(),
            root.to_string_lossy().into_owned(),
            "--supervisor".to_owned(),
            supervisor_url.to_owned(),
            "--proc-root".to_owned(),
            proc_root.to_string_lossy().into_owned(),
            "--timeout".to_owned(),
            timeout.to_string(),
            // Never touch a real supervisor from a test: the scratch root has no
            // supervisor.sh, and the bounce is disabled explicitly anyway.
            "--no-restart".to_owned(),
            "--json".to_owned(),
        ])
        .output()
        .unwrap()
}

fn receipt(args: &[&str]) -> Output {
    Command::new("bash")
        .arg(script("deploy_receipt.sh"))
        .args(args)
        .output()
        .unwrap()
}

fn report(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn verdict(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "the prover printed no JSON verdict ({error}): {}",
            report(out)
        )
    })
}

fn text<'a>(document: &'a Value, key: &str) -> &'a str {
    document[key].as_str().unwrap_or("")
}

/// (1) The measured live failure. The launch path hashes to the published
/// digest — the old ladder's `argv-launch-path` rung — while the manager's own
/// `/health` says it executes something else. The verdict must be `stale`.
#[test]
fn a_launch_path_with_the_published_bytes_cannot_make_a_mismatched_manager_active() {
    let root = scratch("argv-not-evidence");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    // The launch slot holds the published bytes, exactly as measured live.
    let launch_slot = root.join("target").join("release").join("tofu-manager");
    fs::create_dir_all(launch_slot.parent().unwrap()).unwrap();
    fs::copy(&published, &launch_slot).unwrap();
    assert_eq!(sha256(&launch_slot), published_sha);
    // The image the process actually executes is a different, since-unlinked
    // build: it has no path of its own any more, only its bytes.
    let executing = root.join("executing-image");
    write_executable(
        &executing,
        "#!/bin/sh\nexit 0\n# the image the manager executes\n",
    );
    let executing_sha = sha256(&executing);
    assert_ne!(executing_sha, published_sha);

    let stub = supervisor(StubState {
        manager_pid: 3724984,
        reported: Some(executing_sha.clone()),
        reload_status: 409,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 3724984, &launch_slot, None);
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a mismatched manager is stale: {}",
        report(&out)
    );

    let document = verdict(&out);
    assert_eq!(document["active"], json!(false), "{}", report(&out));
    assert_eq!(document["reason"], json!("stale"), "{}", report(&out));
    assert_eq!(document["activation"], json!("stale"), "{}", report(&out));
    assert_eq!(
        text(&document, "runningSha256"),
        executing_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document, "publishedSha256"),
        published_sha,
        "{}",
        report(&out)
    );
    // The self-report is the only authority here: /proc/<pid>/exe is refused
    // for a non-dumpable manager.
    assert_eq!(
        document["evidence"],
        json!("health-self-report"),
        "{}",
        report(&out)
    );
    assert_ne!(
        document["evidence"],
        json!("argv-launch-path"),
        "argv must never be a rung of the ladder: {}",
        report(&out)
    );
    assert_eq!(
        document["checks"]["argvSha256"],
        json!(published_sha),
        "the fixture must reproduce the live shape (launch path has the published bytes): {}",
        report(&out)
    );
    assert_eq!(
        document["checks"]["argvStale"],
        json!(true),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["checks"]["argvEvidence"],
        json!("recorded-only"),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["checks"]["procExeSha256"],
        json!(""),
        "{}",
        report(&out)
    );
    assert!(
        !text(&document["checks"], "procExeUnreadable").is_empty(),
        "an unreadable image must be reported, not silently dropped: {}",
        report(&out)
    );
}

/// (2) A self-report that equals the published digest is the positive case.
#[test]
fn a_self_report_equal_to_the_published_digest_is_active() {
    let root = scratch("self-report-active");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let stub = supervisor(StubState {
        manager_pid: 4242,
        reported: Some(published_sha.clone()),
        reload_status: 202,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 4242, &published, None);
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(document["active"], json!(true), "{}", report(&out));
    assert_eq!(document["activation"], json!("active"), "{}", report(&out));
    assert_eq!(
        text(&document, "runningSha256"),
        published_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        document["evidence"],
        json!("health-self-report"),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["checks"]["argvStale"],
        json!(false),
        "{}",
        report(&out)
    );
}

/// (3) No self-report and no readable image: `unmeasurable`. A launch path that
/// has the published bytes must not be read as `active`, and a digest cannot be
/// compared at all, so it must not be `stale` either.
#[test]
fn an_unreachable_supervisor_is_unmeasurable_never_active_and_never_stale() {
    let root = scratch("unreachable");
    let published = published_manager(&root);
    // The launch path holds the published bytes and /proc/<pid>/exe is
    // unreadable: the launch path is all the old ladder had.
    let proc_root = fake_proc(&root, 5151, &published, None);
    let out = measure(&root, &dead_url(), &proc_root, Some(5151));
    assert_eq!(out.status.code(), Some(4), "{}", report(&out));

    let document = verdict(&out);
    assert_eq!(document["active"], json!(false), "{}", report(&out));
    assert_eq!(
        document["reason"],
        json!("unmeasurable"),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["activation"],
        json!("unmeasured"),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["healthReachable"],
        json!(false),
        "{}",
        report(&out)
    );
    assert_eq!(document["evidence"], json!("none"), "{}", report(&out));
    assert_eq!(text(&document, "runningSha256"), "", "{}", report(&out));
    let detail = text(&document, "detail");
    assert!(detail.contains("unreachable"), "{}", report(&out));
    assert!(
        detail.contains("is not evidence"),
        "the verdict must say why the launch path is not evidence: {}",
        report(&out)
    );
}

/// (3b) `/health` down but a pid is known and its image is readable: the kernel
/// link is a real measurement, so the verdict is still decided (this is the
/// offline measurement mode the receipt tests use).
#[test]
fn an_unreachable_supervisor_still_measures_a_named_pid_from_the_kernel_link() {
    let root = scratch("unreachable-named-pid");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let proc_root = fake_proc(&root, 5353, &published, Some(&published));
    let out = measure(&root, &dead_url(), &proc_root, Some(5353));
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(
        document["healthReachable"],
        json!(false),
        "{}",
        report(&out)
    );
    assert_eq!(document["active"], json!(true), "{}", report(&out));
    assert_eq!(document["evidence"], json!("proc-exe"), "{}", report(&out));
    assert_eq!(
        document["discoveredBy"],
        json!("explicit-pid"),
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document, "runningSha256"),
        published_sha,
        "{}",
        report(&out)
    );
}

/// (3c) With `/health` down and no `--pid`, a single `tofu-manager` process of
/// this project is the one to measure; two of them are ambiguous and therefore
/// unmeasurable, never a guess.
#[test]
fn the_process_census_names_the_manager_when_health_is_unreachable() {
    let root = scratch("census");
    let published = published_manager(&root);
    let proc_root = fake_proc(&root, 5454, &published, Some(&published));
    let out = measure(&root, &dead_url(), &proc_root, None);
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(
        document["discoveredBy"],
        json!("census"),
        "{}",
        report(&out)
    );
    assert_eq!(document["evidence"], json!("proc-exe"), "{}", report(&out));
    assert_eq!(document["active"], json!(true), "{}", report(&out));

    // A second manager of the same project makes the choice a guess.
    let second = fake_proc(&root, 5455, &published, Some(&published));
    assert_eq!(second, proc_root, "the second entry joins the same census");
    let ambiguous = measure(&root, &dead_url(), &proc_root, None);
    assert_eq!(ambiguous.status.code(), Some(4), "{}", report(&ambiguous));
    let document = verdict(&ambiguous);
    assert_eq!(
        document["reason"],
        json!("unmeasurable"),
        "{}",
        report(&ambiguous)
    );
    assert_eq!(document["active"], json!(false), "{}", report(&ambiguous));
    assert_eq!(
        document["candidates"].as_array().map(|c| c.len()),
        Some(2),
        "{}",
        report(&ambiguous)
    );
}

/// (4) A launch path naming an OLD release is a note, not a verdict: the
/// executing image is still the published one.
#[test]
fn a_stale_launch_path_does_not_change_an_active_verdict() {
    let root = scratch("stale-argv");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let old_release = root
        .join("data")
        .join("releases")
        .join("manager")
        .join("old-slot")
        .join("tofu-manager");
    write_executable(
        &old_release,
        "#!/bin/sh\nexit 0\n# an old published manager\n",
    );
    assert_ne!(sha256(&old_release), published_sha);

    let stub = supervisor(StubState {
        manager_pid: 6262,
        reported: Some(published_sha.clone()),
        reload_status: 202,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 6262, &old_release, None);
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(document["active"], json!(true), "{}", report(&out));
    assert_eq!(
        document["checks"]["argvStale"],
        json!(true),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["checks"]["argvSha256"],
        json!(sha256(&old_release)),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["evidence"],
        json!("health-self-report"),
        "{}",
        report(&out)
    );
}

/// (5) `/proc/<pid>/exe` is a genuine rung when `/health` answers but reports no
/// digest for the pid; it still has to equal the published digest.
#[test]
fn the_kernel_link_is_the_rung_when_health_reports_no_digest() {
    let root = scratch("proc-exe-rung");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let stub = supervisor(StubState {
        manager_pid: 7373,
        reported: None,
        reload_status: 202,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 7373, &published, Some(&published));
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(document["active"], json!(true), "{}", report(&out));
    assert_eq!(document["evidence"], json!("proc-exe"), "{}", report(&out));
    assert_eq!(
        text(&document, "runningSha256"),
        published_sha,
        "{}",
        report(&out)
    );
}

/// (6) Two self-`exe` sources that disagree are not a verdict: never active.
#[test]
fn two_disagreeing_self_exe_sources_are_unmeasurable() {
    let root = scratch("conflict");
    let published = published_manager(&root);
    let running = running_image(&root);
    let stub = supervisor(StubState {
        manager_pid: 8484,
        reported: Some(sha256(&running)),
        ..StubState::default()
    });
    // /health says one image; the kernel link says another.
    let proc_root = fake_proc(&root, 8484, &published, Some(&published));
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(out.status.code(), Some(4), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(document["active"], json!(false), "{}", report(&out));
    assert_eq!(
        document["reason"],
        json!("unmeasurable"),
        "{}",
        report(&out)
    );
    assert_eq!(document["evidence"], json!("conflict"), "{}", report(&out));
    assert_eq!(
        document["checks"]["evidenceConflict"],
        json!(true),
        "{}",
        report(&out)
    );
}

/// (7) `activate` on a stale manager reloads in place, then RE-MEASURES and
/// reports the new digest instead of claiming success.
#[test]
fn activate_reloads_a_stale_manager_and_reports_the_new_digest() {
    let root = scratch("reload-effective");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let running = running_image(&root);
    let running_sha = sha256(&running);
    let stub = supervisor(StubState {
        manager_pid: 9595,
        reported: Some(running_sha.clone()),
        after_reload: Some(published_sha.clone()),
        reload_status: 202,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 9595, &running, None);
    let out = activate(&root, &stub.url, &proc_root, 10);
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(document["active"], json!(true), "{}", report(&out));
    assert_eq!(
        document["recovery"]["reloadAttempted"],
        json!(true),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["recovery"]["reloadAccepted"],
        json!(true),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["recovery"]["reloadHttpStatus"],
        json!("202"),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["recovery"]["reloaded"],
        json!(true),
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document["recovery"], "beforeSha256"),
        running_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document["recovery"], "afterSha256"),
        published_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document, "runningSha256"),
        published_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        stub.calls(),
        1,
        "the prover must reload once, not once per poll: {}",
        report(&out)
    );
    // The reload request must carry the fingerprint the published binary
    // reported, so a manager built from other sources refuses it.
    let payload = stub.state.lock().unwrap().reload_payload.clone();
    assert!(
        payload.contains(FINGERPRINT),
        "the reload request must carry the published fingerprint: {payload}"
    );
}

/// (8) A reload the supervisor accepts but that does not change the executing
/// image must stay `active: false`, with both digests and the reason.
#[test]
fn activate_reports_both_digests_when_the_reload_does_not_change_the_image() {
    let root = scratch("reload-ineffective");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let running = running_image(&root);
    let running_sha = sha256(&running);
    let stub = supervisor(StubState {
        manager_pid: 1060,
        reported: Some(running_sha.clone()),
        after_reload: None,
        reload_status: 202,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 1060, &running, None);
    let out = activate(&root, &stub.url, &proc_root, 3);
    assert_eq!(
        out.status.code(),
        Some(3),
        "an accepted reload that did not change the image is still stale: {}",
        report(&out)
    );
    let document = verdict(&out);
    assert_eq!(document["active"], json!(false), "{}", report(&out));
    assert_eq!(document["reason"], json!("stale"), "{}", report(&out));
    assert_eq!(
        text(&document, "publishedSha256"),
        published_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document, "runningSha256"),
        running_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        document["recovery"]["reloadAttempted"],
        json!(true),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["recovery"]["reloadHttpStatus"],
        json!("202"),
        "{}",
        report(&out)
    );
    assert_eq!(
        document["recovery"]["reloaded"],
        json!(false),
        "an accepted reload is not an effective one: {}",
        report(&out)
    );
    assert_eq!(
        text(&document["recovery"], "beforeSha256"),
        running_sha,
        "{}",
        report(&out)
    );
    assert_eq!(
        text(&document["recovery"], "afterSha256"),
        running_sha,
        "{}",
        report(&out)
    );
    assert!(
        text(&document["recovery"], "summary").contains("NOT"),
        "the report must say the executing image is not the published one: {}",
        report(&out)
    );
}

/// (9) The receipt gate: a measured `stale` manager is recorded as not active,
/// so `confirm` keeps refusing `verified`. Without this the deploy would record
/// `managerActivation: active` from a measurement that never proved it.
#[test]
fn a_stale_manager_measurement_cannot_confirm_a_verified_receipt() {
    let root = scratch("receipt-gate");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let running = running_image(&root);
    let running_sha = sha256(&running);
    // The measured live shape: the launch slot holds the published bytes and
    // /proc/<pid>/exe is refused, so the old ladder called this `active`.
    let launch_slot = root.join("slot").join("tofu-manager");
    fs::create_dir_all(launch_slot.parent().unwrap()).unwrap();
    fs::copy(&published, &launch_slot).unwrap();
    let stub = supervisor(StubState {
        manager_pid: 1170,
        reported: Some(running_sha.clone()),
        reload_status: 409,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 1170, &launch_slot, None);
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(out.status.code(), Some(3), "{}", report(&out));
    let document = verdict(&out);
    assert_eq!(
        document["evidence"],
        json!("health-self-report"),
        "{}",
        report(&out)
    );

    let slot = root.join("data").join("releases").join(SERVER_SHA);
    write_file(
        &slot.join("manifest.json"),
        &format!("{{\"sha256\":\"{SERVER_SHA}\"}}"),
    );
    let slot_arg = slot.to_string_lossy().into_owned();
    let begun = receipt(&[
        "begin",
        "--release-dir",
        &slot_arg,
        "--server-sha",
        SERVER_SHA,
        "--manager-sha",
        &published_sha,
    ]);
    assert!(begun.status.success(), "{}", report(&begun));

    let running_pid = text(&document, "runningPid").to_owned();
    let recorded = receipt(&[
        "manager",
        "--release-dir",
        &slot_arg,
        "--published-sha",
        &published_sha,
        "--running-sha",
        text(&document, "runningSha256"),
        "--running-pid",
        &running_pid,
        "--evidence",
        text(&document, "evidence"),
        "--activation",
        text(&document, "activation"),
    ]);
    assert_eq!(
        recorded.status.code(),
        Some(3),
        "the receipt refuses to record this measurement as active: {}",
        report(&recorded)
    );

    let confirmed = receipt(&[
        "confirm",
        "--release-dir",
        &slot_arg,
        "--live-digest",
        SERVER_SHA,
    ]);
    assert_eq!(
        confirmed.status.code(),
        Some(5),
        "confirm must keep refusing a manager that is not executing: {}",
        report(&confirmed)
    );
    assert!(
        String::from_utf8_lossy(&confirmed.stderr).contains("not the executing manager"),
        "{}",
        report(&confirmed)
    );

    let shown = receipt(&["show", "--release-dir", &slot_arg, "--json"]);
    assert_eq!(shown.status.code(), Some(3), "{}", report(&shown));
    let record: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(record["trust"], json!("unverified"), "{}", report(&shown));
    assert_eq!(record["managerActive"], json!(false), "{}", report(&shown));
    assert_eq!(
        record["managerActivation"],
        json!("stale"),
        "{}",
        report(&shown)
    );
    assert_eq!(
        text(&record, "managerRunningSha256"),
        running_sha,
        "the receipt keeps the measured digest: {}",
        report(&shown)
    );
}

/// The positive control for (9): the same chain records `active` and confirms
/// only when the measurement proved the published image executes.
#[test]
fn an_active_measurement_confirms_a_verified_receipt() {
    let root = scratch("receipt-confirm");
    let published = published_manager(&root);
    let published_sha = sha256(&published);
    let stub = supervisor(StubState {
        manager_pid: 1280,
        reported: Some(published_sha.clone()),
        reload_status: 202,
        ..StubState::default()
    });
    let proc_root = fake_proc(&root, 1280, &published, None);
    let out = measure(&root, &stub.url, &proc_root, None);
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    let document = verdict(&out);

    let slot = root.join("data").join("releases").join(SERVER_SHA);
    write_file(
        &slot.join("manifest.json"),
        &format!("{{\"sha256\":\"{SERVER_SHA}\"}}"),
    );
    let slot_arg = slot.to_string_lossy().into_owned();
    let begun = receipt(&[
        "begin",
        "--release-dir",
        &slot_arg,
        "--server-sha",
        SERVER_SHA,
        "--manager-sha",
        &published_sha,
    ]);
    assert!(begun.status.success(), "{}", report(&begun));
    let recorded = receipt(&[
        "manager",
        "--release-dir",
        &slot_arg,
        "--published-sha",
        &published_sha,
        "--running-sha",
        text(&document, "runningSha256"),
        "--activation",
        text(&document, "activation"),
        "--evidence",
        text(&document, "evidence"),
    ]);
    assert!(recorded.status.success(), "{}", report(&recorded));
    let confirmed = receipt(&[
        "confirm",
        "--release-dir",
        &slot_arg,
        "--live-digest",
        SERVER_SHA,
    ]);
    assert!(confirmed.status.success(), "{}", report(&confirmed));
    let shown = receipt(&["show", "--release-dir", &slot_arg, "--json"]);
    assert_eq!(shown.status.code(), Some(0), "{}", report(&shown));
    let record: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(record["managerActive"], json!(true), "{}", report(&shown));
    assert_eq!(
        record["managerActivation"],
        json!("active"),
        "{}",
        report(&shown)
    );
}
