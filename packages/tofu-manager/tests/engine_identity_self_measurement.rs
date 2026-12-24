//! The receipt's `engine-identity` gate may only call an engine verified from a
//! measurement of the RUNNING image — never from a plan document.
//!
//! `data/execution-service.json` used to carry the engine's identity as the
//! manager's `plan.binarySha256`, written before `exec` by hashing the published
//! *path* (`tofu-manager/src/resident.rs::prepare_rust_execution_plan`). Measured
//! on this host: that field names the file the manager intended to start, so a
//! replaced slot, a record left behind by a dead engine, or a pid some other
//! process now owns all leave it intact while different bytes execute — and
//! `reverify` still wrote `verified`. The engine therefore publishes
//! `executableSha256 = sha256(/proc/self/exe)` (the measurement the server
//! publishes as `/api/health.codeFingerprint.digest`), and the gate accepts
//! nothing else: no self-measurement is a refusal, not a fallback, and the
//! record must belong to the live pid that wrote it.
//!
//! Each test below drives the real `scripts/deploy_receipt.sh reverify` against a
//! scratch release slot. `a_plan_digest_...` is the exact shape the old gate
//! passed (published `plan.binarySha256`, different executing image), which is
//! also the red case: against `021e60825`/`04543e7a2`'s gate it exits 0.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};

/// A release slot name is the published server digest in production; any 64-hex
/// name works here because the fixture writes the bytes it names.
const SLOT: &str = "3f7ab57b0f8d4c0d9d2e1a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
const SERVER_BYTES: &str = "#!/bin/sh\n# the published server\nexit 0\n";
const ENGINE_BYTES: &str = "#!/bin/sh\n# the published engine\nexit 0\n";
/// The image an engine from an EARLIER release executes.
const STALE_ENGINE_BYTES: &str = "#!/bin/sh\n# the engine that is still running\nexit 0\n";
/// The engine process the record describes. No real process is needed: the gate
/// reads `<proc>/<pid>/stat` for the start ticks and never `/proc/<pid>/exe`.
const ENGINE_PID: u32 = 4242;

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(name)
}

fn scratch(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "tofu-engine-identity-{label}-{}-{unique}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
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

fn sha256(path: &Path) -> String {
    tofu_manager::certification::sha256_file(path).unwrap()
}

/// A `/proc/<pid>/stat` line: the kernel puts the process start time in field
/// 22, after the parenthesised command name.
fn proc_stat(pid: u32, start_ticks: u64) -> String {
    format!(
        "{pid} (tofu-engine) S 1 {pid} {pid} 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 \
         {start_ticks} 28901376 1600 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n"
    )
}

struct Fixture {
    root: PathBuf,
    slot: PathBuf,
    current: PathBuf,
    execution_service: PathBuf,
    proc_root: PathBuf,
    server_sha: String,
    engine_sha: String,
    stale_engine_sha: String,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = scratch(label);
        let releases = root.join("data").join("releases");
        let slot = releases.join(SLOT);
        let current = releases.join("current");
        write_executable(&slot.join("tofu-server"), SERVER_BYTES);
        write_executable(&slot.join("tofu-engine"), ENGINE_BYTES);
        let stale = root.join("stale-engine");
        write_executable(&stale, STALE_ENGINE_BYTES);
        let server_sha = sha256(&slot.join("tofu-server"));
        let engine_sha = sha256(&slot.join("tofu-engine"));
        let stale_engine_sha = sha256(&stale);
        assert_ne!(
            stale_engine_sha, engine_sha,
            "the fixture needs two distinct engine images"
        );
        write_file(
            &slot.join("manifest.json"),
            &format!("{{\"sha256\":\"{server_sha}\",\"sourceRevision\":\"rev-engine-identity\"}}"),
        );
        std::os::unix::fs::symlink(&slot, &current).unwrap();
        let bin = root.join("bin");
        // `/api/health` answers with the published server digest, over the same
        // transport the deploy reads. The engine gate runs after it.
        write_executable(
            &bin.join("curl"),
            &format!(
                "#!/bin/sh\nout=\"\"\nwhile [ \"$#\" -gt 0 ]; do case \"$1\" in -o) out=\"$2\"; shift 2 ;; *) shift ;; esac; done\n\
                 printf '{{\"codeFingerprint\":{{\"digest\":\"{server_sha}\"}}}}' > \"$out\"\nprintf 200\n"
            ),
        );
        write_executable(&bin.join("smoke.sh"), "#!/bin/sh\nexit 0\n");
        write_executable(
            &bin.join("prover.sh"),
            "#!/bin/sh\nprintf '%s\\n' '{\"active\":true,\"evidence\":\"proc-exe\"}'\n",
        );
        let fixture = Self {
            execution_service: root.join("data").join("execution-service.json"),
            proc_root: root.join("proc"),
            root,
            slot,
            current,
            server_sha,
            engine_sha,
            stale_engine_sha,
        };
        fixture.arm_receipt();
        fixture
    }

    fn bin(&self, name: &str) -> PathBuf {
        self.root.join("bin").join(name)
    }

    /// An aborted deploy whose release is live: the state `reverify` exists for.
    fn arm_receipt(&self) {
        let slot_arg = self.slot.to_string_lossy().into_owned();
        let begun = self.run(&[
            "begin",
            "--release-dir",
            &slot_arg,
            "--server-sha",
            &self.server_sha,
            "--revision",
            "rev-engine-identity",
        ]);
        assert!(begun.status.success(), "{}", report(&begun));
        let failed = self.run(&[
            "fail",
            "--release-dir",
            &slot_arg,
            // The abort the verb exists for: the release DID go live (that is what
            // the engine record below proves), so the receipt says `unverified` —
            // `failed` is reserved for a deploy that measured nothing serving, and
            // a retry driver reads it as "safe to re-run".
            "--published-live",
            "true",
            "--detail",
            "bookkeeping abort after the release went live",
        ]);
        assert!(failed.status.success(), "{}", report(&failed));
        assert_eq!(
            self.recorded()["state"],
            json!("unverified"),
            "the fixture starts from the receipt reverify must re-derive"
        );
    }

    fn receipt_path(&self) -> PathBuf {
        self.slot.join("deploy-receipt.json")
    }

    fn recorded(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.receipt_path()).unwrap()).unwrap()
    }

    /// The engine's own record, as the live engine would have written it.
    fn publish_state(&self, record: Value) {
        write_file(
            &self.execution_service,
            &format!("{}\n", serde_json::to_string_pretty(&record).unwrap()),
        );
    }

    /// A synthetic `/proc` holding exactly the pid the record claims, with the
    /// start ticks the record claims. `None` removes the pid: the engine is dead.
    fn fake_proc(&self, pid: u32, start_ticks: Option<u64>) {
        let entry = self.proc_root.join(pid.to_string());
        let _ = fs::remove_dir_all(&entry);
        if let Some(ticks) = start_ticks {
            write_file(&entry.join("stat"), &proc_stat(pid, ticks));
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new("bash")
            .arg(script("deploy_receipt.sh"))
            .args(args)
            .env("DEPLOY_RECEIPT_CURL", self.bin("curl"))
            .env("DEPLOY_RECEIPT_PROC_ROOT", &self.proc_root)
            .output()
            .unwrap()
    }

    fn reverify(&self) -> Output {
        let slot_arg = self.slot.to_string_lossy().into_owned();
        let project = self.root.to_string_lossy().into_owned();
        let smoke = self.bin("smoke.sh").to_string_lossy().into_owned();
        let prover = self.bin("prover.sh").to_string_lossy().into_owned();
        let service = self.execution_service.to_string_lossy().into_owned();
        self.run(&[
            "reverify",
            "--release-dir",
            &slot_arg,
            "--project",
            &project,
            "--server",
            "http://127.0.0.1:9",
            "--smoke-script",
            &smoke,
            "--prover",
            &prover,
            "--execution-service",
            &service,
        ])
    }

    fn engine_record(&self, measured: Option<&str>, plan_claim: &str, state: &str) -> Value {
        let mut record = json!({
            "format": "tofu.execution-service/v1",
            "state": state,
            "pid": ENGINE_PID,
            "processStartTime": 987_654_321,
            "implementation": "rust",
            "plan": {
                "binary": self.slot.join("tofu-engine").to_string_lossy(),
                "binarySha256": plan_claim,
            },
        });
        if let Some(digest) = measured {
            record["executableSha256"] = json!(digest);
            record["executableMeasuredBy"] = json!("proc-self-exe");
        }
        record
    }
}

fn report(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stderr_text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The accept case: the engine measured its own image, and the record is bound
/// to the live pid that wrote it. This is the only shape that may verify.
#[test]
fn an_engine_that_measured_its_own_image_verifies_the_receipt() {
    let fixture = Fixture::new("self-measured");
    fixture.fake_proc(ENGINE_PID, Some(987_654_321));
    fixture.publish_state(fixture.engine_record(
        Some(&fixture.engine_sha),
        &fixture.engine_sha,
        "ready",
    ));

    // The Gate only runs against the PUBLISHED slot, so the fixture publishes it.
    assert_eq!(
        fs::canonicalize(&fixture.current).unwrap(),
        fs::canonicalize(&fixture.slot).unwrap()
    );

    let out = fixture.reverify();
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));

    let recorded = fixture.recorded();
    assert_eq!(recorded["state"], json!("verified"), "{}", report(&out));
    assert_eq!(
        recorded["reverify"]["measured"]["engineExecutingSha256"],
        json!(fixture.engine_sha),
        "the receipt records the digest the engine measured from its own image: {}",
        report(&out)
    );
    assert_eq!(
        recorded["reverify"]["measured"]["engineMeasuredBy"],
        json!("proc-self-exe"),
        "{}",
        report(&out)
    );
    assert_eq!(
        recorded["reverify"]["measured"]["enginePid"],
        json!(ENGINE_PID)
    );
    let gate = &recorded["reverify"]["gates"]["engine-identity"];
    assert_eq!(gate["ok"], json!(true), "{}", report(&out));
    assert_eq!(gate["executing"], json!(fixture.engine_sha));
    assert_eq!(
        gate["planClaim"]["evidence"],
        json!("recorded-only"),
        "the plan digest is kept as a claim, never as the evidence: {}",
        report(&out)
    );
    // The receipt names the published image and the executing image as the same
    // bytes — which is what "the engine is executing the published bytes" means.
    assert_eq!(
        recorded["reverify"]["measured"]["engineSha256"],
        recorded["reverify"]["measured"]["engineExecutingSha256"]
    );
    assert!(
        recorded["reverify"]["measured"]["engineSha256"]
            .as_str()
            .unwrap_or("")
            .ne(&fixture.stale_engine_sha),
        "{}",
        report(&out)
    );
}

/// The red case. `plan.binarySha256` claims the published engine while the
/// executing image measured itself as something else. The gate this replaces
/// read the plan, so it verified exactly this record; the self-measurement
/// refuses it, and names why the plan could not have caught it.
#[test]
fn a_plan_digest_cannot_stand_in_for_the_executing_engine() {
    let fixture = Fixture::new("plan-proxy");
    fixture.fake_proc(ENGINE_PID, Some(987_654_321));
    fixture.publish_state(fixture.engine_record(
        Some(&fixture.stale_engine_sha),
        &fixture.engine_sha,
        "ready",
    ));
    let before = fs::read_to_string(fixture.receipt_path()).unwrap();

    let out = fixture.reverify();
    assert_eq!(
        out.status.code(),
        Some(6),
        "a stale image must not verify: {}",
        report(&out)
    );
    let stderr = stderr_text(&out);
    assert!(
        stderr.contains("refused at gate 'engine-identity'"),
        "the refusal names its gate: {}",
        report(&out)
    );
    assert!(
        stderr.contains(&fixture.stale_engine_sha[..12])
            && stderr.contains(&fixture.engine_sha[..12]),
        "the refusal names both images: {}",
        report(&out)
    );
    assert!(
        stderr.contains("plan document claims the published digest"),
        "the refusal names the plan-as-evidence mistake: {}",
        report(&out)
    );
    let after = fs::read_to_string(fixture.receipt_path()).unwrap();
    assert_eq!(before, after, "a refused reverify writes nothing at all");
    assert_eq!(fixture.recorded()["state"], json!("unverified"));
}

/// The pre-fix shape: the record carries only the manager's plan digest, which
/// happens to equal the published engine. That is a digest of a path, so it says
/// nothing about the running image and cannot be promoted to evidence.
#[test]
fn a_record_without_a_self_measurement_cannot_be_verified() {
    let fixture = Fixture::new("no-measurement");
    fixture.fake_proc(ENGINE_PID, Some(987_654_321));
    fixture.publish_state(fixture.engine_record(None, &fixture.engine_sha, "ready"));
    let before = fs::read_to_string(fixture.receipt_path()).unwrap();

    let out = fixture.reverify();
    assert_eq!(out.status.code(), Some(6), "{}", report(&out));
    let stderr = stderr_text(&out);
    assert!(
        stderr.contains("published no measurement of its own image"),
        "{}",
        report(&out)
    );
    assert!(
        stderr.contains("plan.binarySha256"),
        "the refusal must say the plan digest cannot stand in: {}",
        report(&out)
    );
    assert_eq!(before, fs::read_to_string(fixture.receipt_path()).unwrap());
}

/// A record left behind by an engine that has since died describes no live
/// engine, so its measurement is not a measurement of anything.
#[test]
fn a_dead_engine_pid_cannot_speak_for_the_published_digest() {
    let fixture = Fixture::new("dead-engine");
    fixture.fake_proc(ENGINE_PID, None);
    fixture.publish_state(fixture.engine_record(
        Some(&fixture.engine_sha),
        &fixture.engine_sha,
        "ready",
    ));

    let out = fixture.reverify();
    assert_eq!(out.status.code(), Some(6), "{}", report(&out));
    assert!(
        stderr_text(&out).contains("no such process is running"),
        "{}",
        report(&out)
    );
    assert_eq!(fixture.recorded()["state"], json!("unverified"));
}

/// The pid exists but belongs to a different process now (`processStartTime`
/// mismatch): the same trap as a bound-but-reused pid record.
#[test]
fn a_reused_pid_cannot_speak_for_the_published_digest() {
    let fixture = Fixture::new("reused-pid");
    fixture.fake_proc(ENGINE_PID, Some(987_654_322));
    fixture.publish_state(fixture.engine_record(
        Some(&fixture.engine_sha),
        &fixture.engine_sha,
        "ready",
    ));

    let out = fixture.reverify();
    assert_eq!(out.status.code(), Some(6), "{}", report(&out));
    assert!(
        stderr_text(&out).contains("that pid now runs a different process"),
        "{}",
        report(&out)
    );
}

/// A manager-prepublished record (`state: starting`, no measurement) is not a
/// serving engine even when someone hand-writes a digest into it.
#[test]
fn a_starting_record_is_not_a_serving_engine() {
    let fixture = Fixture::new("starting");
    fixture.fake_proc(ENGINE_PID, Some(987_654_321));
    fixture.publish_state(fixture.engine_record(
        Some(&fixture.engine_sha),
        &fixture.engine_sha,
        "starting",
    ));

    let out = fixture.reverify();
    assert_eq!(out.status.code(), Some(6), "{}", report(&out));
    assert!(
        stderr_text(&out).contains("not 'ready'"),
        "{}",
        report(&out)
    );
}

/// The same accept case against the real `/proc`: the liveness binding reads the
/// kernel's own start ticks for a pid that is actually running, so a passing
/// receipt names a live process rather than a synthetic tree.
#[cfg(target_os = "linux")]
#[test]
fn the_liveness_binding_holds_against_the_real_proc() {
    let fixture = Fixture::new("real-proc");
    let mut child = Command::new("sleep")
        .arg("60")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("a live child to stand in for the engine");
    let pid = child.id();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 2..].split(' ').collect();
    let start_ticks: u64 = fields[19].parse().unwrap();
    let mut record = fixture.engine_record(Some(&fixture.engine_sha), &fixture.engine_sha, "ready");
    record["pid"] = json!(pid);
    record["processStartTime"] = json!(start_ticks);
    fixture.publish_state(record);

    // The default proc root (the real one) must accept it.
    let slot_arg = fixture.slot.to_string_lossy().into_owned();
    let project = fixture.root.to_string_lossy().into_owned();
    let smoke = fixture.bin("smoke.sh").to_string_lossy().into_owned();
    let prover = fixture.bin("prover.sh").to_string_lossy().into_owned();
    let service = fixture.execution_service.to_string_lossy().into_owned();
    let out = Command::new("bash")
        .arg(script("deploy_receipt.sh"))
        .args([
            "reverify",
            "--release-dir",
            &slot_arg,
            "--project",
            &project,
            "--server",
            "http://127.0.0.1:9",
            "--smoke-script",
            &smoke,
            "--prover",
            &prover,
            "--execution-service",
            &service,
        ])
        .env("DEPLOY_RECEIPT_CURL", fixture.bin("curl"))
        .env_remove("DEPLOY_RECEIPT_PROC_ROOT")
        .output()
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    assert_eq!(fixture.recorded()["state"], json!("verified"));
    assert_eq!(
        fixture.recorded()["reverify"]["measured"]["enginePid"],
        json!(pid),
        "{}",
        report(&out)
    );
}
