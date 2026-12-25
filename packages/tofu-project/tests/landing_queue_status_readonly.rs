//! `landing-queue-status` is a query. It must not bootstrap a document,
//! recover or quarantine damaged bytes, create any lock file, or otherwise
//! change the repository it inspects; and missing evidence must be reported as
//! missing rather than as an empty, healthy queue.
//!
//! Every scenario runs against a real synthetic Git repository and snapshots
//! every directory entry and byte under it before and after the CLI query.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde_json::{json, Value};
use tofu_project::git_landing_engine::queue::LandingQueue;
use tofu_project::landing_ops_core::mq_atomic_write;

static DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-landing-readonly-{label}-{}-{seq}",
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

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    kind: &'static str,
    bytes: Option<Vec<u8>>,
    mode: Option<u32>,
    modified: Option<SystemTime>,
}

fn walk(root: &Path, dir: &Path, entries: &mut Vec<Entry>) {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("read_dir {}: {error}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    children.sort();
    for path in children {
        let metadata =
            fs::symlink_metadata(&path).unwrap_or_else(|e| panic!("lstat {}: {e}", path.display()));
        let relative = path
            .strip_prefix(root)
            .expect("entry under repository root")
            .to_path_buf();
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            entries.push(Entry {
                path: relative,
                kind: "dir",
                bytes: None,
                mode: mode(&metadata),
                modified: metadata.modified().ok(),
            });
            walk(root, &path, entries);
        } else if file_type.is_file() {
            entries.push(Entry {
                path: relative,
                kind: "file",
                bytes: Some(
                    fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display())),
                ),
                mode: mode(&metadata),
                modified: metadata.modified().ok(),
            });
        } else if file_type.is_symlink() {
            entries.push(Entry {
                path: relative,
                kind: "symlink",
                bytes: Some(
                    fs::read_link(&path)
                        .expect("read symlink")
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                ),
                mode: None,
                modified: metadata.modified().ok(),
            });
        } else {
            entries.push(Entry {
                path: relative,
                kind: "other",
                bytes: None,
                mode: mode(&metadata),
                modified: metadata.modified().ok(),
            });
        }
    }
}

#[cfg(unix)]
fn mode(metadata: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.mode())
}

#[cfg(not(unix))]
fn mode(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

fn snapshot(root: &Path) -> Vec<Entry> {
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries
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

fn base_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(key, _)| !key.to_ascii_uppercase().starts_with("GIT_"))
        .collect()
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

fn queue_document(main: &Path) -> PathBuf {
    main.join(".git").join("tofu-merge-queue.json")
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs() as i64
}

fn bound_queue_with_records(main: &Path, records: usize) -> PathBuf {
    let env = base_env();
    let queue = LandingQueue::open(main, env).expect("open merge queue");
    for index in 0..records {
        let branch = format!("feat-{index}");
        git(main, &["branch", &branch, "main"]);
        queue
            .submit(&branch, "owner-a", 1)
            .unwrap_or_else(|error| panic!("submit {branch}: {error}"));
    }
    let path = queue_document(main);
    let mut doc: Value =
        serde_json::from_slice(&fs::read(&path).expect("read queue")).expect("parse queue");
    for index in 0..records {
        doc["records"][format!("feat-{index}")]["submittedAt"] = json!(now() - 3600);
    }
    mq_atomic_write(&path.to_string_lossy(), &doc).expect("rewrite queue document");
    path
}

fn cli_status(env: &HashMap<String, String>, args: &[&str]) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
        .args(args)
        .env_clear()
        .envs(env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tofu-project-cli");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait().expect("poll tofu-project-cli") {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("tofu-project-cli {args:?} blocked for 10s");
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let out = child.wait_with_output().expect("collect tofu-project-cli");
    assert!(
        out.status.success(),
        "tofu-project-cli {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "tofu-project-cli {:?} did not print JSON ({error}):\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn assert_query_is_read_only(main: &Path, env: &HashMap<String, String>) -> Value {
    let before = snapshot(main);
    let report = cli_status(
        env,
        &["landing-queue-status", "--into", main.to_str().unwrap()],
    );
    let after = snapshot(main);
    assert_eq!(
        before, after,
        "landing-queue-status changed the repository it only inspected"
    );
    report
}

#[test]
fn status_on_a_bound_queue_reports_it_without_changing_any_entry() {
    let tmp = TestDir::new("normal");
    let main = init_repo(tmp.path());
    let path = bound_queue_with_records(&main, 2);
    assert!(path.exists());
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["documentState"], json!("bound"), "{report}");
    assert_eq!(report["recordsKnown"], json!(true), "{report}");
    assert_eq!(report["recordsSource"], json!("primary"), "{report}");
    assert_eq!(report["pendingCount"], json!(2), "{report}");
    assert_eq!(report["strandedCount"], json!(2), "{report}");
    assert_eq!(report["driver"]["state"], json!("absent"), "{report}");
    assert_eq!(report["driver"]["lockHeld"], json!(false), "{report}");
    assert_eq!(
        report["driver"]["progress"]["state"],
        json!("stopped"),
        "{report}"
    );
    // No driver ever ran: reporting status did not invent a lock.
    assert!(!main
        .join(".git")
        .join("tofu-merge-queue.driver.lock")
        .exists());
}

#[test]
fn status_on_a_missing_queue_does_not_bootstrap_one_or_claim_an_empty_queue() {
    let tmp = TestDir::new("missing");
    let main = init_repo(tmp.path());
    let path = queue_document(&main);
    assert!(!path.exists());
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["documentState"], json!("missing"), "{report}");
    assert_eq!(report["recordsKnown"], json!(false), "{report}");
    assert_eq!(report["recordsSource"], json!("none"), "{report}");
    assert_eq!(report["pendingCount"], Value::Null, "{report}");
    assert_eq!(report["strandedCount"], Value::Null, "{report}");
    assert_eq!(report["oldestAgeSeconds"], Value::Null, "{report}");
    assert_eq!(report["driver"]["degraded"], json!(true), "{report}");
    assert!(!path.exists(), "status created the queue document");
    assert!(!main.join(".git").join("tofu-merge-queue.lock").exists());
}

#[test]
fn status_on_an_unbound_queue_reports_unbound_without_binding_or_rewriting() {
    let tmp = TestDir::new("unbound");
    let main = init_repo(tmp.path());
    let path = queue_document(&main);
    let unbound = br#"{"version":1,"records":{}}"#;
    fs::write(&path, unbound).expect("write unbound queue");
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["documentState"], json!("unbound"), "{report}");
    assert_eq!(report["recordsKnown"], json!(true), "{report}");
    assert_eq!(report["pendingCount"], json!(0), "{report}");
    assert_eq!(report["driver"]["degraded"], json!(true), "{report}");
    // The query did not write a binding, a last-known-good copy, or a lock.
    assert_eq!(fs::read(&path).expect("read queue"), unbound.to_vec());
    assert!(!main.join(".git").join("tofu-merge-queue.json.lkg").exists());
    assert!(!main.join(".git").join("tofu-merge-queue.lock").exists());
}

#[test]
fn status_on_a_corrupt_queue_leaves_quarantine_and_recovery_untouched() {
    let tmp = TestDir::new("corrupt-lkg");
    let main = init_repo(tmp.path());
    let path = bound_queue_with_records(&main, 2);
    // Keep the last-known-good copy written by mq_atomic_write, damage only
    // the primary document the way truncation or a partial write does.
    fs::write(&path, b"{\"version\":1,\"records\":{\"feat-0\":").expect("corrupt primary");
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["documentState"], json!("corrupt"), "{report}");
    assert_eq!(report["driver"]["degraded"], json!(true), "{report}");
    // There is evidence in the last-known-good copy, but it is labelled as
    // such and the primary is still reported corrupt.
    assert_eq!(report["recordsKnown"], json!(true), "{report}");
    assert_eq!(
        report["recordsSource"],
        json!("last-known-good"),
        "{report}"
    );
    assert_eq!(report["pendingCount"], json!(2), "{report}");
    assert_eq!(
        report["lastKnownGood"]["state"],
        json!("readable"),
        "{report}"
    );
}

#[test]
fn status_on_a_corrupt_queue_without_evidence_never_claims_empty_or_healthy() {
    let tmp = TestDir::new("corrupt-empty");
    let main = init_repo(tmp.path());
    let path = queue_document(&main);
    let damaged = b"{not-json";
    fs::write(&path, damaged).expect("write damaged primary");
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["documentState"], json!("corrupt"), "{report}");
    assert_eq!(report["recordsKnown"], json!(false), "{report}");
    assert_eq!(report["recordsSource"], json!("none"), "{report}");
    assert_eq!(report["pendingCount"], Value::Null, "{report}");
    assert_eq!(report["strandedCount"], Value::Null, "{report}");
    assert_eq!(report["oldestAgeSeconds"], Value::Null, "{report}");
    assert_eq!(report["driver"]["degraded"], json!(true), "{report}");
    assert_eq!(
        report["lastKnownGood"]["state"],
        json!("missing"),
        "{report}"
    );
    assert_eq!(
        fs::read(&path).expect("read damaged primary"),
        damaged.to_vec()
    );
    assert_eq!(
        fs::read_dir(main.join(".git"))
            .expect("list git dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .count(),
        0,
        "status quarantined the damaged document"
    );
    assert!(!main
        .join(".git")
        .join("tofu-merge-queue.json.recovery.jsonl")
        .exists());
}

#[test]
fn status_with_a_configured_checkout_does_not_call_a_missing_queue_healthy() {
    let tmp = TestDir::new("missing-configured");
    let main = init_repo(tmp.path());
    let integration = tmp.path().join("integration");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-qb",
            "integration",
            integration.to_str().unwrap(),
        ],
    );
    let integration = integration.canonicalize().expect("canonical integration");
    let mut env = base_env();
    env.insert(
        "TOFU_INTEGRATION_CHECKOUT".into(),
        integration.to_str().unwrap().into(),
    );

    let before = snapshot(tmp.path());
    let report = cli_status(
        &env,
        &[
            "landing-queue-status",
            "--into",
            integration.to_str().unwrap(),
        ],
    );
    let after = snapshot(tmp.path());
    assert_eq!(
        before, after,
        "status changed the repository while reporting a configured missing queue"
    );
    assert_eq!(report["documentState"], json!("missing"), "{report}");
    assert_eq!(report["pendingCount"], Value::Null, "{report}");
    assert_eq!(report["driver"]["degraded"], json!(true), "{report}");
    assert_eq!(
        report["driver"]["source"],
        json!("missing-queue-document"),
        "{report}"
    );
    assert!(!queue_document(&main).exists());
}

#[test]
fn status_and_concurrent_locks_distinguish_the_lease_from_progress() {
    let tmp = TestDir::new("driver-lock");
    let main = init_repo(tmp.path());
    let _path = bound_queue_with_records(&main, 1);
    let lock_path = main.join(".git").join("tofu-merge-queue.driver.lock");
    let lease = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(&lock_path)
        .expect("create driver lock");
    lease.lock_exclusive().expect("hold driver lease");
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["driver"]["state"], json!("live"), "{report}");
    assert_eq!(report["driver"]["lockHeld"], json!(true), "{report}");
    // Holding the lease is reported as a lease, not as proven progress.
    assert_eq!(
        report["driver"]["progress"]["state"],
        json!("unverified"),
        "{report}"
    );
    drop(lease);
}

#[test]
fn status_does_not_wait_for_the_state_lock_on_a_missing_queue() {
    let tmp = TestDir::new("state-lock");
    let main = init_repo(tmp.path());
    let lock_path = main.join(".git").join("tofu-merge-queue.lock");
    let guard = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(&lock_path)
        .expect("create state lock");
    guard.lock_exclusive().expect("hold state lock");
    let env = base_env();

    let report = assert_query_is_read_only(&main, &env);
    assert_eq!(report["documentState"], json!("missing"), "{report}");
    assert_eq!(report["pendingCount"], Value::Null, "{report}");
    drop(guard);
}
