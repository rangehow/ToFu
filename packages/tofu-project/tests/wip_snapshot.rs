//! `tofu-project-cli wip-snapshot` captures the working tree as a commit and leaves it untouched.
//!
//! Drives the real binary against throwaway Git repositories.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

static SCRATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        let seq = SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wip-snapshot-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch repo dir");
        let repo = Self(path);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "t"]);
        repo.git(&["config", "user.email", "t@example.invalid"]);
        repo.write("kept.txt", "kept\n");
        repo.write("edited.txt", "v1\n");
        repo.write("gone.txt", "bye\n");
        repo.write(".gitignore", "ignored.log\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "base"]);
        repo
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, body: &str) {
        let target = self.0.join(name);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, body).expect("write file");
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.0)
            .args(args)
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string()
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tofu-project-cli"))
            .args(args)
            .arg("--into")
            .arg(&self.0)
            .output()
            .expect("run tofu-project-cli")
    }

    /// Everything a snapshot must not disturb: file bytes, index, status, HEAD, branches, stash.
    fn observable_state(&self) -> (String, String, String, String, String) {
        let files = self.git(&["ls-files", "--others", "--cached", "--exclude-standard"]);
        let mut content = String::new();
        for name in files.lines() {
            let bytes = std::fs::read(self.0.join(name)).unwrap_or_default();
            content.push_str(&format!("{name}:{}\n", String::from_utf8_lossy(&bytes)));
        }
        (
            content,
            self.git(&["status", "--porcelain=v1", "--untracked-files=all"]),
            self.git(&["rev-parse", "HEAD"]) + &self.git(&["branch", "--list"]),
            self.git(&["stash", "list"]),
            self.git(&["ls-files", "--stage"]),
        )
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn report(output: &Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("json report")
}

fn dirty(repo: &Repo) {
    repo.write("edited.txt", "v2 edited\n");
    std::fs::remove_file(repo.path().join("gone.txt")).expect("delete tracked");
    repo.write("new/untracked.txt", "fresh\n");
    repo.write("ignored.log", "noise\n");
    repo.write("staged.txt", "staged\n");
    repo.git(&["add", "staged.txt"]);
}

#[test]
fn captures_modified_deleted_and_untracked_without_touching_the_checkout() {
    let repo = Repo::new();
    dirty(&repo);
    let before = repo.observable_state();
    let base = repo.git(&["rev-parse", "HEAD"]);

    let value = report(&repo.cli(&["wip-snapshot", "--ref", "refs/wip/test"]));
    assert_eq!(
        repo.observable_state(),
        before,
        "checkout must be unchanged"
    );

    assert_eq!(value["status"], "snapshotted");
    assert_eq!(value["base_head"], base.as_str());
    assert_eq!(value["ref"], "refs/wip/test");
    assert_eq!(value["clean"], false);
    assert_eq!(value["status_fingerprint"].as_str().map(str::len), Some(64));
    assert_eq!(
        repo.git(&["rev-parse", "refs/wip/test"]),
        value["commit"].as_str().unwrap()
    );
    assert_eq!(repo.git(&["rev-parse", "refs/wip/test^"]), base);

    let paths: Vec<(String, String, bool)> = value["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["status"].as_str().unwrap().to_string(),
                entry["path"].as_str().unwrap().to_string(),
                entry["untracked"].as_bool().unwrap(),
            )
        })
        .collect();
    let expected = [
        ("D", "gone.txt", false),
        ("M", "edited.txt", false),
        ("A", "new/untracked.txt", true),
        ("A", "staged.txt", false),
    ];
    for (status, path, untracked) in expected {
        assert!(
            paths.contains(&(status.to_string(), path.to_string(), untracked)),
            "{status} {path} missing from {paths:?}"
        );
    }
    assert_eq!(
        paths.len(),
        expected.len(),
        "ignored files are not captured: {paths:?}"
    );
}

#[test]
fn ref_restores_the_exact_working_tree_content() {
    let repo = Repo::new();
    dirty(&repo);
    let value = report(&repo.cli(&["wip-snapshot", "--ref", "refs/wip/restore"]));
    let tree = value["tree"].as_str().unwrap();
    assert_eq!(repo.git(&["rev-parse", "refs/wip/restore^{tree}"]), tree);
    assert_eq!(
        repo.git(&["show", "refs/wip/restore:edited.txt"]),
        "v2 edited"
    );
    assert_eq!(
        repo.git(&["show", "refs/wip/restore:new/untracked.txt"]),
        "fresh"
    );
    assert_eq!(repo.git(&["show", "refs/wip/restore:staged.txt"]), "staged");
    assert_eq!(repo.git(&["show", "refs/wip/restore:kept.txt"]), "kept");
    let listing = repo.git(&["ls-tree", "-r", "--name-only", "refs/wip/restore"]);
    assert!(!listing
        .lines()
        .any(|name| name == "gone.txt" || name == "ignored.log"));
}

#[test]
fn default_ref_is_under_refs_wip_and_repeat_updates_it() {
    let repo = Repo::new();
    repo.write("edited.txt", "first\n");
    let first = report(&repo.cli(&["wip-snapshot"]));
    let reference = first["ref"].as_str().unwrap().to_string();
    assert!(reference.starts_with("refs/wip/"), "{reference}");
    assert!(first["previous_ref_value"].is_null());

    repo.write("edited.txt", "second\n");
    let second = report(&repo.cli(&["wip-snapshot"]));
    assert_eq!(second["ref"], reference.as_str());
    assert_eq!(second["previous_ref_value"], first["commit"]);
    assert_eq!(
        repo.git(&["show", &format!("{reference}:edited.txt")]),
        "second"
    );
}

#[test]
fn clean_checkout_snapshots_head_tree() {
    let repo = Repo::new();
    let value = report(&repo.cli(&["wip-snapshot", "--ref", "refs/wip/clean"]));
    assert_eq!(value["clean"], true);
    assert_eq!(value["tree"], value["head_tree"]);
    assert_eq!(value["paths"].as_array().unwrap().len(), 0);
}

#[test]
fn refuses_protected_and_invalid_refs_without_writing() {
    let repo = Repo::new();
    repo.write("edited.txt", "dirty\n");
    let branches_before = repo.git(&["for-each-ref"]);
    for bad in [
        "",
        "refs/",
        "refs/heads/main",
        "refs/tags/x",
        "refs/stash",
        "wip/nope",
        "refs/wip/bad..name",
    ] {
        let output = repo.cli(&["wip-snapshot", "--ref", bad]);
        assert!(!output.status.success(), "{bad} must be refused");
        assert!(output.stdout.is_empty(), "{bad}: no report on refusal");
    }
    assert_eq!(repo.git(&["for-each-ref"]), branches_before);
}

#[test]
fn refuses_bare_protected_namespaces_and_their_subpaths_without_writing() {
    let repo = Repo::new();
    repo.git(&["branch", "keep-branch"]);
    repo.git(&["tag", "keep-tag"]);
    repo.git(&["update-ref", "refs/remotes/origin/keep", "HEAD"]);
    repo.git(&["update-ref", "refs/stash", "HEAD"]);
    dirty(&repo);
    let refs_before = repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"]);
    assert!(refs_before.contains("refs/stash "), "{refs_before}");

    for bad in [
        "refs/heads",
        "refs/tags",
        "refs/remotes",
        "refs/stash",
        "refs/heads/x",
        "refs/tags/x",
        "refs/remotes/origin/x",
        "refs/stash/x",
    ] {
        let output = repo.cli(&["wip-snapshot", "--ref", bad]);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{bad} must be refused: {output:?}"
        );
        assert!(output.stdout.is_empty(), "{bad}: no report on refusal");
        assert_eq!(
            repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
            refs_before,
            "{bad} must not change any ref"
        );
    }
    assert_eq!(
        repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        refs_before
    );

    let custom = report(&repo.cli(&["wip-snapshot", "--ref", "refs/wip/custom"]));
    assert_eq!(custom["ref"], "refs/wip/custom");
    let default = report(&repo.cli(&["wip-snapshot"]));
    assert!(default["ref"]
        .as_str()
        .is_some_and(|reference| reference.starts_with("refs/wip/")));
}
