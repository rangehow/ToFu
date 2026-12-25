//! Integration tests proving the pre-publication verification gate, post-replan
//! semantic-merge re-verification, `TOFU_DELIVERY_BASE_SHA` export, and tracked
//! `tofu.green-spine.json` config resolution.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use tofu_contracts::generated_delivery_manifest::{MANIFEST_FILENAME, SELF_REBUILD_ENV_SENTINEL};
use tofu_project::delivery_harness::{DeliveryHarness, DeliveryOptions};
use tofu_project::delivery_manifest::load_manifest;
use tofu_project::git_landing_engine::{publication, queue::LandingQueue};
use tofu_project::green_spine::{
    drain_pending_green_spine_sweeps, green_spine_sweep_receipt, load_green_spine_config,
    GreenSpineSweepStatus, GreenSpineSweepTrigger,
};

static DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-land-verify-{label}-{}-{seq}",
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

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
}

fn base_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| {
            let up = k.to_ascii_uppercase();
            !up.starts_with("GIT_")
                && up != SELF_REBUILD_ENV_SENTINEL
                && up != "TOFU_GREEN_SPINE_CHECK_CMD"
                && up != "TOFU_GREEN_SPINE_AUTO_REVERT"
        })
        .collect()
}

fn init_base_repo(root: &Path, manifest: Option<&Value>) -> PathBuf {
    let main_dir = root.join("main");
    fs::create_dir_all(&main_dir).expect("mkdir main");
    git(&main_dir, &["init", "-qb", "main"]);
    git(&main_dir, &["config", "user.name", "Gate Test"]);
    git(&main_dir, &["config", "user.email", "gate@example.invalid"]);
    fs::write(main_dir.join("a.txt"), "0\n").expect("write a.txt");
    fs::write(main_dir.join("b.txt"), "0\n").expect("write b.txt");
    if let Some(m) = manifest {
        fs::write(
            main_dir.join(MANIFEST_FILENAME),
            serde_json::to_string_pretty(m).expect("encode manifest"),
        )
        .expect("write manifest");
    }
    git(&main_dir, &["add", "-A"]);
    git(&main_dir, &["commit", "-qm", "base"]);
    main_dir.canonicalize().expect("canon main")
}

fn create_branch(main_dir: &Path, branch: &str, file: &str, content: &str, msg: &str) -> String {
    git(main_dir, &["switch", "-qc", branch]);
    fs::write(main_dir.join(file), content).expect("write branch file");
    git(main_dir, &["add", file]);
    git(main_dir, &["commit", "-qm", msg]);
    let tip = git(main_dir, &["rev-parse", "HEAD"]);
    git(main_dir, &["switch", "-q", "main"]);
    tip
}

fn repo_root_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn green_spine_loads_tracked_config_and_enqueues_on_land() {
    let tmp = TestDir::new("gs-tracked");
    let main_dir = init_base_repo(tmp.path(), None);
    fs::write(
        main_dir.join("tofu.green-spine.json"),
        serde_json::to_string_pretty(&json!({
            "checkCommand": "test -f a.txt",
            "autoRevert": false,
            "maxBisectWindow": 8
        }))
        .expect("encode tracked green-spine"),
    )
    .expect("write tracked green-spine");
    git(&main_dir, &["add", "tofu.green-spine.json"]);
    git(&main_dir, &["commit", "-qm", "track green-spine config"]);

    let loaded = load_green_spine_config(&main_dir)
        .expect("tracked tofu.green-spine.json must load when .tofu/green-spine.json is absent");
    assert_eq!(loaded.check_command, "test -f a.txt");
    assert!(!loaded.auto_revert);
    assert_eq!(loaded.max_bisect_window, 8);

    // Local `.tofu/green-spine.json` still overrides tracked `tofu.green-spine.json`.
    fs::create_dir_all(main_dir.join(".tofu")).expect("mkdir .tofu");
    fs::write(
        main_dir.join(".tofu/green-spine.json"),
        r#"{"checkCommand":"true","autoRevert":true}"#,
    )
    .expect("write local override");
    let overridden = load_green_spine_config(&main_dir).expect("local override loads");
    assert_eq!(overridden.check_command, "true");
    assert!(overridden.auto_revert);
    fs::remove_file(main_dir.join(".tofu/green-spine.json")).expect("remove local override");

    // Landing onto a repo with ONLY tracked `tofu.green-spine.json` enqueues and drains sweep.
    create_branch(&main_dir, "topic", "a.txt", "1\n", "topic change");
    let env = base_env();
    let receipt = publication::land(&main_dir, "topic", &env).expect("land topic");
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    let commit = receipt["commit"].as_str().expect("landed commit");

    let pending = green_spine_sweep_receipt(&main_dir, commit)
        .expect("tracked config must enqueue sweep on accepted land");
    assert_eq!(pending.trigger, GreenSpineSweepTrigger::Land);
    assert_eq!(pending.status, GreenSpineSweepStatus::Pending);

    let completed = drain_pending_green_spine_sweeps(&main_dir);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].revision, commit);
    assert_eq!(completed[0].status, GreenSpineSweepStatus::Passed);
}

#[test]
fn repo_root_has_tracked_green_spine_and_real_delivery_verify_cmd() {
    let root = repo_root_dir();

    // 1. Tracked tofu.green-spine.json loads and includes core regression gates.
    let gs = load_green_spine_config(&root).expect("repo root must load tracked green-spine");
    for required in [
        "cargo fmt --all -- --check",
        "scripts/check_chassis_guardrails.mjs",
        "architecture",
        "contracts --check",
        "package-map --check",
        "docs-paths --check",
        "cargo check --workspace --tests --locked --offline",
    ] {
        assert!(
            gs.check_command.contains(required),
            "tofu.green-spine.json checkCommand missing {required:?}: {}",
            gs.check_command
        );
    }

    // 2. tofu.delivery.json verifyCmd runs architecture, contracts, package-map,
    //    docs-paths, guardrails, fmt, and base-scoped test-behavior.
    let (manifest, _) = load_manifest(&root, None, &base_env()).expect("load tofu.delivery.json");
    let verify_cmd = manifest
        .verify_cmd
        .as_deref()
        .expect("tofu.delivery.json must define verifyCmd");
    for required in [
        "architecture",
        "contracts --check",
        "package-map --check",
        "docs-paths --check",
        "scripts/check_chassis_guardrails.mjs",
        "cargo fmt --all -- --check",
        "test-behavior",
        "--base",
    ] {
        assert!(
            verify_cmd.contains(required),
            "tofu.delivery.json verifyCmd missing {required:?}: {verify_cmd}"
        );
    }
}

#[test]
fn delivery_harness_exports_base_sha_for_verify_cmd() {
    let tmp = TestDir::new("dh-base-sha");
    let env_capture = tmp.path().join("verify-env.txt");
    let verify_script = tmp.path().join("verify.sh");
    write_exec(
        &verify_script,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s|%s\\n' \"$TOFU_DELIVERY_BASE_SHA\" \"$TOFU_DELIVERY_TARGET_HEAD\" > \"{}\"\ntest -n \"$TOFU_DELIVERY_BASE_SHA\"\ngit diff --name-only \"$TOFU_DELIVERY_BASE_SHA\" -- | grep -qx 'a.txt'\n",
            env_capture.display()
        ),
    );
    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().expect("utf8 verify"),
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "cleanupWorktree": false,
        "probes": []
    });
    let main_dir = init_base_repo(tmp.path(), Some(&manifest));
    let base_head = git(&main_dir, &["rev-parse", "refs/heads/main"]);
    create_branch(&main_dir, "feat-base", "a.txt", "1\n", "change a");

    let harness = DeliveryHarness::open(&main_dir, None, base_env()).expect("open harness");
    let receipt = harness
        .deliver("feat-base", "conv-1", 1, &DeliveryOptions::default())
        .expect("deliver");
    assert_eq!(receipt["status"], json!("ok"), "{receipt}");

    let captured = fs::read_to_string(&env_capture).expect("read captured env");
    assert_eq!(captured.trim(), format!("{base_head}|{base_head}"));
}

#[test]
fn publication_land_rejects_failing_verify_cmd_without_mutating_main_or_checkout() {
    let tmp = TestDir::new("land-reject");
    let verify_script = tmp.path().join("verify.sh");
    write_exec(
        &verify_script,
        "#!/bin/sh\nset -eu\nif grep -q 'BROKEN' a.txt; then\n  echo 'broken content rejected' >&2\n  exit 1\nfi\n",
    );
    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().expect("utf8 verify"),
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "cleanupWorktree": false,
        "probes": []
    });
    let main_dir = init_base_repo(tmp.path(), Some(&manifest));
    let head_before = git(&main_dir, &["rev-parse", "refs/heads/main"]);
    create_branch(&main_dir, "broken", "a.txt", "BROKEN\n", "introduce bug");

    let env = base_env();
    let receipt = publication::land(&main_dir, "broken", &env).expect("land returns refusal");
    assert_eq!(receipt["status"], json!("refused"), "{receipt}");
    assert_eq!(receipt["repair_kind"], json!("verify_failed"), "{receipt}");
    assert_eq!(receipt["exit_code"], json!(1), "{receipt}");
    assert!(
        receipt["stderr"]
            .as_str()
            .unwrap_or("")
            .contains("broken content rejected"),
        "{receipt}"
    );

    // `main` and checkout working tree remain completely unchanged.
    assert_eq!(
        git(&main_dir, &["rev-parse", "refs/heads/main"]),
        head_before
    );
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "0\n");
    assert_eq!(git(&main_dir, &["status", "--porcelain"]), "");
    let worktrees = git(&main_dir, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        worktrees.matches("worktree ").count(),
        1,
        "no temporary worktrees should remain:\n{worktrees}"
    );
}

#[test]
fn publication_land_replan_re_verifies_combined_merge_and_rejects_semantic_conflict() {
    let tmp = TestDir::new("replan-conflict");
    let verify_log = tmp.path().join("verify.log");
    let landed_a_marker = tmp.path().join("a-landed.marker");
    let verify_script = tmp.path().join("verify.sh");

    // Semantic invariant: `a.txt` and `b.txt` may NOT both be `1`.
    // Worker A sets `a.txt=1` (passes alone on main@0).
    // Worker B sets `b.txt=1` (passes alone on main@0).
    // During B's first verify pass on `main@0`, we land A cleanly onto `main`
    // using `tofu-project-cli land`, deterministically triggering `replan` when
    // B reaches `IndexLock`! On replan, B computes `merge(A, B)` (`a=1, b=1`)
    // and MUST re-run verifyCmd on that combined tree and REFUSE to advance `main`.
    let cli_bin = env!("CARGO_BIN_EXE_tofu-project-cli");
    write_exec(
        &verify_script,
        &format!(
            r#"#!/bin/sh
set -eu
a=$(cat a.txt)
b=$(cat b.txt)
printf 'branch=%s base=%s a=%s b=%s\n' "$TOFU_DELIVERY_BRANCH" "$TOFU_DELIVERY_BASE_SHA" "$a" "$b" >> "{verify_log}"
if [ "$a" = "1" ] && [ "$b" = "1" ]; then
  echo "semantic conflict: a.txt and b.txt are both 1" >&2
  exit 1
fi
if [ "$TOFU_DELIVERY_BRANCH" = "branch-b" ] && [ ! -f "{marker}" ]; then
  : > "{marker}"
  "{cli}" land branch-a --into "$TOFU_DELIVERY_CHECKOUT" >/dev/null
fi
"#,
            verify_log = verify_log.display(),
            marker = landed_a_marker.display(),
            cli = cli_bin,
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().expect("utf8 verify"),
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "cleanupWorktree": false,
        "probes": []
    });
    let main_dir = init_base_repo(tmp.path(), Some(&manifest));
    let main_0 = git(&main_dir, &["rev-parse", "refs/heads/main"]);
    create_branch(&main_dir, "branch-a", "a.txt", "1\n", "worker A sets a=1");
    create_branch(&main_dir, "branch-b", "b.txt", "1\n", "worker B sets b=1");

    let env = base_env();
    let receipt = publication::land(&main_dir, "branch-b", &env).expect("land returns refusal");

    // Worker A landed cleanly while Worker B was verifying on main@0.
    let head_after = git(&main_dir, &["rev-parse", "refs/heads/main"]);
    assert_ne!(head_after, main_0, "Worker A must have advanced main");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "1\n");
    assert_eq!(
        fs::read_to_string(main_dir.join("b.txt")).unwrap(),
        "0\n",
        "Worker B's broken post-replan merge must NOT have landed"
    );
    assert_eq!(git(&main_dir, &["status", "--porcelain"]), "");

    // Worker B must have been refused on the post-replan merged candidate.
    assert_eq!(receipt["status"], json!("refused"), "{receipt}");
    assert_eq!(receipt["repair_kind"], json!("verify_failed"), "{receipt}");
    assert_eq!(receipt["previous_head"], json!(head_after), "{receipt}");
    assert!(
        receipt["stderr"]
            .as_str()
            .unwrap_or("")
            .contains("semantic conflict"),
        "{receipt}"
    );

    // Proof that verifyCmd executed all 3 times:
    // 1. branch-b on main@0 (a=0, b=1 -> passed)
    // 2. branch-a on main@0 (a=1, b=0 -> passed and landed)
    // 3. branch-b post-replan on head_after (a=1, b=1 -> failed!)
    let log_lines: Vec<String> = fs::read_to_string(&verify_log)
        .expect("read verify log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(log_lines.len(), 3, "verify log:\n{}", log_lines.join("\n"));
    assert_eq!(
        log_lines[0],
        format!("branch=branch-b base={main_0} a=0 b=1")
    );
    assert_eq!(
        log_lines[1],
        format!("branch=branch-a base={main_0} a=1 b=0")
    );
    assert_eq!(
        log_lines[2],
        format!("branch=branch-b base={head_after} a=1 b=1")
    );
    let worktrees = git(&main_dir, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        worktrees.matches("worktree ").count(),
        1,
        "no temporary worktrees should remain:\n{worktrees}"
    );
}

#[test]
fn publication_land_without_delivery_manifest_preserves_existing_behavior() {
    let tmp = TestDir::new("no-manifest");
    let main_dir = init_base_repo(tmp.path(), None);
    create_branch(&main_dir, "plain", "a.txt", "42\n", "plain change");

    let env = base_env();
    let receipt = publication::land(&main_dir, "plain", &env).expect("land without manifest");
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "42\n");

    // Explicit `LandOptions::verify_cmd` still gates a repo without tofu.delivery.json.
    create_branch(&main_dir, "bad-explicit", "a.txt", "BAD\n", "bad explicit");
    let refused = publication::land_with_options(
        &main_dir,
        "bad-explicit",
        &publication::LandOptions {
            verify_cmd: Some("! grep -q BAD a.txt".into()),
            skip_verify: false,
        },
        &env,
    )
    .expect("explicit verify refusal");
    assert_eq!(refused["status"], json!("refused"), "{refused}");
    assert_eq!(refused["repair_kind"], json!("verify_failed"), "{refused}");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "42\n");
}

#[test]
fn publication_land_replan_lands_when_combined_merge_passes_verify() {
    let tmp = TestDir::new("replan-pass");
    let verify_log = tmp.path().join("verify.log");
    let marker = tmp.path().join("a-landed.marker");
    let verify_script = tmp.path().join("verify.sh");
    let cli_bin = env!("CARGO_BIN_EXE_tofu-project-cli");
    write_exec(
        &verify_script,
        &format!(
            r#"#!/bin/sh
set -eu
a=$(cat a.txt)
b=$(cat b.txt)
printf 'branch=%s base=%s a=%s b=%s\n' "$TOFU_DELIVERY_BRANCH" "$TOFU_DELIVERY_BASE_SHA" "$a" "$b" >> "{verify_log}"
if [ "$TOFU_DELIVERY_BRANCH" = "branch-b" ] && [ ! -f "{marker}" ]; then
  : > "{marker}"
  "{cli}" land branch-a --into "$TOFU_DELIVERY_CHECKOUT" >/dev/null
fi
"#,
            verify_log = verify_log.display(),
            marker = marker.display(),
            cli = cli_bin,
        ),
    );
    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().expect("utf8 verify"),
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "cleanupWorktree": false,
        "probes": []
    });
    let main_dir = init_base_repo(tmp.path(), Some(&manifest));
    create_branch(&main_dir, "branch-a", "a.txt", "1\n", "A sets a=1");
    create_branch(&main_dir, "branch-b", "b.txt", "1\n", "B sets b=1");

    let env = base_env();
    let receipt = publication::land(&main_dir, "branch-b", &env).expect("land after replan");
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "1\n");
    assert_eq!(fs::read_to_string(main_dir.join("b.txt")).unwrap(), "1\n");

    let log_lines: Vec<String> = fs::read_to_string(&verify_log)
        .expect("read verify log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(log_lines.len(), 3, "verify log:\n{}", log_lines.join("\n"));
    assert!(log_lines[2].ends_with("a=1 b=1"), "{}", log_lines[2]);
}

#[test]
fn landing_queue_and_cli_enforce_verify_cmd_and_support_emergency_skip_verify() {
    let tmp = TestDir::new("queue-skip");
    let verify_script = tmp.path().join("verify.sh");
    write_exec(
        &verify_script,
        "#!/bin/sh\nset -eu\n! grep -q 'EMERGENCY' a.txt\n",
    );
    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().expect("utf8 verify"),
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "cleanupWorktree": false,
        "probes": []
    });
    let main_dir = init_base_repo(tmp.path(), Some(&manifest));
    let head_before = git(&main_dir, &["rev-parse", "refs/heads/main"]);
    create_branch(
        &main_dir,
        "hotfix-queue",
        "a.txt",
        "EMERGENCY\n",
        "emergency queue",
    );
    create_branch(
        &main_dir,
        "hotfix-cli",
        "a.txt",
        "EMERGENCY\n",
        "emergency cli",
    );

    let env = base_env();
    let queue = LandingQueue::open(&main_dir, env.clone()).expect("open queue");
    let refused = queue
        .land_branch("hotfix-queue", "conv-q", 1)
        .expect("queue land_branch refuses");
    assert_eq!(refused["status"], json!("refused"), "{refused}");
    assert_eq!(refused["landed"], json!(false), "{refused}");
    assert_eq!(refused["repair_kind"], json!("verify_failed"), "{refused}");
    assert_eq!(
        git(&main_dir, &["rev-parse", "refs/heads/main"]),
        head_before
    );

    // Explicit `skip_verify: true` bypasses the gate for emergency ops.
    let bypassed = queue
        .land_branch_with_options(
            "hotfix-queue",
            "conv-q",
            1,
            &publication::LandOptions {
                verify_cmd: None,
                skip_verify: true,
            },
        )
        .expect("skip_verify lands");
    assert_eq!(bypassed["status"], json!("landed"), "{bypassed}");
    assert_eq!(bypassed["landed"], json!(true), "{bypassed}");

    // CLI `tofu-project-cli land` refuses by default and succeeds with `--skip-verify`.
    let cli_bin = env!("CARGO_BIN_EXE_tofu-project-cli");
    let blocked_cli = Command::new(cli_bin)
        .args(["land", "hotfix-cli", "--into", main_dir.to_str().unwrap()])
        .output()
        .expect("run cli land");
    assert!(
        !blocked_cli.status.success(),
        "cli land must fail without --skip-verify: {}",
        String::from_utf8_lossy(&blocked_cli.stdout)
    );
    let skipped_cli = Command::new(cli_bin)
        .args([
            "land",
            "hotfix-cli",
            "--into",
            main_dir.to_str().unwrap(),
            "--skip-verify",
        ])
        .output()
        .expect("run cli land --skip-verify");
    assert!(
        skipped_cli.status.success(),
        "cli land --skip-verify must succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&skipped_cli.stdout),
        String::from_utf8_lossy(&skipped_cli.stderr)
    );
}

#[test]
fn delivery_harness_replan_re_verifies_when_main_advances_concurrently() {
    let tmp = TestDir::new("dh-replan");
    let verify_log = tmp.path().join("verify.log");
    let marker = tmp.path().join("a-landed.marker");
    let verify_script = tmp.path().join("verify.sh");
    let cli_bin = env!("CARGO_BIN_EXE_tofu-project-cli");

    write_exec(
        &verify_script,
        &format!(
            r#"#!/bin/sh
set -eu
a=$(cat a.txt)
b=$(cat b.txt)
printf 'branch=%s base=%s a=%s b=%s\n' "$TOFU_DELIVERY_BRANCH" "$TOFU_DELIVERY_BASE_SHA" "$a" "$b" >> "{verify_log}"
if [ "$a" = "1" ] && [ "$b" = "1" ]; then
  echo "delivery semantic conflict: a=1 and b=1" >&2
  exit 1
fi
if [ "$TOFU_DELIVERY_BRANCH" = "branch-b" ] && [ ! -f "{marker}" ]; then
  : > "{marker}"
  "{cli}" land branch-a --into "$TOFU_DELIVERY_CHECKOUT" >/dev/null
fi
"#,
            verify_log = verify_log.display(),
            marker = marker.display(),
            cli = cli_bin,
        ),
    );
    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().expect("utf8 verify"),
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "cleanupWorktree": false,
        "probes": []
    });
    let main_dir = init_base_repo(tmp.path(), Some(&manifest));
    create_branch(&main_dir, "branch-a", "a.txt", "1\n", "A sets a=1");
    create_branch(&main_dir, "branch-b", "b.txt", "1\n", "B sets b=1");

    let harness = DeliveryHarness::open(&main_dir, None, base_env()).expect("open harness");
    let receipt = harness
        .deliver("branch-b", "conv-b", 1, &DeliveryOptions::default())
        .expect("deliver returns blocked receipt");

    assert_eq!(receipt["status"], json!("blocked"), "{receipt}");
    assert_eq!(
        receipt["blocked"][0]["kind"],
        json!("verify_failed"),
        "{receipt}"
    );
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "1\n");
    assert_eq!(fs::read_to_string(main_dir.join("b.txt")).unwrap(), "0\n");

    let log_lines: Vec<String> = fs::read_to_string(&verify_log)
        .expect("read verify log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(log_lines.len(), 3, "verify log:\n{}", log_lines.join("\n"));
    assert!(log_lines[2].ends_with("a=1 b=1"), "{}", log_lines[2]);
}

#[test]
fn publication_land_fails_closed_on_malformed_delivery_manifest() {
    let tmp = TestDir::new("bad-manifest");
    let main_dir = init_base_repo(tmp.path(), None);
    fs::write(main_dir.join(MANIFEST_FILENAME), "{not valid json").expect("write bad manifest");
    git(&main_dir, &["add", MANIFEST_FILENAME]);
    git(&main_dir, &["commit", "-qm", "corrupt delivery manifest"]);
    let head_before = git(&main_dir, &["rev-parse", "refs/heads/main"]);
    create_branch(&main_dir, "topic", "a.txt", "1\n", "topic");

    let env = base_env();
    let err = publication::land(&main_dir, "topic", &env)
        .expect_err("corrupt tofu.delivery.json must fail closed");
    assert!(
        err.to_string().contains("invalid delivery manifest"),
        "{err}"
    );
    assert_eq!(
        git(&main_dir, &["rev-parse", "refs/heads/main"]),
        head_before
    );
}
