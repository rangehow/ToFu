//! Behavioural tests for the two reports that make a stranded landing intent
//! visible: `landing-queue-status` enumerates every pending intent with its age
//! and the driver verdict, and a submission receipt states whether any process
//! will merge what it just queued.
//!
//! The scenario is the one that actually happened: four branches queued into a
//! repository whose queue document is bound to its own canonical checkout while
//! no process holds `tofu-merge-queue.driver.lock`. Real Git repositories, real
//! queue documents, real CLI invocations — no mocked liveness.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_project::git_landing_engine::queue::LandingQueue;
use tofu_project::landing_ops_core::mq_atomic_write;

static DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-landing-driver-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir.canonicalize().expect("canonicalize temp test dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The environment of this process without inherited `GIT_*` overrides, so a
/// nested `git` invocation cannot be redirected to another repository.
fn base_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(key, _)| !key.to_ascii_uppercase().starts_with("GIT_"))
        .collect()
}

fn cli(env: &HashMap<String, String>, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
        .args(args)
        .env_clear()
        .envs(env)
        .output()
        .expect("spawn tofu-project-cli");
    assert!(
        out.status.success(),
        "tofu-project-cli {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "tofu-project-cli {:?} did not print one JSON report ({error}):\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after the epoch")
        .as_secs() as i64
}

fn init_repo(root: &Path) -> PathBuf {
    let main = root.join("main");
    fs::create_dir_all(&main).expect("mkdir main");
    git(&main, &["init", "-qb", "main"]);
    git(&main, &["config", "user.name", "Landing Test"]);
    git(
        &main,
        &["config", "user.email", "landing-test@example.invalid"],
    );
    fs::write(main.join("base"), "base\n").expect("write base");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "chore: initial repository"]);
    main.canonicalize().expect("canonicalize main")
}

const AGES: [i64; 4] = [7200, 5400, 3600, 1800];

/// A repository with four queued intents at four known ages and no process
/// holding the driver lease.
fn four_stranded_intents(root: &Path) -> PathBuf {
    let main = init_repo(root);
    let env = base_env();
    let queue = LandingQueue::open(&main, env.clone()).expect("open the merge queue");
    for index in 0..AGES.len() {
        let branch = format!("feat-{index}");
        git(&main, &["branch", &branch, "main"]);
        queue
            .submit(&branch, "owner-a", 1)
            .unwrap_or_else(|error| panic!("submit {branch}: {error}"));
    }
    let path = main.join(".git").join("tofu-merge-queue.json");
    let mut doc: Value =
        serde_json::from_slice(&fs::read(&path).expect("read queue")).expect("parse queue");
    for (index, age) in AGES.iter().enumerate() {
        doc["records"][format!("feat-{index}")]["submittedAt"] = json!(now() - age);
    }
    mq_atomic_write(&path.to_string_lossy(), &doc).expect("rewrite queue document");
    main
}

#[test]
fn landing_queue_status_enumerates_every_stranded_intent_with_its_age() {
    let tmp = TestDir::new("status");
    let main = four_stranded_intents(tmp.path());
    let env = base_env();

    let report = cli(
        &env,
        &["landing-queue-status", "--into", main.to_str().unwrap()],
    );

    assert_eq!(
        report["driver"]["state"],
        json!("absent"),
        "no process holds the driver lease: {report}"
    );
    assert_eq!(report["driver"]["process"], json!("serve-landing-queue"));
    assert!(
        report["driver"]["command"]
            .as_str()
            .unwrap_or_default()
            .contains("serve-landing-queue"),
        "{report}"
    );
    assert_eq!(report["pendingCount"], json!(4), "{report}");
    assert_eq!(report["strandedCount"], json!(4), "{report}");
    assert!(
        report["oldestAgeSeconds"].as_u64().unwrap_or_default() >= 7200,
        "the oldest intent is two hours old: {report}"
    );
    let records = report["records"].as_array().expect("records enumerate");
    assert_eq!(records.len(), 4, "{report}");
    for (index, age) in AGES.iter().enumerate() {
        let branch = format!("feat-{index}");
        let record = records
            .iter()
            .find(|record| record["branch"] == json!(branch))
            .unwrap_or_else(|| panic!("{branch} is enumerated: {report}"));
        assert_eq!(record["stranded"], json!(true), "{record}");
        assert!(
            record["ageSeconds"].as_u64().unwrap_or_default() >= *age as u64,
            "{branch} reports an age: {record}"
        );
    }
}

#[test]
fn queue_landing_reports_the_missing_driver_instead_of_queued() {
    let tmp = TestDir::new("submit");
    let main = four_stranded_intents(tmp.path());
    let env = base_env();
    git(&main, &["branch", "feat-late", "main"]);

    let receipt = cli(
        &env,
        &[
            "queue-landing",
            "feat-late",
            "--into",
            main.to_str().unwrap(),
            "--owner",
            "conversation",
            "--user-id",
            "1",
        ],
    );

    assert_eq!(receipt["recordState"], json!("queued"), "{receipt}");
    assert_eq!(receipt["state"], json!("blocked"), "{receipt}");
    assert_eq!(receipt["blocked"], json!(true), "{receipt}");
    assert_eq!(receipt["blockedReason"]["kind"], json!("no-driver"));
    assert_eq!(receipt["driver"]["state"], json!("absent"));
    assert_eq!(receipt["driver"]["process"], json!("serve-landing-queue"));
    assert_eq!(receipt["pendingCount"], json!(5), "{receipt}");
    assert_eq!(receipt["strandedCount"], json!(5), "{receipt}");
    // The durable intent still exists for a driver to merge: the report names
    // the missing driver, it does not discard what was queued.
    assert_eq!(receipt["branch"], json!("feat-late"));
    let doc: Value = serde_json::from_slice(
        &fs::read(main.join(".git").join("tofu-merge-queue.json")).expect("read queue"),
    )
    .expect("parse queue");
    assert_eq!(doc["records"]["feat-late"]["state"], json!("queued"));
}
