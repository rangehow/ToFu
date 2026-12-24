//! `tofu-project-cli wip-replay` replays a `wip-snapshot` ref onto the current working tree,
//! fail-closed. Drives the real binary against throwaway Git repositories.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

static SCRATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const SHARED: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n";

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        let seq = SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wip-replay-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch repo dir");
        let repo = Self(path);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "t"]);
        repo.git(&["config", "user.email", "t@example.invalid"]);
        repo.write("kept.txt", "kept\n");
        repo.write("edited.txt", "v1\n");
        repo.write("gone.txt", "bye\n");
        repo.write("shared.txt", SHARED);
        repo.write(".gitignore", "ignored.log\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "base"]);
        repo
    }

    fn write(&self, name: &str, body: &str) {
        let target = self.0.join(name);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, body).expect("write file");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_else(|_| "<absent>".into())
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

    /// Snapshot the dirty tree to `refs/wip/<name>`, then return to a clean checkout of HEAD.
    fn snapshot_and_clean(&self, name: &str) {
        let output = self.cli(&["wip-snapshot", "--ref", &format!("refs/wip/{name}")]);
        assert!(output.status.success(), "{output:?}");
        self.git(&["reset", "-q", "--hard"]);
        self.git(&["clean", "-qfd"]);
    }

    fn commit_all(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    fn files(&self) -> Vec<(String, Vec<u8>, u32)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>, u32)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .expect("read_dir")
                .flatten()
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                if path.file_name().is_some_and(|name| name == ".git") {
                    continue;
                }
                let meta = std::fs::symlink_metadata(&path).expect("stat");
                let name = path
                    .strip_prefix(root)
                    .expect("prefix")
                    .to_string_lossy()
                    .into_owned();
                if meta.is_dir() {
                    out.push((format!("{name}/"), Vec::new(), meta.permissions().mode()));
                    walk(root, &path, out);
                } else {
                    out.push((
                        name,
                        std::fs::read(&path).unwrap_or_default(),
                        meta.permissions().mode(),
                    ));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.0, &self.0, &mut out);
        out
    }

    /// Every byte a refused/dry-run replay must not disturb: files (incl. ignored), index, HEAD, refs.
    fn state(&self) -> (Vec<(String, Vec<u8>, u32)>, Vec<u8>, String, String, String) {
        (
            self.files(),
            std::fs::read(self.0.join(".git/index")).expect("index"),
            self.git(&["rev-parse", "HEAD"]),
            self.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
            self.git(&["stash", "list"]),
        )
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ =
            std::fs::set_permissions(self.0.join("zdir"), std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

fn dirty(repo: &Repo) {
    repo.write("edited.txt", "v2 edited\n");
    std::fs::remove_file(repo.0.join("gone.txt")).expect("delete tracked");
    repo.write("new/untracked.txt", "fresh\n");
    repo.write("staged.txt", "staged\n");
    repo.git(&["add", "staged.txt"]);
}

#[test]
fn replays_dirty_snapshot_onto_moved_head_without_touching_index_head_or_refs() {
    let repo = Repo::new();
    dirty(&repo);
    repo.snapshot_and_clean("s1");
    // main moves on: unrelated add, an edit to a different file, and a disjoint hunk in shared.txt.
    repo.write("other.txt", "from main\n");
    repo.write("kept.txt", "kept, edited on main\n");
    repo.write("shared.txt", &SHARED.replace("l8\n", "l8 main\n"));
    repo.commit_all("main moves");
    let (_, index_before, head_before, refs_before, _) = repo.state();

    let output = repo.cli(&["wip-replay", "refs/wip/s1"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["status"], "replayed");
    // snapshot changes (modify / delete / untracked / staged-add-as-untracked) are applied...
    assert_eq!(repo.read("edited.txt"), "v2 edited\n");
    assert_eq!(repo.read("gone.txt"), "<absent>");
    assert_eq!(repo.read("new/untracked.txt"), "fresh\n");
    assert_eq!(repo.read("staged.txt"), "staged\n");
    // ...and main's own work is intact.
    assert_eq!(repo.read("other.txt"), "from main\n");
    assert_eq!(repo.read("kept.txt"), "kept, edited on main\n");
    assert_eq!(repo.read("shared.txt"), SHARED.replace("l8\n", "l8 main\n"));
    // HEAD, refs and the index are never written.
    let (_, index_after, head_after, refs_after, stash) = repo.state();
    assert_eq!(
        (index_after, head_after, refs_after),
        (index_before, head_before, refs_before)
    );
    assert!(stash.is_empty());
}

#[test]
fn keeps_one_sided_changes_and_merges_disjoint_hunks_in_the_same_file() {
    let repo = Repo::new();
    repo.write("shared.txt", &SHARED.replace("l1\n", "l1 snap\n"));
    repo.write("untracked-only.txt", "u\n");
    repo.snapshot_and_clean("s2");
    repo.write("shared.txt", &SHARED.replace("l8\n", "l8 main\n"));
    repo.commit_all("main edits the other end");

    assert!(repo.cli(&["wip-replay", "refs/wip/s2"]).status.success());
    assert_eq!(
        repo.read("shared.txt"),
        SHARED
            .replace("l1\n", "l1 snap\n")
            .replace("l8\n", "l8 main\n")
    );
    assert_eq!(repo.read("untracked-only.txt"), "u\n");
    assert_eq!(repo.read("edited.txt"), "v1\n");
}

#[test]
fn overlapping_edit_or_delete_modify_conflict_fails_closed_with_identical_state() {
    let repo = Repo::new();
    repo.write("edited.txt", "snapshot side\n");
    std::fs::remove_file(repo.0.join("gone.txt")).expect("delete");
    repo.write("harmless.txt", "would be fine alone\n");
    repo.snapshot_and_clean("s3");
    repo.write("edited.txt", "main side\n");
    repo.write("gone.txt", "main modified what the snapshot deleted\n");
    repo.commit_all("conflicting main");
    let before = repo.state();

    let output = repo.cli(&["wip-replay", "refs/wip/s3"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report = json(&output);
    assert_eq!(report["status"], "conflict");
    let conflicts = report["conflicts"].to_string();
    assert!(
        conflicts.contains("edited.txt") && conflicts.contains("gone.txt"),
        "{conflicts}"
    );
    assert!(
        !repo.0.join("harmless.txt").exists(),
        "no half-applied state"
    );
    assert!(
        before == repo.state(),
        "files/index/HEAD/refs must be byte-identical"
    );
}

#[test]
fn uncommitted_work_in_the_checkout_survives_and_conflicting_dirty_work_blocks_the_replay() {
    let repo = Repo::new();
    repo.write("shared.txt", &SHARED.replace("l1\n", "l1 snap\n"));
    repo.write("edited.txt", "snapshot edit\n");
    repo.snapshot_and_clean("s4");

    // Dirty, unrelated and disjoint-hunk work is merged around, not overwritten.
    repo.write("kept.txt", "my uncommitted edit\n");
    repo.write("mine.txt", "my untracked\n");
    repo.write("shared.txt", &SHARED.replace("l8\n", "l8 mine\n"));
    repo.git(&["add", "kept.txt"]);
    let (_, index_before, ..) = repo.state();
    assert!(repo.cli(&["wip-replay", "refs/wip/s4"]).status.success());
    assert_eq!(repo.read("kept.txt"), "my uncommitted edit\n");
    assert_eq!(repo.read("mine.txt"), "my untracked\n");
    assert_eq!(
        repo.read("shared.txt"),
        SHARED
            .replace("l1\n", "l1 snap\n")
            .replace("l8\n", "l8 mine\n")
    );
    assert_eq!(repo.read("edited.txt"), "snapshot edit\n");
    assert_eq!(
        std::fs::read(repo.0.join(".git/index")).unwrap(),
        index_before
    );

    // Same path edited differently in the dirty worktree: refuse, keep my bytes.
    let repo = Repo::new();
    repo.write("edited.txt", "snapshot edit\n");
    repo.snapshot_and_clean("s5");
    repo.write("edited.txt", "my conflicting edit\n");
    let before = repo.state();
    let output = repo.cli(&["wip-replay", "refs/wip/s5"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(json(&output)["status"], "conflict");
    assert!(before == repo.state());
}

#[test]
fn ignored_file_in_the_way_blocks_the_replay_without_overwriting_it() {
    let repo = Repo::new();
    repo.write("local.cfg", "snapshot copy\n");
    repo.snapshot_and_clean("s6");
    repo.write(".gitignore", "ignored.log\nlocal.cfg\n");
    repo.commit_all("ignore local.cfg");
    repo.write("local.cfg", "mine, ignored\n");
    let before = repo.state();

    let output = repo.cli(&["wip-replay", "refs/wip/s6"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(json(&output)["status"], "blocked");
    assert!(before == repo.state());
    assert_eq!(repo.read("local.cfg"), "mine, ignored\n");
}

#[test]
fn io_failure_midway_rolls_every_touched_path_back() {
    let repo = Repo::new();
    repo.write("edited.txt", "snapshot edit\n");
    repo.write("zdir/f.txt", "new\n");
    repo.snapshot_and_clean("s7");
    std::fs::create_dir(repo.0.join("zdir")).expect("empty dir");
    std::fs::set_permissions(repo.0.join("zdir"), std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(repo.0.join("zdir/probe"), b"x").is_ok() {
        return; // permission bits are not enforced (root); the injection cannot fire
    }
    let before = repo.state();
    let output = repo.cli(&["wip-replay", "refs/wip/s7"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("rolled back"),
        "{output:?}"
    );
    assert_eq!(repo.read("edited.txt"), "v1\n");
    assert!(before == repo.state(), "edited.txt must be restored");
}

#[test]
fn dry_run_reports_the_plan_and_changes_nothing() {
    let repo = Repo::new();
    dirty(&repo);
    repo.snapshot_and_clean("s8");
    repo.write("other.txt", "main\n");
    repo.commit_all("main moves");
    let before = repo.state();

    let output = repo.cli(&["wip-replay", "refs/wip/s8", "--dry-run"]);
    assert!(output.status.success(), "{output:?}");
    let report = json(&output);
    assert_eq!(report["status"], "would_apply");
    assert!(report["paths"].to_string().contains("new/untracked.txt"));
    assert!(before == repo.state());

    // A conflicting dry-run is also zero-change and still exits non-zero.
    repo.write("edited.txt", "other\n");
    repo.commit_all("conflict");
    let before = repo.state();
    let output = repo.cli(&["wip-replay", "refs/wip/s8", "--dry-run"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(json(&output)["status"], "conflict");
    assert!(before == repo.state());
}

#[test]
fn refuses_unsafe_refs_without_changing_anything() {
    let repo = Repo::new();
    dirty(&repo);
    repo.snapshot_and_clean("ok");
    repo.git(&["branch", "keep-branch"]);
    repo.git(&["tag", "keep-tag"]);
    repo.git(&["update-ref", "refs/stash", "HEAD"]);
    repo.git(&[
        "update-ref",
        "refs/wip/root",
        &repo.git(&["rev-list", "--max-parents=0", "HEAD"]),
    ]);
    repo.git(&["symbolic-ref", "refs/wip/sym", "refs/heads/main"]);
    let before = repo.state();
    for bad in [
        "",
        "refs/",
        "refs/wip",
        "refs/wip/",
        "wip/ok",
        "ok",
        "HEAD",
        "refs/heads",
        "refs/heads/main",
        "refs/heads/keep-branch",
        "refs/tags",
        "refs/tags/keep-tag",
        "refs/remotes/origin/x",
        "refs/stash",
        "refs/stash/x",
        "refs/wip/bad..name",
        "refs/wip/missing",
        "refs/wip/root",
        "refs/wip/sym",
        "--dry-run",
    ] {
        let output = repo.cli(&["wip-replay", bad]);
        assert!(
            !output.status.success(),
            "{bad:?} must be refused: {output:?}"
        );
        assert!(output.stdout.is_empty(), "{bad:?}: no report on refusal");
        assert!(before == repo.state(), "{bad:?} changed state");
    }
}

#[test]
fn second_run_is_an_idempotent_no_op() {
    let repo = Repo::new();
    dirty(&repo);
    repo.snapshot_and_clean("s9");
    assert!(repo.cli(&["wip-replay", "refs/wip/s9"]).status.success());
    let after_first = repo.state();

    let output = repo.cli(&["wip-replay", "refs/wip/s9"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["status"], "already_applied");
    assert!(after_first == repo.state());
}
