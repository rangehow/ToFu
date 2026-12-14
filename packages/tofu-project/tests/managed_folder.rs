//! Exercise the native preparation command against ordinary folders and Git.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_project::error::ProjectError;
use tofu_project::git_lanes_engine::{
    managed_references, prepare_managed_folder, ManagedFolderOptions,
};
use tofu_project::landing_verification::lv_check_revision_prep_rust;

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

    let missing_base =
        lv_check_revision_prep_rust(top, "nonexistent-base", Some(head.trim()), &env)
            .expect_err("nonexistent base ref must fail");
    assert_eq!(
        missing_base,
        ProjectError::Value("invalid comparison base: nonexistent-base".into())
    );
    let wrong_head = lv_check_revision_prep_rust(top, "HEAD", Some("another-revision"), &env)
        .expect_err("mismatched expected head must fail");
    assert_eq!(
        wrong_head,
        ProjectError::Value("the candidate revision differs from the CI scope receipt".into())
    );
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
    let symlink_err = match managed_references(&root) {
        Ok(_) => panic!("symlinked managed manifest must be refused"),
        Err(err) => err,
    };
    assert!(
        matches!(
            symlink_err,
            ProjectError::Runtime(ref msg)
                if msg.contains("managed reference policy") && msg.contains("symbolic links")
        ),
        "unexpected error for symlinked manifest: {symlink_err:?}"
    );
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
    let error = concurrent.expect_err("another Git initializer owns the destination");
    assert_eq!(
        fs::read(root.join(".git/owner")).unwrap_or_else(|read| {
            panic!("competing initializer marker missing after {error:?}: {read}")
        }),
        b"other initializer"
    );
    assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"keep me\n");
    assert!(!root.join("AGENTS.md").exists());
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn adopts_unborn_git_in_place_and_preserves_branch_configuration_and_ignores() {
    for format in ["sha1", "sha256"] {
        let fixture = Fixture::new();
        let root = &fixture.0;
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "personal",
                &format!("--object-format={format}"),
            ],
        );
        git(root, &["config", "--local", "user.name", "Fixture Owner"]);
        git(root, &["config", "--local", "core.autocrlf", "true"]);
        let excludes = root.join(".git/info/exclude");
        fs::write(&excludes, b"# personal excludes\nprivate.txt\n").unwrap();
        let personal_excludes = root.join(".git/personal-excludes");
        fs::write(&personal_excludes, b"custom-hidden.txt\n").unwrap();
        git(
            root,
            &[
                "config",
                "--local",
                "core.excludesFile",
                personal_excludes.to_str().unwrap(),
            ],
        );
        fs::write(root.join("notes.txt"), b"version this\r\n").unwrap();
        fs::write(root.join("private.txt"), b"shared owner input\n").unwrap();
        fs::write(root.join("custom-hidden.txt"), b"configured shared file\n").unwrap();
        let git_directory = fs::metadata(root.join(".git")).unwrap().ino();
        let original = fs::read(root.join(".git/config")).unwrap();

        let preview = checked(prepare(root, &["--hash"]));
        assert_eq!(preview["state"], "preview");
        assert_eq!(
            preview["shared"],
            serde_json::json!(["custom-hidden.txt", "private.txt"])
        );
        assert!(!root.join(".git/index").exists());
        assert!(!root.join("AGENTS.md").exists());
        assert_eq!(fs::read(root.join(".git/config")).unwrap(), original);
        assert!(git(root, &["for-each-ref"]).is_empty());
        assert_eq!(fs::read_dir(root.join(".git/objects")).unwrap().count(), 2);

        let applied = checked(prepare(root, &["--apply"]));
        assert_eq!(applied["state"], "adopted");
        assert_eq!(
            applied["baseline"],
            git(root, &["rev-parse", "HEAD"]).trim()
        );
        assert_eq!(
            git(root, &["symbolic-ref", "--short", "HEAD"]).trim(),
            "personal"
        );
        assert_eq!(
            git(root, &["config", "--local", "user.name"]).trim(),
            "Fixture Owner"
        );
        assert_eq!(
            git(root, &["rev-parse", "--show-object-format"]).trim(),
            format
        );
        assert_eq!(
            fs::metadata(root.join(".git")).unwrap().ino(),
            git_directory
        );
        assert_eq!(git(root, &["ls-files"]), "AGENTS.md\nnotes.txt\n");
        assert_eq!(git(root, &["show", "HEAD:notes.txt"]), "version this\n");
        assert_eq!(
            fs::read(root.join("notes.txt")).unwrap(),
            b"version this\r\n"
        );
        assert!(git(root, &["status", "--porcelain"]).is_empty());
        assert!(fs::read(excludes)
            .unwrap()
            .starts_with(b"# personal excludes\nprivate.txt\n"));
        assert_eq!(
            fs::read(root.join("private.txt")).unwrap(),
            b"shared owner input\n"
        );
        assert_eq!(checked(prepare(root, &["--apply"]))["state"], "unchanged");
    }
}

#[test]
fn unborn_adoption_preserves_an_existing_stage_and_refuses_a_held_config_lock() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "personal", "--template="]);
    fs::write(root.join("notes.txt"), b"existing file\n").unwrap();
    let config = fs::read(root.join(".git/config")).unwrap();
    let lock = root.join(".git/config.lock");
    fs::write(&lock, b"other Git writer").unwrap();
    assert!(!prepare(root, &["--apply"]).status.success());
    assert_eq!(fs::read(&lock).unwrap(), b"other Git writer");
    assert_eq!(fs::read(root.join(".git/config")).unwrap(), config);
    assert!(!root.join(".git/index").exists());
    assert!(!root.join("AGENTS.md").exists());
    assert!(!root
        .join(".git/tofu-managed-adoption-pending.json")
        .exists());
    fs::remove_file(lock).unwrap();

    git(root, &["add", "notes.txt"]);
    let index = fs::read(root.join(".git/index")).unwrap();
    let denied = prepare(root, &["--apply"]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("staged_without_commits"));
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(root.join(".git/config")).unwrap(), config);
    assert!(git(root, &["for-each-ref"]).is_empty());
    assert!(!root.join("AGENTS.md").exists());
}

#[test]
fn unborn_adoption_resumes_after_installing_the_index_before_creating_the_ref() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "personal", "--template="]);
    fs::write(root.join("notes.txt"), b"original working file\n").unwrap();
    let lock = root.join(".git/refs/heads/personal.lock");
    fs::write(&lock, b"other Git writer").unwrap();

    assert!(!prepare(root, &["--apply"]).status.success());
    assert!(git(root, &["for-each-ref"]).is_empty());
    assert_eq!(git(root, &["ls-files"]), "AGENTS.md\nnotes.txt\n");
    assert_eq!(fs::read(&lock).unwrap(), b"other Git writer");
    let journal = root.join(".git/tofu-managed-adoption-pending.json");
    let receipt: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    let guide = fs::read(root.join("AGENTS.md")).unwrap();
    assert_eq!(checked(prepare(root, &[]))["state"], "adoption_pending");
    fs::remove_file(lock).unwrap();

    let recovered = checked(prepare(root, &["--apply"]));
    assert_eq!(recovered["state"], "adopted");
    assert_eq!(recovered["baseline"], receipt["commit"]);
    assert_eq!(
        recovered["baseline"],
        git(root, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(fs::read(root.join("AGENTS.md")).unwrap(), guide);
    assert_eq!(
        fs::read(root.join("notes.txt")).unwrap(),
        b"original working file\n"
    );
    assert!(!journal.exists());
    assert!(git(root, &["status", "--porcelain"]).is_empty());
}

#[test]
fn managed_policy_grows_without_committing_shared_or_ignored_files() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    fs::write(root.join("notes.txt"), b"tracked project content\n").unwrap();
    fs::create_dir(root.join("reference")).unwrap();
    let original = checked(prepare(
        root,
        &[
            "--apply",
            "--nested-projects",
            "shared",
            "--shared-folder",
            "reference",
        ],
    ));
    let rules = root.join(".git/info/exclude");
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(&rules)
        .unwrap()
        .write_all(b"owner-ignored.txt\n")
        .unwrap();
    let global_rules = root.join(".git/custom-excludes");
    fs::write(&global_rules, b"custom-ignored.txt\n").unwrap();
    git(
        root,
        &[
            "config",
            "--local",
            "core.excludesFile",
            global_rules.to_str().unwrap(),
        ],
    );
    fs::write(root.join("owner-ignored.txt"), b"owner material\n").unwrap();
    fs::write(root.join("custom-ignored.txt"), b"custom material\n").unwrap();
    fs::write(root.join(".env.local"), b"fixture secret\n").unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested/Cargo.toml"), b"[workspace]\n").unwrap();
    fs::File::create(root.join("new-data.bin"))
        .unwrap()
        .set_len(10 * 1024 * 1024)
        .unwrap();
    let index = fs::read(root.join(".git/index")).unwrap();

    let result = checked(prepare(root, &["--apply"]));
    assert_eq!(result["state"], "refreshed");
    assert_eq!(result["baseline"], original["baseline"]);
    assert_eq!(
        result["shared"],
        serde_json::json!([
            "custom-ignored.txt",
            "nested",
            "new-data.bin",
            "owner-ignored.txt",
            "reference",
        ])
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(git(root, &["ls-files"]), "AGENTS.md\nnotes.txt\n");
    assert!(git(root, &["status", "--porcelain"]).is_empty());
    assert!(fs::read_to_string(rules)
        .unwrap()
        .contains("owner-ignored.txt\n"));
    let linked = managed_references(root).unwrap().unwrap();
    assert!(linked.contains(Path::new("nested/Cargo.toml")));
    assert!(linked.contains(Path::new("new-data.bin")));
    assert!(!linked.contains(Path::new(".env.local")));
    fs::remove_file(root.join("new-data.bin")).unwrap();
    assert_eq!(checked(prepare(root, &["--apply"]))["state"], "unchanged");
}

#[test]
fn managed_policy_and_working_input_recover_the_same_revision_together() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    fs::write(root.join("notes.txt"), b"old working input\n").unwrap();
    let original = checked(prepare(root, &["--apply"]));
    fs::write(root.join("notes.txt"), b"current working input\n").unwrap();
    fs::File::create(root.join("new-data.bin"))
        .unwrap()
        .set_len(10 * 1024 * 1024)
        .unwrap();
    let options = ManagedFolderOptions {
        apply: true,
        ..Default::default()
    };
    let initial_manifest = fs::read(root.join(".git/tofu-managed.json")).unwrap();
    let cancelled = prepare_managed_folder(root, &options, || {
        Err(ProjectError::aborted("Managed input lease withdrawn"))
    });
    assert!(matches!(cancelled, Err(ProjectError::Aborted(_))));
    assert_eq!(
        fs::read(root.join(".git/tofu-managed.json")).unwrap(),
        initial_manifest
    );
    let journal = root.join(".git/tofu-managed-input-pending.json");
    assert!(!journal.exists());

    let lock = root.join(".git/refs/heads/main.lock");
    fs::write(&lock, b"other Git writer").unwrap();
    assert!(!prepare(root, &["--apply"]).status.success());
    let receipt: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(
        git(root, &["rev-parse", "HEAD"]).trim(),
        original["baseline"]
    );
    assert_eq!(
        git(root, &["show", ":notes.txt"]),
        "current working input\n"
    );
    assert_eq!(fs::read(&lock).unwrap(), b"other Git writer");
    fs::remove_file(lock).unwrap();

    let recovered = checked(
        Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
            .args(["recover-landing", "--into"])
            .arg(root)
            .output()
            .unwrap(),
    );
    assert_eq!(recovered["status"], "landed");
    assert_eq!(recovered["commit"], receipt["commit"]);
    assert_eq!(
        git(root, &["rev-parse", "HEAD"]).trim(),
        recovered["commit"]
    );
    assert!(!journal.exists());
    assert_eq!(
        git(root, &["show", "HEAD:notes.txt"]),
        "current working input\n"
    );
    let retry = checked(prepare(root, &["--apply"]));
    assert_eq!(retry["state"], "unchanged");
    assert_eq!(retry["shared"], serde_json::json!(["new-data.bin"]));
    assert_eq!(retry["baseline"], recovered["commit"]);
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
