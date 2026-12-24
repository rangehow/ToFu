//! Behavioural tests for the boundary that made every sandboxed Worker unable to
//! land: landing's only unavoidable write is the target checkout's *working
//! tree*, and a Worker's write ruleset grants its own worktree plus the
//! checkout's `.git` (so commit objects and refs land) but not the tree.
//!
//! Measured in this deployment (Landlock, not DAC): `open(<canonical>/<dir>/.x,
//! O_CREAT)` is denied while `<canonical>/.git/.x` succeeds, so `land` used to
//! die mid-flight on `open <canonical>/<file>.git-land-<pid>: Permission denied`
//! after it had already created the merge commit. A landing that cannot write
//! the target tree must say so *before* it touches anything, name the branch and
//! the tip, and print the command a caller outside that ruleset runs.
//!
//! The denial is reproduced with mode bits here because the test process is not
//! itself confined; both denials are the same `open(..., O_CREAT)` refusal that
//! landing has to recognise instead of reporting a raw errno mid-flight.

#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use tofu_project::git_landing_engine::queue::LandingQueue;

static DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-landing-boundary-{label}-{}-{seq}",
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

/// Deny the working-tree write landing needs while leaving `.git` writable, the
/// shape of the sandbox ruleset this deployment gives a Worker.
struct ReadOnlyTree {
    path: PathBuf,
    mode: u32,
}

impl ReadOnlyTree {
    fn deny(path: &Path) -> Self {
        let mode = fs::metadata(path)
            .expect("stat the checkout root")
            .permissions()
            .mode();
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).expect("deny tree writes");
        Self {
            path: path.to_path_buf(),
            mode,
        }
    }
}

impl Drop for ReadOnlyTree {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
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

fn cli(env: &HashMap<String, String>, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
        .args(args)
        .env_clear()
        .envs(env)
        .output()
        .expect("spawn tofu-project-cli")
}

fn receipt_of(out: &Output, args: &[&str]) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "tofu-project-cli {args:?} did not print one JSON report ({error}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// A repository whose `main` checkout is the landing target and whose `topic`
/// branch changes a file in the checkout root and creates one in a new
/// directory.
fn landed_repo(root: &Path) -> PathBuf {
    let main = root.join("main");
    fs::create_dir_all(&main).expect("mkdir main");
    git(&main, &["init", "-qb", "main"]);
    git(&main, &["config", "user.name", "Landing Test"]);
    git(
        &main,
        &["config", "user.email", "landing-test@example.invalid"],
    );
    fs::write(main.join("two.txt"), "old\n").expect("write two.txt");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "chore: initial repository"]);
    git(&main, &["switch", "-qc", "topic"]);
    fs::write(main.join("two.txt"), "new\n").expect("write two.txt");
    fs::create_dir_all(main.join("created")).expect("mkdir created");
    fs::write(main.join("created/first"), "one\n").expect("write created/first");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "feat: change and create"]);
    git(&main, &["switch", "-q", "main"]);
    main.canonicalize().expect("canonicalize main")
}

#[test]
fn land_refuses_before_mutating_when_the_target_tree_is_outside_the_write_set() {
    let tmp = TestDir::new("land");
    let top = landed_repo(tmp.path());
    let env = base_env();
    let head_before = git(&top, &["rev-parse", "HEAD"]);
    let tip = git(&top, &["rev-parse", "topic"]);
    let index_before = fs::read(top.join(".git/index")).expect("read index");

    let denied = ReadOnlyTree::deny(&top);
    let args = ["land", "topic", "--into", top.to_str().unwrap()];
    let out = cli(&env, &args);
    let receipt = receipt_of(&out, &args);
    drop(denied);

    assert_eq!(
        receipt["status"],
        json!("refused"),
        "a landing that cannot write the target tree refuses: {receipt}"
    );
    assert_eq!(
        receipt["refusal"],
        json!("cannot-write-target-checkout"),
        "the refusal is typed: {receipt}"
    );
    assert_eq!(receipt["branch"], json!("topic"), "{receipt}");
    assert_eq!(
        receipt["tip"],
        json!(tip),
        "the refusal names the tip that must land: {receipt}"
    );
    assert_eq!(
        receipt["targetCheckout"],
        json!(top.to_str().unwrap()),
        "{receipt}"
    );
    let command = receipt["privilegedCommand"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_eq!(
        command,
        format!("tofu-project-cli land topic --into {}", top.display()),
        "the refusal prints the exact command a caller outside the write set runs: {receipt}"
    );
    assert!(
        out.stderr.is_empty(),
        "a refusal is a report, not a raw mid-flight error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Refused before any mutation: no merge commit, no index, no working file,
    // no recovery record.
    assert_eq!(git(&top, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&top, &["rev-parse", "main"]), head_before);
    assert_eq!(
        fs::read(top.join(".git/index")).expect("read index"),
        index_before
    );
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
    assert!(!top.join("created").exists());
    assert!(!top.join(".git").join("tofu-landing-pending.json").exists());
}

#[test]
fn checkpoint_reports_the_unwritable_checkout_instead_of_queuing_silently() {
    let tmp = TestDir::new("checkpoint");
    let top = landed_repo(tmp.path());
    let writer = tmp.path().join("writer");
    git(
        &top,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "worker/checkpoint",
            writer.to_str().unwrap(),
        ],
    );
    fs::write(writer.join("work.txt"), "work\n").expect("write work.txt");
    git(&writer, &["add", "."]);
    git(&writer, &["commit", "-qm", "feat: worker change"]);
    let writer = writer.canonicalize().expect("canonicalize writer");
    let source = git(&writer, &["rev-parse", "HEAD"]);
    let env = base_env();

    let denied = ReadOnlyTree::deny(&top);
    let receipt = LandingQueue::checkpoint(&writer, "owner-a", 1, env).expect("checkpoint");
    drop(denied);

    assert_eq!(receipt["recordState"], json!("queued"), "{receipt}");
    assert_eq!(receipt["state"], json!("blocked"), "{receipt}");
    assert_eq!(receipt["blocked"], json!(true), "{receipt}");
    assert_eq!(
        receipt["blockedReason"]["kind"],
        json!("cannot-write-target-checkout"),
        "a queue whose target this process cannot write is blocked, not queued: {receipt}"
    );
    assert_eq!(
        receipt["blockedReason"]["path"],
        json!(top.to_str().unwrap()),
        "{receipt}"
    );
    assert_eq!(
        receipt["blockedReason"]["tip"],
        json!(source),
        "the report names the tip waiting to land: {receipt}"
    );
    let command = receipt["blockedReason"]["command"]
        .as_str()
        .unwrap_or_default();
    assert!(
        command.contains(&format!("--into {}", top.display())),
        "the report prints the command a privileged caller runs: {receipt}"
    );
    assert!(
        command.contains("worker/checkpoint"),
        "the command names the branch: {receipt}"
    );
}
