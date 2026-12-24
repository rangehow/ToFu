//! The landing binary refuses to act from a source generation it cannot match.
//!
//! Drives the real `tofu-project-cli` so the check is exercised through
//! `recover-landing` and the `landing-source-pin` diagnostic, not only through
//! library calls: the failure this prevents is that of an *executed* stale
//! binary (`target/release/tofu-project-cli` built before a landing fix merged).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

static SCRATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(prefix: &str) -> Self {
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let seq = SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}{}-{seq}", std::process::id()));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return Self(candidate),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("scratch dir: {error}"),
            }
        }
        panic!("scratch dir exhausted");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(top: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(top)
        .args(args)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
        .args(args)
        .output()
        .expect("tofu-project-cli")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

/// A checkout that carries the landing tool's crate on `main`, as the canonical
/// checkout does.
fn checkout(prefix: &str) -> Scratch {
    let scratch = Scratch::new(prefix);
    let root = scratch.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Landing Test"]);
    git(
        root,
        &["config", "user.email", "landing-test@example.invalid"],
    );
    std::fs::create_dir_all(root.join("packages/tofu-project/src")).unwrap();
    std::fs::write(root.join("one.txt"), "base\n").unwrap();
    std::fs::write(
        root.join("packages/tofu-project/Cargo.toml"),
        "[package]\nname = \"tofu-project\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/tofu-project/src/lib.rs"),
        "// landing-fix: 7b0483e45 tofu-landing-index-tree-\npub fn landing() {}\n",
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "base with the landing source"]);
    scratch
}

#[test]
fn the_diagnostic_reports_the_fixes_the_running_binary_carries() {
    let scratch = checkout("tofu-cli-source-pin-report-");
    let root = scratch.path();
    let output = cli(&["landing-source-pin", "--into", root.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("report json");
    // The binary was built elsewhere, so the fingerprints differ by design; the
    // literals are the proof that it still carries the fix.
    assert_eq!(report["status"], "built-from-another-checkout", "{report}");
    assert_eq!(report["builtFromThisCheckout"], false, "{report}");
    assert_eq!(report["checked"][0]["fix"], "7b0483e45", "{report}");
    assert_eq!(
        report["checked"][0]["literal"], "tofu-landing-index-tree-",
        "{report}"
    );
    assert!(
        report["checked"][0]["occurrencesInBinary"]
            .as_u64()
            .unwrap()
            > 0,
        "{report}"
    );
}

#[test]
fn recovery_proceeds_when_the_binary_carries_the_declared_fixes() {
    let scratch = checkout("tofu-cli-source-pin-current-");
    let root = scratch.path();
    let output = cli(&["recover-landing", "--into", root.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), r#"{"status":"no_pending_landing"}"#);
}

#[test]
fn recovery_from_a_binary_missing_a_declared_fix_refuses_and_touches_nothing() {
    let scratch = checkout("tofu-cli-source-pin-stale-");
    let root = scratch.path();
    // A fix that landed after this binary was built. The literal is assembled at
    // run time so it exists only in the checkout's source, never in this test's
    // own bytes.
    let future = ["tofu", "landing", "later", "fix9a1c"].concat();
    std::fs::write(
        root.join("packages/tofu-project/src/later.rs"),
        format!("// landing-fix: deadbeef2 {future}\npub fn later() {{ std::hint::black_box(\"{future}\"); }}\n"),
    )
    .unwrap();

    let main_before = git(root, &["rev-parse", "refs/heads/main"]);
    let status_before = git(root, &["status", "--porcelain"]);

    let output = cli(&["recover-landing", "--into", root.to_str().unwrap()]);

    assert!(!output.status.success(), "{}", stdout(&output));
    assert_eq!(stdout(&output), "", "a refusal writes no landing result");
    let text = stderr(&output);
    assert!(
        text.contains("tool-stale: landings would run pre-fix behavior"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "fix deadbeef2 (literal '{future}': 0 occurrences in this binary)"
        )),
        "{text}"
    );
    assert!(
        text.contains("cargo build --locked --release -p tofu-project --bin tofu-project-cli"),
        "{text}"
    );
    assert_eq!(git(root, &["rev-parse", "refs/heads/main"]), main_before);
    assert_eq!(git(root, &["status", "--porcelain"]), status_before);
    assert!(!root.join(".git/tofu-landing-pending.json").exists());
    assert!(!root.join(".git/index.lock").exists());

    // The same checkout recovers normally once the offending fix is gone: the
    // refusal is about this binary, and a checkout landing nothing has nothing
    // to act on.
    std::fs::remove_file(root.join("packages/tofu-project/src/later.rs")).unwrap();
    let current = cli(&["recover-landing", "--into", root.to_str().unwrap()]);
    assert!(current.status.success(), "{}", stderr(&current));
    assert_eq!(stdout(&current), r#"{"status":"no_pending_landing"}"#);
}

#[test]
fn the_diagnostic_refuses_with_the_same_named_error() {
    let scratch = checkout("tofu-cli-source-pin-diagnostic-");
    let root = scratch.path();
    let future = ["tofu", "landing", "later", "fix9a1d"].concat();
    std::fs::write(
        root.join("packages/tofu-project/src/later.rs"),
        format!("// landing-fix: deadbeef3 {future}\npub fn later() {{ std::hint::black_box(\"{future}\"); }}\n"),
    )
    .unwrap();
    let output = cli(&["landing-source-pin", "--into", root.to_str().unwrap()]);
    assert!(!output.status.success());
    let refusal: serde_json::Value = serde_json::from_str(&stderr(&output)).expect("refusal json");
    assert_eq!(refusal["error_type"], "ToolStale", "{refusal}");
    assert_eq!(
        refusal["rebuild"],
        "cargo build --locked --release -p tofu-project --bin tofu-project-cli"
    );
    assert_eq!(
        refusal["details"]["missing"][0]["literal"].as_str(),
        Some(future.as_str())
    );
}
