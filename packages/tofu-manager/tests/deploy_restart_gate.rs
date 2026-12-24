#![cfg(unix)]
//! The deploy restart gate reads the supervisor's HTTP answer, not curl's exit.
//!
//! `scripts/deploy_local.sh` publishes a release and then asks the supervisor to
//! restart the worker onto it (`scripts/supervisor_restart.sh`). The request is
//! the only mutating step in the deploy that is confirmed by a transport the
//! server tears down as part of answering it: the restart route replies and the
//! connection goes away with the worker it just replaced.
//!
//! On 2026-12-12 the deploy of `a358ce01f` recorded `state=failed` for a restart
//! that had succeeded — `/health` reported the published digest and a new pid —
//! because the call site treated curl's exit as the verdict even after it had
//! captured `200` (`curl: (23) Failure writing output to destination` against a
//! `mktemp` sink that the worker's scratch reaper deleted mid-request). These
//! tests drive the gate with a stub `curl` on a scratch `PATH`, so every case
//! is decided without a live supervisor:
//!
//! 1. a parsed `200`/`202` is accepted even when the transport then fails with
//!    `23` (write error), `18` (closed with outstanding data) or `56` (reset),
//! 2. the request needs no writable temporary path at all, and
//! 3. a request that produced no parsable status, or an answer that says the
//!    restart was refused, still stops the deploy (fail-closed).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DIGEST: &str = "3c26da1a8ef1f870714b7df2fae346c9ada81604e2f187e5bdbc9f32ef567faf";

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(name)
}

fn scratch(label: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("tofu-restart-gate-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

/// Install a scripted `curl` in `<root>/bin` and return that directory, to be
/// prepended to `PATH` for the gate.
fn stub_curl(root: &Path, body: &str) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    write_executable(&bin.join("curl"), body);
    bin
}

fn run_gate(bin: &Path, tmpdir: &Path) -> Output {
    let mut path = bin.to_string_lossy().into_owned();
    if let Some(existing) = std::env::var_os("PATH") {
        path.push(':');
        path.push_str(&existing.to_string_lossy());
    }
    Command::new("bash")
        .arg(script("supervisor_restart.sh"))
        .args([
            "--supervisor".to_owned(),
            "http://127.0.0.1:1".to_owned(),
            "--server".to_owned(),
            "http://127.0.0.1:2".to_owned(),
            "--expected-sha".to_owned(),
            DIGEST.to_owned(),
            "--project".to_owned(),
            tmpdir.to_string_lossy().into_owned(),
        ])
        .env("PATH", path)
        .env("TMPDIR", tmpdir)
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

/// The restart request pins the exact published server digest. Without the pin
/// a supervisor whose checkout HEAD moved after publishing rebuilds from HEAD
/// instead of booting the published (or rolled-back) slot.
#[test]
fn the_restart_request_pins_the_expected_server_digest() {
    let root = scratch("payload");
    let payload_path = root.join("payload.json");
    let bin = stub_curl(
        &root,
        &format!(
            "#!/bin/sh\n\
             while [ \"$#\" -gt 0 ]; do\n\
               if [ \"$1\" = \"--data-binary\" ]; then printf '%s' \"$2\" > '{}'; fi\n\
               shift\n\
             done\n\
             printf '200'\nexit 0\n",
            payload_path.to_string_lossy()
        ),
    );
    let out = run_gate(&bin, &root);
    assert!(out.status.success(), "{}", report(&out));
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&payload_path).unwrap()).unwrap();
    assert_eq!(
        payload["expectedBinarySha256"],
        serde_json::json!(DIGEST),
        "the restart must pin the published server digest: {payload}"
    );
    assert_eq!(
        payload["source"],
        serde_json::json!("release-server"),
        "the restart must keep its release-server provenance: {payload}"
    );
    assert!(
        payload["requesterPid"].as_u64().is_some_and(|pid| pid > 1),
        "the restart must name its caller process so a self-referential session \
         attempt is excluded from the hold and spared by the drain: {payload}"
    );
}

/// (1) The 2026-12-12 failure: curl read `200` off the supervisor, then failed
/// to write the body to a sink that had been deleted underneath it. The restart
/// happened; the deploy must continue to the digest and smoke gates.
#[test]
fn a_parsed_200_survives_a_write_error_after_the_answer() {
    let root = scratch("write-error");
    let bin = stub_curl(&root, "#!/bin/sh\nprintf '200'\nexit 23\n");
    let out = run_gate(&bin, &root);
    assert!(
        out.status.success(),
        "a parsed 200 is the supervisor's answer and must not be read as a refused restart: {}",
        report(&out)
    );
}

/// The same rule for every transport code a closing connection produces.
#[test]
fn a_parsed_200_survives_a_connection_error_after_the_answer() {
    for code in [7, 18, 23, 56] {
        let root = scratch(&format!("transport-{code}"));
        let bin = stub_curl(&root, &format!("#!/bin/sh\nprintf '202'\nexit {code}\n"));
        let out = run_gate(&bin, &root);
        assert!(
            out.status.success(),
            "a parsed 202 must be accepted whatever the transport exit ({code}): {}",
            report(&out)
        );
    }
}

/// (2) The sink is what failed on 2026-12-12: the deploy must not need one.
#[test]
fn the_restart_request_needs_no_writable_temporary_path() {
    let root = scratch("read-only-tmp");
    let bin = stub_curl(&root, "#!/bin/sh\nprintf '200'\nexit 23\n");
    let tmpdir = root.join("tmp");
    fs::create_dir_all(&tmpdir).unwrap();
    let mut permissions = fs::metadata(&tmpdir).unwrap().permissions();
    permissions.set_mode(0o500);
    fs::set_permissions(&tmpdir, permissions).unwrap();
    let out = run_gate(&bin, &tmpdir);
    let mut permissions = fs::metadata(&tmpdir).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&tmpdir, permissions).unwrap();
    assert!(
        out.status.success(),
        "the restart request must not depend on a writable temporary file: {}",
        report(&out)
    );
}

/// (3) Fail-closed: no parsable status, no restart. A deploy that cannot say
/// what the supervisor answered must not proceed to smoke a worker it never
/// asked to restart.
#[test]
fn a_request_without_a_status_still_fails_the_deploy() {
    let root = scratch("no-status");
    let bin = stub_curl(&root, "#!/bin/sh\nexit 7\n");
    let out = run_gate(&bin, &root);
    assert!(
        !out.status.success(),
        "an unanswered restart request must abort the deploy: {}",
        report(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no HTTP status"),
        "the abort must name the missing status: {}",
        report(&out)
    );
}

#[test]
fn a_refused_status_still_fails_the_deploy() {
    let root = scratch("refused");
    let bin = stub_curl(&root, "#!/bin/sh\nprintf '500'\nexit 0\n");
    let out = run_gate(&bin, &root);
    assert!(
        !out.status.success(),
        "a 500 answer is a refused restart: {}",
        report(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("500"),
        "the abort must name the status: {}",
        report(&out)
    );
}

/// A `409` from a supervisor that has already moved the worker onto this digest
/// is the same outcome as a `202`: the restart this deploy asked for exists.
#[test]
fn a_409_from_a_supervisor_already_on_the_digest_is_accepted() {
    let root = scratch("already-live");
    let bin = stub_curl(
        &root,
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n  *api/health*) printf '%s' '{{\"codeFingerprint\":{{\"digest\":\"{DIGEST}\"}}}}'; exit 0 ;;\nesac\nprintf '409'\nexit 0\n"
        ),
    );
    let out = run_gate(&bin, &root);
    assert!(
        out.status.success(),
        "a 409 for the digest the worker already serves must not fail the deploy: {}",
        report(&out)
    );
}

/// A `409` for a worker that is *not* on this digest is a busy lifecycle: it is
/// retried once, and the retry's answer decides.
#[test]
fn a_409_for_another_digest_is_retried_once() {
    let root = scratch("busy-retry");
    let counter = root.join("count");
    let counter_path = counter.to_string_lossy().into_owned();
    let body = format!(
        "#!/bin/sh\n\
         case \"$*\" in\n  *api/health*) printf '%s' '{{\"codeFingerprint\":{{\"digest\":\"bbced6cf\"}}}}'; exit 0 ;;\nesac\n\
         n=$(cat '{counter_path}' 2>/dev/null || echo 0)\n\
         n=$((n + 1))\n\
         printf '%s' \"$n\" >'{counter_path}'\n\
         if [ \"$n\" -ge 2 ]; then printf '202'; else printf '409'; fi\n\
         exit 0\n"
    );
    let bin = stub_curl(&root, &body);
    let out = run_gate(&bin, &root);
    assert!(
        out.status.success(),
        "the single retry after a busy 409 must be able to accept the restart: {}",
        report(&out)
    );
    assert_eq!(
        fs::read_to_string(&counter).unwrap_or_default(),
        "2",
        "{}",
        report(&out)
    );
}
