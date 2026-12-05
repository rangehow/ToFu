//! Exercise the native preparation command against ordinary folders and Git.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_project::error::ProjectError;
use tofu_project::git_lanes_engine::{
    managed_references, prepare_managed_folder, ManagedFolderOptions,
};
use tofu_project::git_ops_w14e::lv_check_revision_prep_rust;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "tofu-managed-folder-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn prepare(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
        .arg("prepare-folder")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn checked(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn revision_preflight_accepts_native_checkout_and_refuses_dirty_bytes() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "--quiet"]);
    fs::write(root.join("Cargo.toml"), b"[workspace]\n").unwrap();
    git(root, &["add", "Cargo.toml"]);
    git(
        root,
        &[
            "-c",
            "user.email=native-fixture@example.invalid",
            "-c",
            "user.name=Native Fixture",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Rust-only checkout",
        ],
    );
    let head = git(root, &["rev-parse", "HEAD"]);
    let tree = git(root, &["rev-parse", "HEAD^{tree}"]);
    let top = root.to_str().unwrap();
    let env = Default::default();
    let review = lv_check_revision_prep_rust(top, "HEAD", Some(head.trim()), &env).unwrap();
    assert_eq!(
        review,
        serde_json::json!({"head": head.trim(), "ancestor": head.trim(), "tree": tree.trim()})
    );

    assert!(lv_check_revision_prep_rust(top, "nonexistent-base", Some(head.trim()), &env).is_err());
    assert!(lv_check_revision_prep_rust(top, "HEAD", Some("another-revision"), &env).is_err());
    fs::write(root.join("Cargo.toml"), b"[workspace]\nmembers = []\n").unwrap();
    let dirty = lv_check_revision_prep_rust(top, "HEAD", Some(head.trim()), &env).unwrap_err();
    assert!(dirty.to_string().contains("clean committed checkout"));
}

#[test]
fn preview_and_apply_preserve_files_and_record_only_the_declared_baseline() {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    fs::create_dir_all(root.join("reference")).unwrap();
    fs::write(root.join("README.md"), b"original\n").unwrap();
    fs::write(root.join(".env"), b"fixture-secret\n").unwrap();
    fs::write(root.join("reference/input.bin"), b"shared\n").unwrap();

    let options = ["--shared-folder", "reference"];
    let preview = checked(prepare(&root, &options));
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["shared"], serde_json::json!(["reference"]));
    assert!(!root.join(".git").exists());
    assert!(!root.join("AGENTS.md").exists());

    let applied = checked(prepare(&root, &["--apply", "--shared-folder", "reference"]));
    assert_eq!(applied["state"], "created");
    assert_eq!(
        applied["baseline"],
        git(&root, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(git(&root, &["ls-files"]), "AGENTS.md\nREADME.md\n");
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        git(&root, &["config", "tofu.linearCheckpoint"]).trim(),
        "true"
    );
    assert_eq!(fs::read(root.join(".env")).unwrap(), b"fixture-secret\n");
    assert_eq!(
        fs::read(root.join("reference/input.bin")).unwrap(),
        b"shared\n"
    );
    let retry = checked(prepare(&root, &["--apply"]));
    assert_eq!(retry["state"], "unchanged");
    assert_eq!(retry["baseline"], applied["baseline"]);

    let references = managed_references(&root).unwrap().unwrap();
    assert!(references.contains(Path::new("reference/input.bin")));
    assert!(!references.contains(Path::new("reference-copy/input.bin")));
    let manifest = root.join(".git/tofu-managed.json");
    let outside = fixture.0.join("other-manifest.json");
    fs::rename(&manifest, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &manifest).unwrap();
    assert!(managed_references(&root).is_err());
}

#[test]
fn preserves_existing_history_and_requires_an_explicit_nested_project_decision() {
    let fixture = Fixture::new();
    let root = fixture.0.join("container");
    fs::create_dir_all(root.join("child")).unwrap();
    fs::write(root.join("child/Cargo.toml"), b"[workspace]\n").unwrap();
    let denied = prepare(&root, &["--apply"]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("ambiguous_project_root"));
    assert!(!root.join(".git").exists());
    assert!(!root.join("AGENTS.md").exists());

    let accepted = checked(prepare(&root, &["--apply", "--nested-projects", "shared"]));
    assert_eq!(accepted["shared"], serde_json::json!(["child"]));
    let enclosed = prepare(&root.join("child"), &["--apply"]);
    assert!(!enclosed.status.success());
    assert!(String::from_utf8_lossy(&enclosed.stderr).contains("inside_other_repository"));
    assert!(!root.join("child/.git").exists());

    let ordinary = fixture.0.join("ordinary");
    fs::create_dir(&ordinary).unwrap();
    git(&ordinary, &["init", "-q"]);
    git(
        &ordinary,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "untouched",
        ],
    );
    let head = git(&ordinary, &["rev-parse", "HEAD"]);
    let config = fs::read(ordinary.join(".git/config")).unwrap();
    assert_eq!(
        checked(prepare(&ordinary, &["--apply"]))["state"],
        "user_repository"
    );
    assert_eq!(git(&ordinary, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(ordinary.join(".git/config")).unwrap(), config);
    assert!(!ordinary.join("AGENTS.md").exists());
}

#[test]
fn cancellation_and_concurrent_git_initialization_preserve_the_project() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    fs::write(root.join("notes.txt"), b"keep me\n").unwrap();
    let options = ManagedFolderOptions {
        apply: true,
        ..Default::default()
    };
    let cancelled = prepare_managed_folder(root, &options, || {
        Err(ProjectError::aborted("Fixture cancelled the publication"))
    });
    assert!(matches!(cancelled, Err(ProjectError::Aborted(_))));
    assert!(!root.join(".git").exists());
    assert!(!root.join("AGENTS.md").exists());

    let concurrent = prepare_managed_folder(root, &options, || {
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/owner"), b"other initializer").unwrap();
        Ok(())
    });
    assert!(concurrent.is_err());
    assert_eq!(
        fs::read(root.join(".git/owner")).unwrap(),
        b"other initializer"
    );
    assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"keep me\n");
    assert!(!root.join("AGENTS.md").exists());
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn managed_refresh_records_working_input_and_keeps_separate_staged_bytes() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    fs::write(root.join("notes.txt"), b"initial\n").unwrap();
    let original = checked(prepare(root, &["--apply"]));
    fs::write(root.join("notes.txt"), b"separate staged text\n").unwrap();
    git(root, &["add", "--", "notes.txt"]);
    fs::write(root.join(".env"), b"fixture secret\n").unwrap();
    git(root, &["add", "-f", "--", ".env"]);
    fs::write(root.join("notes.txt"), b"current input\n").unwrap();
    fs::write(root.join("report.txt"), b"new versioned content\n").unwrap();
    fs::File::create(root.join("bulk.dat"))
        .unwrap()
        .set_len(10 * 1024 * 1024)
        .unwrap();
    let original_index = fs::read(root.join(".git/index")).unwrap();

    assert_eq!(
        checked(prepare(root, &[]))["baseline"],
        original["baseline"]
    );
    let options = ManagedFolderOptions {
        apply: true,
        ..Default::default()
    };
    assert!(matches!(
        prepare_managed_folder(root, &options, || {
            Err(ProjectError::aborted("Refresh was withdrawn"))
        }),
        Err(ProjectError::Aborted(_))
    ));
    assert_eq!(
        original["baseline"],
        git(root, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), original_index);
    assert!(!root.join(".git/tofu-landing-pending.json").exists());

    let applied = checked(prepare(root, &["--apply"]));
    assert_eq!(applied["state"], "refreshed");
    assert_eq!(
        original["baseline"],
        git(root, &["rev-parse", "HEAD^"]).trim()
    );
    assert_eq!(git(root, &["show", "HEAD:notes.txt"]), "current input\n");
    assert_eq!(git(root, &["show", ":notes.txt"]), "separate staged text\n");
    assert_eq!(git(root, &["show", ":.env"]), "fixture secret\n");
    assert_eq!(
        git(root, &["ls-tree", "-r", "--name-only", "HEAD"]),
        "AGENTS.md\nnotes.txt\nreport.txt\n"
    );
    assert_eq!(
        fs::read(root.join("notes.txt")).unwrap(),
        b"current input\n"
    );
    assert_eq!(
        fs::metadata(root.join("bulk.dat")).unwrap().len(),
        10 * 1024 * 1024
    );
    let repeated = checked(prepare(root, &["--apply"]));
    assert_eq!(repeated["state"], "unchanged");
    assert_eq!(repeated["baseline"], applied["baseline"]);

    fs::write(root.join("report.txt"), b"concurrent draft\n").unwrap();
    fs::write(root.join(".git/index.lock"), b"another Git writer").unwrap();
    let index = fs::read(root.join(".git/index")).unwrap();
    assert!(!prepare(root, &["--apply"]).status.success());
    assert_eq!(
        applied["baseline"],
        git(root, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(
        fs::read(root.join(".git/index.lock")).unwrap(),
        b"another Git writer"
    );
    assert_eq!(
        fs::read(root.join("report.txt")).unwrap(),
        b"concurrent draft\n"
    );
}
