//! End-to-end real-Git behavioral tests for the Harness-First Deterministic
//! Delivery State Machine (`delivery_harness`, `delivery_manifest`, and
//! `tofu-project-cli deliver|drain-delivery|delivery-status|validate-delivery-manifest`).
//!
//! Every scenario operates on real temporary Git repositories and real linked
//! worktrees — zero mocked Git operations, zero sleeps or debounce timers.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use tofu_contracts::generated_delivery_manifest::{
    DeliveryManifestV1, DeliveryStateV1, PostLandPolicy, ResolverKind, ResolverPacketV1,
    MANIFEST_FILENAME, SELF_REBUILD_ENV_SENTINEL, STATE_FILENAME,
};
use tofu_project::delivery_harness::{
    DeliveryHarness, DeliveryOptions, ReexecResult, SelfRebuildHooks,
};
use tofu_project::delivery_manifest::{
    load_manifest, parse_and_validate_manifest, validate_manifest_report,
};
use tofu_project::error::{ProjectError, ProjectResult};
use tofu_project::git_landing_engine::queue::LandingQueue;

static DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-delivery-e2e-{label}-{}-{seq}",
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
            !up.starts_with("GIT_") && up != SELF_REBUILD_ENV_SENTINEL
        })
        .collect()
}

fn init_repo_with_manifest(root: &Path, manifest: &Value) -> PathBuf {
    let main_dir = root.join("main");
    fs::create_dir_all(&main_dir).expect("mkdir main");
    git(&main_dir, &["init", "-qb", "main"]);
    git(&main_dir, &["config", "user.name", "Delivery Test"]);
    git(
        &main_dir,
        &["config", "user.email", "delivery-test@example.invalid"],
    );
    fs::create_dir_all(main_dir.join("src")).expect("mkdir src");
    fs::write(main_dir.join("src/base.txt"), "base\n").expect("write base");
    fs::write(main_dir.join("generated_manifest.txt"), "base\n").expect("write gen");
    fs::write(
        main_dir.join(MANIFEST_FILENAME),
        serde_json::to_string_pretty(manifest).expect("encode manifest"),
    )
    .expect("write manifest");
    git(&main_dir, &["add", "."]);
    git(&main_dir, &["commit", "-qm", "chore: initial repository"]);
    main_dir.canonicalize().expect("canonicalize main")
}

fn add_feature_worktree(
    root: &Path,
    main_dir: &Path,
    branch: &str,
    rel_path: &str,
    content: &str,
    subject: &str,
) -> PathBuf {
    let wt_dir = root.join(format!("wt-{branch}"));
    git(
        main_dir,
        &[
            "worktree",
            "add",
            "-qb",
            branch,
            wt_dir.to_str().expect("utf8 wt path"),
        ],
    );
    let file_path = wt_dir.join(rel_path);
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(&file_path, content).expect("write feature file");
    git(&wt_dir, &["add", rel_path]);
    git(&wt_dir, &["commit", "-qm", subject]);
    wt_dir.canonicalize().expect("canonicalize wt")
}

#[test]
fn concurrent_three_branches_coalesce_into_exactly_one_ship_with_generators_and_cleanup() {
    let tmp = TestDir::new("coalesce3");
    let root = tmp.path();

    let gen_script = root.join("gen.sh");
    write_exec(
        &gen_script,
        "#!/bin/sh\nset -eu\nLC_ALL=C ls src/*.txt | sed 's|^src/||; s|\\.txt$||' | sort > generated_manifest.txt\n",
    );
    let verify_script = root.join("verify.sh");
    write_exec(
        &verify_script,
        "#!/bin/sh\nset -eu\nexpected=$(LC_ALL=C ls src/*.txt | sed 's|^src/||; s|\\.txt$||' | sort)\nactual=$(cat generated_manifest.txt)\ntest \"$expected\" = \"$actual\"\n",
    );
    let ship_log = root.join("ship.log");
    let ship_script = root.join("ship.sh");
    write_exec(
        &ship_script,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s|%s\\n' \"$TOFU_DELIVERY_HEAD\" \"$TOFU_DELIVERY_PREV_SHIPPED\" >> \"{}\"\nprintf '{{\"status\":\"shipped\",\"head\":\"%s\"}}\\n' \"$TOFU_DELIVERY_HEAD\"\n",
            ship_log.display()
        ),
    );
    let hook_log = root.join("resolver-hook.log");
    let hook_script = root.join("hook.sh");
    write_exec(
        &hook_script,
        &format!(
            "#!/bin/sh\nset -eu\ncat >> \"{}\"\nprintf '{{\"accepted\":true}}\\n'\n",
            hook_log.display()
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [gen_script.to_str().unwrap()],
        "verifyCmd": verify_script.to_str().unwrap(),
        "shipCmd": ship_script.to_str().unwrap(),
        "postLandPolicy": "coalesced_ship",
        "cleanupWorktree": true,
        "resolverHook": hook_script.to_str().unwrap(),
        "probes": ["GET:/health:200"]
    });
    let main_dir = init_repo_with_manifest(root, &manifest);

    let wt_a = add_feature_worktree(root, &main_dir, "feat-a", "src/a.txt", "a\n", "feat: add a");
    let wt_b = add_feature_worktree(root, &main_dir, "feat-b", "src/b.txt", "b\n", "feat: add b");
    let wt_c = add_feature_worktree(root, &main_dir, "feat-c", "src/c.txt", "c\n", "feat: add c");

    let env = base_env();
    let queue = LandingQueue::open(&main_dir, env.clone()).expect("open queue");
    queue.submit("feat-a", "conv-a", 1).expect("submit a");
    queue.submit("feat-b", "conv-b", 1).expect("submit b");
    queue.submit("feat-c", "conv-c", 1).expect("submit c");

    let harness = DeliveryHarness::open(&main_dir, None, env).expect("open harness");
    let opts = DeliveryOptions::default();
    let first = harness.drain(&opts).expect("drain 3 branches");

    assert_eq!(first["status"], json!("ok"));
    assert_eq!(first["landed"].as_array().unwrap().len(), 3);
    assert_eq!(first["shipCount"], json!(1));
    assert!(first["resolverPackets"].as_array().unwrap().is_empty());

    // All 3 files and regenerated manifest exist on main.
    assert_eq!(
        fs::read_to_string(main_dir.join("src/a.txt")).unwrap(),
        "a\n"
    );
    assert_eq!(
        fs::read_to_string(main_dir.join("src/b.txt")).unwrap(),
        "b\n"
    );
    assert_eq!(
        fs::read_to_string(main_dir.join("src/c.txt")).unwrap(),
        "c\n"
    );
    assert_eq!(
        fs::read_to_string(main_dir.join("generated_manifest.txt")).unwrap(),
        "a\nb\nbase\nc\n"
    );

    // Linked worktrees & branches were automatically cleaned up.
    assert!(!wt_a.exists(), "feat-a worktree should be removed");
    assert!(!wt_b.exists(), "feat-b worktree should be removed");
    assert!(!wt_c.exists(), "feat-c worktree should be removed");
    let remaining_branches = git(&main_dir, &["branch", "--format=%(refname:short)"]);
    assert_eq!(remaining_branches, "main");

    // Exact coalesced release train: shipCmd ran ONCE for the final head.
    let final_head = git(&main_dir, &["rev-parse", "HEAD"]);
    let ship_lines: Vec<String> = fs::read_to_string(&ship_log)
        .expect("read ship log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(ship_lines.len(), 1, "expected exactly 1 coalesced ship");
    assert_eq!(ship_lines[0], format!("{final_head}|"));
    assert!(
        !hook_log.exists(),
        "resolverHook must NEVER be invoked on deterministic happy path"
    );

    // Persisted delivery state records lastShippedHead == final_head.
    let state: DeliveryStateV1 = serde_json::from_str(
        &fs::read_to_string(main_dir.join(".git").join(STATE_FILENAME)).expect("read state"),
    )
    .expect("parse state");
    assert_eq!(state.last_landed_head.as_deref(), Some(final_head.as_str()));
    assert_eq!(
        state.last_shipped_head.as_deref(),
        Some(final_head.as_str())
    );
    assert!(state.blocked_packets.is_empty());

    // Draining again when queue is empty and head == lastShippedHead is a 0-ship no-op.
    let second = harness.drain(&opts).expect("second drain");
    assert_eq!(second["status"], json!("ok"));
    assert_eq!(second["shipCount"], json!(0));
    assert_eq!(
        fs::read_to_string(&ship_log).unwrap().lines().count(),
        1,
        "idempotent drain must not re-ship already-shipped head"
    );
}

#[test]
fn branch_arriving_during_ship_is_immediately_picked_up_without_sleep_or_debounce() {
    let tmp = TestDir::new("arrive-during-ship");
    let root = tmp.path();
    let cli_bin = env!("CARGO_BIN_EXE_tofu-project-cli");

    let ship_log = root.join("ship.log");
    let queued_receipt = root.join("late-deliver.json");
    let sentinel_file = root.join("ship-once.marker");
    let ship_script = root.join("ship.sh");
    write_exec(
        &ship_script,
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s|%s\n' "$TOFU_DELIVERY_HEAD" "$TOFU_DELIVERY_PREV_SHIPPED" >> "{ship_log}"
if [ ! -f "{sentinel}" ]; then
  touch "{sentinel}"
  "{cli}" deliver feat-late --into "$TOFU_DELIVERY_CHECKOUT" --owner late-conv --user-id 2 > "{queued_receipt}"
fi
printf '{{"status":"shipped","head":"%s"}}\n' "$TOFU_DELIVERY_HEAD"
"#,
            ship_log = ship_log.display(),
            sentinel = sentinel_file.display(),
            cli = cli_bin,
            queued_receipt = queued_receipt.display(),
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": null,
        "shipCmd": ship_script.to_str().unwrap(),
        "postLandPolicy": "coalesced_ship",
        "cleanupWorktree": true
    });
    let main_dir = init_repo_with_manifest(root, &manifest);

    let wt_early = add_feature_worktree(
        root,
        &main_dir,
        "feat-early",
        "src/early.txt",
        "early\n",
        "feat: early",
    );
    let wt_late = add_feature_worktree(
        root,
        &main_dir,
        "feat-late",
        "src/late.txt",
        "late\n",
        "feat: late",
    );

    let out = Command::new(cli_bin)
        .args([
            "deliver",
            "feat-early",
            "--into",
            main_dir.to_str().unwrap(),
            "--owner",
            "early-conv",
            "--user-id",
            "1",
        ])
        .output()
        .expect("run tofu-project-cli deliver");
    assert!(
        out.status.success(),
        "deliver failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("parse deliver receipt");
    assert_eq!(receipt["status"], json!("ok"));
    assert_eq!(receipt["landed"].as_array().unwrap().len(), 2);
    assert_eq!(receipt["shipCount"], json!(2));

    // Concurrent caller during ship saw `driverActive: true` and returned `queued`.
    let late_out: Value =
        serde_json::from_str(&fs::read_to_string(&queued_receipt).expect("read late receipt"))
            .expect("parse late receipt");
    assert_eq!(late_out["status"], json!("queued"));
    assert_eq!(late_out["driverActive"], json!(true));

    // Active driver immediately picked up feat-late after ship #1 finished (zero sleep!).
    assert_eq!(
        fs::read_to_string(main_dir.join("src/early.txt")).unwrap(),
        "early\n"
    );
    assert_eq!(
        fs::read_to_string(main_dir.join("src/late.txt")).unwrap(),
        "late\n"
    );
    assert!(!wt_early.exists());
    assert!(!wt_late.exists());

    let lines: Vec<String> = fs::read_to_string(&ship_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 2);
    let first_head = lines[0].split('|').next().unwrap();
    let second_parts: Vec<&str> = lines[1].split('|').collect();
    assert_eq!(second_parts[1], first_head);
    assert_eq!(second_parts[0], git(&main_dir, &["rev-parse", "HEAD"]));
}

#[test]
fn three_way_merge_conflict_emits_resolver_packet_invokes_hook_and_resumes_cleanly() {
    let tmp = TestDir::new("conflict");
    let root = tmp.path();

    let ship_log = root.join("ship.log");
    let ship_script = root.join("ship.sh");
    write_exec(
        &ship_script,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$TOFU_DELIVERY_HEAD\" >> \"{}\"\nprintf '{{\"status\":\"shipped\"}}\\n'\n",
            ship_log.display()
        ),
    );
    let packet_capture = root.join("captured-packet.json");
    let hook_count = root.join("hook-invocations.log");
    let hook_script = root.join("hook.sh");
    write_exec(
        &hook_script,
        &format!(
            "#!/bin/sh\nset -eu\necho invoked >> \"{}\"\ncat > \"{}\"\nprintf '{{\"accepted\":true,\"disposition\":\"resolver_woken\"}}\\n'\n",
            hook_count.display(),
            packet_capture.display()
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": null,
        "shipCmd": ship_script.to_str().unwrap(),
        "postLandPolicy": "coalesced_ship",
        "cleanupWorktree": true,
        "resolverHook": hook_script.to_str().unwrap()
    });
    let main_dir = init_repo_with_manifest(root, &manifest);

    // Branch off base before main edits src/base.txt.
    let wt_conflict = add_feature_worktree(
        root,
        &main_dir,
        "feat-conflict",
        "src/base.txt",
        "source rewrite\n",
        "feat: rewrite shared base file",
    );
    let wt_clean = add_feature_worktree(
        root,
        &main_dir,
        "feat-clean",
        "src/clean.txt",
        "clean\n",
        "feat: independent clean change",
    );

    // Advance main on the same file to create a real 3-way conflict.
    fs::write(main_dir.join("src/base.txt"), "main rewrite\n").expect("edit main");
    git(
        &main_dir,
        &["commit", "-qam", "main: update shared base file"],
    );

    let env = base_env();
    let queue = LandingQueue::open(&main_dir, env.clone()).expect("open queue");
    queue
        .submit("feat-conflict", "conv-conflict", 7)
        .expect("submit conflict");
    queue
        .submit("feat-clean", "conv-clean", 8)
        .expect("submit clean");

    let harness = DeliveryHarness::open(&main_dir, None, env).expect("open harness");
    let opts = DeliveryOptions::default();
    let report = harness.drain(&opts).expect("drain with conflict");

    // feat-conflict is blocked, while feat-clean STILL landed and shipped!
    assert_eq!(report["status"], json!("partial"));
    assert_eq!(report["landed"].as_array().unwrap().len(), 1);
    assert_eq!(report["landed"][0]["branch"], json!("feat-clean"));
    assert_eq!(report["blocked"].as_array().unwrap().len(), 1);
    assert_eq!(report["shipCount"], json!(1));
    assert!(!wt_clean.exists(), "clean worktree should be removed");
    assert!(
        wt_conflict.exists(),
        "blocked conflict worktree must stay intact for resolver"
    );

    // Verify structured ResolverPacket delivered to resolverHook on stdin.
    let captured: ResolverPacketV1 = serde_json::from_str(
        &fs::read_to_string(&packet_capture).expect("resolver hook capture file"),
    )
    .expect("parse ResolverPacketV1");
    assert_eq!(captured.kind, ResolverKind::MergeConflict);
    assert_eq!(captured.branch.as_deref(), Some("feat-conflict"));
    assert_eq!(captured.owner.as_deref(), Some("conv-conflict"));
    assert_eq!(captured.owner_user_id, Some(7));
    assert_eq!(
        captured.source_intent.as_ref().map(|s| s.subject.as_str()),
        Some("feat: rewrite shared base file")
    );
    assert!(
        captured
            .target_intent
            .iter()
            .any(|c| c.subject == "main: update shared base file"),
        "targetIntent must capture main's conflicting commit intent: {:?}",
        captured.target_intent
    );
    assert_eq!(captured.conflict_paths, vec!["src/base.txt"]);
    let diff = captured.conflict_diff.as_deref().unwrap_or_default();
    assert!(
        diff.contains("source rewrite") && diff.contains("main rewrite"),
        "conflictDiff should include both sides: {diff}"
    );
    assert!(captured.resume_command.contains("deliver feat-conflict"));

    // Hook dispatch receipt was recorded in report and fired EXACTLY ONCE
    // even though feat-clean landed and moved main HEAD afterward.
    assert_eq!(report["resolverDispatches"].as_array().unwrap().len(), 1);
    assert_eq!(report["resolverDispatches"][0]["ok"], json!(true));
    assert_eq!(
        report["resolverDispatches"][0]["response"]["disposition"],
        json!("resolver_woken")
    );
    assert_eq!(
        fs::read_to_string(&hook_count).unwrap().lines().count(),
        1,
        "resolverHook must not be re-invoked after unrelated clean merge"
    );

    // Simulate Resolver LLM resolving conflict on feat-conflict and resuming via deliver().
    let merge_res = Command::new("git")
        .current_dir(&wt_conflict)
        .args(["merge", "--no-edit", "main"])
        .output()
        .expect("git merge");
    assert!(
        !merge_res.status.success(),
        "expected conflict in resolver wt"
    );
    fs::write(wt_conflict.join("src/base.txt"), "resolved both sides\n").expect("resolve file");
    git(&wt_conflict, &["add", "src/base.txt"]);
    git(
        &wt_conflict,
        &[
            "commit",
            "-qm",
            "fix: resolve conflict between main and feat",
        ],
    );

    let resumed = harness
        .deliver("feat-conflict", "conv-conflict", 7, &opts)
        .expect("resume deliver");
    assert_eq!(resumed["status"], json!("ok"));
    assert_eq!(resumed["landed"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["shipCount"], json!(1));
    assert_eq!(
        fs::read_to_string(main_dir.join("src/base.txt")).unwrap(),
        "resolved both sides\n"
    );
    assert!(
        !wt_conflict.exists(),
        "resolved worktree should be cleaned up"
    );
    assert_eq!(fs::read_to_string(&ship_log).unwrap().lines().count(), 2);
}

#[test]
fn verify_cmd_failure_blocks_landing_leaves_main_untouched_and_emits_resolver_packet() {
    let tmp = TestDir::new("verify-fail");
    let root = tmp.path();

    let verify_script = root.join("verify.sh");
    write_exec(
        &verify_script,
        "#!/bin/sh\nset -eu\nif grep -q 'BROKEN' src/*.txt; then echo 'lint: forbidden BROKEN token' >&2; exit 42; fi\n",
    );
    let ship_log = root.join("ship.log");
    let ship_script = root.join("ship.sh");
    write_exec(
        &ship_script,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$TOFU_DELIVERY_HEAD\" >> \"{}\"\nprintf '{{\"status\":\"shipped\"}}\\n'\n",
            ship_log.display()
        ),
    );
    let packet_capture = root.join("verify-packet.json");
    let hook_script = root.join("hook.sh");
    write_exec(
        &hook_script,
        &format!(
            "#!/bin/sh\nset -eu\ncat > \"{}\"\nprintf '{{\"accepted\":true}}\\n'\n",
            packet_capture.display()
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": verify_script.to_str().unwrap(),
        "shipCmd": ship_script.to_str().unwrap(),
        "postLandPolicy": "coalesced_ship",
        "cleanupWorktree": true,
        "resolverHook": hook_script.to_str().unwrap()
    });
    let main_dir = init_repo_with_manifest(root, &manifest);
    let head_before = git(&main_dir, &["rev-parse", "HEAD"]);

    let wt = add_feature_worktree(
        root,
        &main_dir,
        "feat-broken",
        "src/bad.txt",
        "BROKEN\n",
        "feat: introduce broken marker",
    );

    let harness = DeliveryHarness::open(&main_dir, None, base_env()).expect("open harness");
    let opts = DeliveryOptions::default();
    let blocked = harness
        .deliver("feat-broken", "conv-broken", 3, &opts)
        .expect("deliver broken branch");

    assert_eq!(blocked["status"], json!("blocked"));
    assert_eq!(blocked["shipCount"], json!(0));
    assert_eq!(
        git(&main_dir, &["rev-parse", "HEAD"]),
        head_before,
        "main HEAD must remain completely untouched when verifyCmd fails"
    );
    assert!(
        !ship_log.exists(),
        "shipCmd must not run when nothing landed"
    );

    let pkt: ResolverPacketV1 =
        serde_json::from_str(&fs::read_to_string(&packet_capture).expect("read verify packet"))
            .expect("parse verify packet");
    assert_eq!(pkt.kind, ResolverKind::VerifyFailed);
    assert_eq!(pkt.exit_code, Some(42));
    assert!(pkt.stderr.contains("forbidden BROKEN token"));
    assert_eq!(pkt.branch.as_deref(), Some("feat-broken"));

    // Fix the branch and re-deliver -> lands and ships cleanly.
    fs::write(wt.join("src/bad.txt"), "OK\n").expect("fix file");
    git(&wt, &["commit", "-qam", "fix: replace broken marker"]);
    let fixed = harness
        .deliver("feat-broken", "conv-broken", 3, &opts)
        .expect("re-deliver fixed branch");
    assert_eq!(fixed["status"], json!("ok"));
    assert_eq!(fixed["landed"].as_array().unwrap().len(), 1);
    assert_eq!(fixed["shipCount"], json!(1));
    assert_eq!(
        fs::read_to_string(main_dir.join("src/bad.txt")).unwrap(),
        "OK\n"
    );
}

#[test]
fn ship_cmd_rollback_preserves_last_shipped_head_and_emits_resolver_packet() {
    let tmp = TestDir::new("ship-rollback");
    let root = tmp.path();

    let fail_flag = root.join("fail-ship.flag");
    let ship_count_file = root.join("ship-attempts.log");
    let ship_script = root.join("ship.sh");
    write_exec(
        &ship_script,
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s\n' "$TOFU_DELIVERY_HEAD" >> "{count}"
if [ -f "{flag}" ]; then
  echo "probe GET:/api/health failed with 503; rolled back" >&2
  printf '{{"status":"rolled_back","rolledBackTo":"%s","failedProbe":"GET:/api/health:200"}}\n' "$TOFU_DELIVERY_PREV_SHIPPED"
  exit 1
fi
printf '{{"status":"shipped","head":"%s"}}\n' "$TOFU_DELIVERY_HEAD"
"#,
            count = ship_count_file.display(),
            flag = fail_flag.display(),
        ),
    );
    let packet_capture = root.join("ship-packet.json");
    let hook_script = root.join("hook.sh");
    write_exec(
        &hook_script,
        &format!(
            "#!/bin/sh\nset -eu\ncat > \"{}\"\nprintf '{{\"accepted\":true}}\\n'\n",
            packet_capture.display()
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": null,
        "shipCmd": ship_script.to_str().unwrap(),
        "postLandPolicy": "coalesced_ship",
        "cleanupWorktree": true,
        "resolverHook": hook_script.to_str().unwrap()
    });
    let main_dir = init_repo_with_manifest(root, &manifest);

    // 1. First feature lands and ships cleanly -> establishes lastShippedHead = H1.
    add_feature_worktree(root, &main_dir, "feat-1", "src/one.txt", "1\n", "feat: one");
    let harness = DeliveryHarness::open(&main_dir, None, base_env()).expect("open harness");
    let opts = DeliveryOptions::default();
    let r1 = harness
        .deliver("feat-1", "conv-1", 1, &opts)
        .expect("deliver 1");
    assert_eq!(r1["status"], json!("ok"));
    let h1 = git(&main_dir, &["rev-parse", "HEAD"]);

    // 2. Arm rollback failure and deliver second feature -> lands H2, ship rolls back!
    fs::write(&fail_flag, "1").expect("arm ship failure");
    add_feature_worktree(
        root,
        &main_dir,
        "feat-2",
        "src/two.txt",
        "2\n",
        "feat: two (breaks live health probe)",
    );
    let r2 = harness
        .deliver("feat-2", "conv-2", 1, &opts)
        .expect("deliver 2");
    assert_eq!(r2["status"], json!("blocked"));
    assert_eq!(r2["shipBlocked"], json!(true));
    let h2 = git(&main_dir, &["rev-parse", "HEAD"]);
    assert_ne!(h1, h2);

    // lastShippedHead must STILL be H1 (never advanced past a failed/rolled-back ship!).
    let state: DeliveryStateV1 = serde_json::from_str(
        &fs::read_to_string(main_dir.join(".git").join(STATE_FILENAME)).expect("read state"),
    )
    .expect("parse state");
    assert_eq!(state.last_landed_head.as_deref(), Some(h2.as_str()));
    assert_eq!(state.last_shipped_head.as_deref(), Some(h1.as_str()));
    assert!(state.blocked_packets.contains_key("__ship__"));

    let pkt: ResolverPacketV1 =
        serde_json::from_str(&fs::read_to_string(&packet_capture).expect("read ship packet"))
            .expect("parse ship packet");
    assert_eq!(pkt.kind, ResolverKind::ShipRollback);
    assert_eq!(pkt.target_head, h2);
    assert_eq!(
        pkt.rollback_receipt
            .as_ref()
            .and_then(|m| m.get("status"))
            .and_then(Value::as_str),
        Some("rolled_back")
    );
    assert_eq!(
        pkt.rollback_receipt
            .as_ref()
            .and_then(|m| m.get("rolledBackTo"))
            .and_then(Value::as_str),
        Some(h1.as_str())
    );
    assert!(pkt.resume_command.contains("--retry-ship"));

    // Passive drain without --retry-ship does NOT spin-loop shipCmd on broken H2.
    let passive = harness.drain(&opts).expect("passive drain");
    assert_eq!(passive["shipCount"], json!(0));
    assert_eq!(
        fs::read_to_string(&ship_count_file)
            .unwrap()
            .lines()
            .count(),
        2
    );

    // Fix live issue and retry ship -> advances lastShippedHead to H2 & clears block.
    fs::remove_file(&fail_flag).expect("disarm ship failure");
    let retry_opts = DeliveryOptions {
        retry_ship: true,
        ..Default::default()
    };
    let recovered = harness.drain(&retry_opts).expect("retry ship");
    assert_eq!(recovered["status"], json!("ok"));
    assert_eq!(recovered["shipCount"], json!(1));
    let state_after: DeliveryStateV1 = serde_json::from_str(
        &fs::read_to_string(main_dir.join(".git").join(STATE_FILENAME)).expect("read state"),
    )
    .expect("parse state");
    assert_eq!(state_after.last_shipped_head.as_deref(), Some(h2.as_str()));
    assert!(!state_after.blocked_packets.contains_key("__ship__"));
}

struct FakeStaleHooks {
    rebuilt_bin: PathBuf,
}

impl SelfRebuildHooks for FakeStaleHooks {
    fn check_source_pin(&self, _checkout: &Path) -> ProjectResult<Value> {
        Err(ProjectError::tool_stale(
            "simulated stale binary",
            json!({"simulated": true}),
        ))
    }

    fn locate_rebuilt_binary(
        &self,
        _checkout: &Path,
        _env: &HashMap<String, String>,
    ) -> ProjectResult<PathBuf> {
        Ok(self.rebuilt_bin.clone())
    }

    fn reexec_binary(
        &self,
        binary: &Path,
        cli_args: &[String],
        env: &HashMap<String, String>,
    ) -> ProjectResult<ReexecResult> {
        let mut cmd = Command::new(binary);
        cmd.args(cli_args);
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.env(SELF_REBUILD_ENV_SENTINEL, "1");
        let out = cmd.output().expect("exec fake fresh binary");
        Ok(ReexecResult {
            exit_code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

#[test]
fn tool_stale_self_rebuilds_and_reexecs_once_with_anti_loop_guard() {
    let tmp = TestDir::new("tool-stale");
    let root = tmp.path();

    let rebuild_marker = root.join("rebuild.ran");
    let rebuild_script = root.join("rebuild.sh");
    write_exec(
        &rebuild_script,
        &format!(
            "#!/bin/sh\nset -eu\necho rebuilt >> \"{}\"\n",
            rebuild_marker.display()
        ),
    );
    let fresh_bin = root.join("fake-fresh-cli");
    write_exec(
        &fresh_bin,
        &format!(
            "#!/bin/sh\nset -eu\ntest \"${{{sentinel}:-}}\" = \"1\"\nprintf '{{\"status\":\"ok\",\"fromFreshBinary\":true}}\\n'\n",
            sentinel = SELF_REBUILD_ENV_SENTINEL
        ),
    );
    let packet_capture = root.join("tool-packet.json");
    let hook_script = root.join("hook.sh");
    write_exec(
        &hook_script,
        &format!(
            "#!/bin/sh\nset -eu\ncat > \"{}\"\nprintf '{{\"accepted\":true}}\\n'\n",
            packet_capture.display()
        ),
    );

    let manifest = json!({
        "schemaVersion": 1,
        "landBranch": "main",
        "generators": [],
        "verifyCmd": null,
        "shipCmd": null,
        "postLandPolicy": "verify_only",
        "toolRebuildCmd": rebuild_script.to_str().unwrap(),
        "resolverHook": hook_script.to_str().unwrap()
    });
    let main_dir = init_repo_with_manifest(root, &manifest);

    // Sub-case A: stale binary triggers rebuild + single re-exec with sentinel=1.
    let hooks = FakeStaleHooks {
        rebuilt_bin: fresh_bin,
    };
    let harness = DeliveryHarness::open(&main_dir, None, base_env()).expect("open harness");
    let res = harness
        .drain_with_hooks(
            &DeliveryOptions {
                cli_args: vec!["drain-delivery".into()],
                ..Default::default()
            },
            &hooks,
        )
        .expect("self-rebuild drain");
    assert_eq!(res["status"], json!("ok"));
    assert_eq!(res["selfRebuilt"], json!(true));
    assert_eq!(res["fromFreshBinary"], json!(true));
    assert_eq!(
        fs::read_to_string(&rebuild_marker).unwrap().lines().count(),
        1
    );
    assert!(!packet_capture.exists());

    // Sub-case B: TOFU_DELIVERY_SELF_REBUILT=1 already set -> refuses loop and emits ResolverPacket!
    let mut already_rebuilt_env = base_env();
    already_rebuilt_env.insert(SELF_REBUILD_ENV_SENTINEL.into(), "1".into());
    let harness_sentinel =
        DeliveryHarness::open(&main_dir, None, already_rebuilt_env).expect("open harness");
    let refused = harness_sentinel
        .drain_with_hooks(&DeliveryOptions::default(), &hooks)
        .expect("anti-loop drain");
    assert_eq!(refused["status"], json!("blocked"));
    assert_eq!(refused["reason"], json!("tool_rebuild_failed"));
    assert_eq!(
        fs::read_to_string(&rebuild_marker).unwrap().lines().count(),
        1,
        "anti-loop sentinel must prevent running toolRebuildCmd a second time"
    );
    let pkt: ResolverPacketV1 =
        serde_json::from_str(&fs::read_to_string(&packet_capture).expect("read tool packet"))
            .expect("parse tool packet");
    assert_eq!(pkt.kind, ResolverKind::ToolRebuildFailed);
    assert!(pkt.stderr.contains(SELF_REBUILD_ENV_SENTINEL));
}

#[test]
fn validates_repo_root_tofu_delivery_manifest_and_external_project_manifest() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root");
    let env = base_env();
    let (tofu_manifest, path) =
        load_manifest(repo_root, None, &env).expect("load tofu.delivery.json");
    assert_eq!(
        path.file_name().and_then(|s| s.to_str()),
        Some(MANIFEST_FILENAME)
    );
    assert_eq!(tofu_manifest.land_branch, "main");
    assert_eq!(
        tofu_manifest.post_land_policy,
        PostLandPolicy::CoalescedShip
    );
    assert!(tofu_manifest.ship_cmd.is_some());
    assert!(tofu_manifest.cleanup_worktree);

    let report = validate_manifest_report(repo_root, None, &env).expect("validate report");
    assert_eq!(report["ok"], json!(true));

    // External project manifest (non-ToFu repo with custom trunk branch & verify_only policy).
    let ext: DeliveryManifestV1 = parse_and_validate_manifest(
        r#"{
            "schemaVersion": 1,
            "landBranch": "trunk",
            "generators": ["npm run codegen"],
            "verifyCmd": "npm test",
            "shipCmd": null,
            "postLandPolicy": "verify_only",
            "cleanupWorktree": false
        }"#,
        "external/tofu.delivery.json",
    )
    .expect("external manifest valid");
    assert_eq!(ext.land_branch, "trunk");
    assert_eq!(ext.post_land_policy, PostLandPolicy::VerifyOnly);
    assert!(!ext.cleanup_worktree);

    // Fail-closed validation checks:
    // 1. coalesced_ship without shipCmd must fail.
    let missing_ship = parse_and_validate_manifest(
        r#"{"schemaVersion":1,"landBranch":"main","generators":[],"postLandPolicy":"coalesced_ship"}"#,
        "bad-ship.json",
    )
    .unwrap_err()
    .to_string();
    assert!(
        missing_ship.contains("requires a non-empty shipCmd"),
        "{missing_ship}"
    );

    // 2. Unknown fields must fail closed (deny_unknown_fields).
    let unknown_field = parse_and_validate_manifest(
        r#"{"schemaVersion":1,"landBranch":"main","generators":[],"postLandPolicy":"manual","debounceMs":500}"#,
        "bad-knob.json",
    )
    .unwrap_err()
    .to_string();
    assert!(unknown_field.contains("unknown field"), "{unknown_field}");
}
