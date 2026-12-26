use super::*;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn git(path: &Path, args: &[&str]) -> String {
    cl_git(path, args, &std::env::vars().collect(), &[], None, true)
        .unwrap()
        .stdout_str()
        .trim()
        .to_owned()
}

fn env() -> HashMap<String, String> {
    std::env::vars().collect()
}

/// A repository whose canonical checkout is `main` and whose writer is a
/// dedicated linked worktree holding one committed change.
fn repository(root: &TempDirGuard) -> (PathBuf, PathBuf) {
    let main = root.path().join("main");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-qb", "main"]);
    git(&main, &["config", "user.name", "Test"]);
    git(&main, &["config", "user.email", "tests@example.invalid"]);
    fs::write(main.join("file"), "base\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "base"]);
    let writer = root.path().join("writer");
    git(
        &main,
        &["worktree", "add", "-qb", "writer", writer.to_str().unwrap()],
    );
    fs::write(writer.join("file"), "writer\n").unwrap();
    git(&writer, &["commit", "-qam", "writer edit"]);
    (main.canonicalize().unwrap(), writer.canonicalize().unwrap())
}

fn queue_document(main: &Path) -> PathBuf {
    main.join(".git").join("tofu-merge-queue.json")
}

#[cfg(unix)]
#[test]
fn blocked_branch_does_not_hold_ready_commits_or_dispatch_again_after_an_unrelated_merge() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let writer = root.path().join("writer");
    let target = root.path().join("integration");
    fs::create_dir(&writer).unwrap();
    git(&writer, &["init", "-qb", "writer"]);
    git(&writer, &["config", "user.name", "Test"]);
    git(&writer, &["config", "user.email", "tests@example.invalid"]);
    fs::write(writer.join("conflict"), "origin\n").unwrap();
    git(&writer, &["add", "."]);
    git(&writer, &["commit", "-qm", "base"]);
    git(&writer, &["branch", "ready"]);
    git(&writer, &["branch", "blocked"]);
    git(
        &writer,
        &["worktree", "add", "-qb", "main", target.to_str().unwrap()],
    );
    fs::write(target.join("conflict"), "target\n").unwrap();
    git(&target, &["commit", "-qam", "target edit"]);
    git(&writer, &["switch", "-q", "blocked"]);
    fs::write(writer.join("conflict"), "source\n").unwrap();
    let source = {
        git(&writer, &["commit", "-qam", "source edit"]);
        git(&writer, &["rev-parse", "HEAD"])
    };
    git(&writer, &["switch", "-q", "ready"]);
    fs::write(writer.join("ready"), "submitted\n").unwrap();
    git(&writer, &["add", "ready"]);
    git(&writer, &["commit", "-qm", "ready"]);
    let env: HashMap<String, String> = std::env::vars().collect();
    let queue = LandingQueue::open(&target, env.clone()).unwrap();
    queue.submit("blocked", "owner-a", 1).unwrap();
    queue.reconcile().unwrap();
    let first_id = field(&queue.status().unwrap()["records"]["blocked"], "repairId").to_owned();
    assert!(!first_id.is_empty());
    let conflict_owner = queue
        .submit("blocked", "owner-b", 1)
        .expect_err("re-submitting blocked branch under another owner must fail");
    assert!(
        matches!(conflict_owner, ProjectError::Runtime(ref msg) | ProjectError::WorkspaceBusy(ref msg) | ProjectError::Permission(ref msg) | ProjectError::Value(ref msg) if !msg.is_empty()),
        "unexpected error for conflicting owner submit: {conflict_owner:?}"
    );
    queue.submit("ready", "owner-b", 1).unwrap();
    fs::write(writer.join("ready"), "later, unsubmitted\n").unwrap();
    git(&writer, &["commit", "-qam", "further work"]);
    fs::write(writer.join("conflict"), "uncommitted working edit\n").unwrap();
    let before = git(&writer, &["status", "--porcelain"]);
    drop(queue);

    let queue = LandingQueue::open(&target, env.clone()).unwrap();
    queue.drain().unwrap();
    let driver = queue.driver_lock().unwrap();
    let inherited = driver.0.try_clone().unwrap();
    drop(driver);
    queue
        .drain()
        .expect("an inherited descriptor must not retain the previous driver's lease");
    drop(inherited);
    assert_eq!(
        fs::read_to_string(target.join("ready")).unwrap(),
        "submitted\n"
    );
    assert_eq!(
        fs::read_to_string(writer.join("conflict")).unwrap(),
        "uncommitted working edit\n"
    );
    assert_eq!(git(&writer, &["status", "--porcelain"]), before);
    let state = queue.status().unwrap();
    assert_eq!(state["records"]["blocked"]["repairId"], first_id);
    assert_eq!(state["records"]["blocked"]["paths"], json!(["conflict"]));
    assert!(state["records"]["ready"].is_null());

    let dispatcher = root.path().join("dispatch");
    fs::write(
        &dispatcher,
        r#"#!/bin/sh
set -eu
request=$(cat)
case "$request" in *'"owner":"owner-a"'*) ;; *) exit 1 ;; esac
state="$0.received"
if test ! -f "$state"; then printf '%s' "$request" > "$state"; exit 1; fi
test "$(cat "$state")" = "$request"
id=$(printf '%s' "$request" | sed -n 's/^.*"commandId":"\([^"]*\)".*$/\1/p')
printf '{"commandId":"%s","disposition":"replayed"}\n' "$id"
"#,
    )
    .unwrap();
    fs::set_permissions(&dispatcher, fs::Permissions::from_mode(0o700)).unwrap();
    queue.repairs(&dispatcher).unwrap();
    assert!(queue.status().unwrap()["records"]["blocked"]["repair"]["commandId"].is_null());
    drop(queue);
    let queue = LandingQueue::open(&target, env).unwrap();
    queue.repairs(&dispatcher).unwrap();
    assert_eq!(
        queue.status().unwrap()["records"]["blocked"]["repair"]["commandId"],
        first_id
    );

    fs::write(writer.join("conflict"), "origin\n").unwrap();
    git(&writer, &["switch", "-q", "blocked"]);
    git(&writer, &["merge", "-s", "ours", "--no-edit", "main"]);
    fs::write(writer.join("conflict"), "target and source\n").unwrap();
    git(&writer, &["commit", "-qam", "repair"]);
    let repaired = queue.submit("blocked", "owner-a", 1).unwrap();
    assert_ne!(repaired["sourceTip"], source);
    queue.drain().unwrap();
    assert_eq!(
        fs::read_to_string(target.join("conflict")).unwrap(),
        "target and source\n"
    );
    assert_eq!(queue.status().unwrap()["records"], json!({}));
    assert!(git(&target, &["for-each-ref", "refs/tofu/merge-queue"]).is_empty());
}

#[test]
fn a_missing_queue_document_is_bootstrapped_instead_of_refused() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let path = queue_document(&main);
    assert!(!path.exists());

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .expect("an unbound repository bootstraps its queue document");

    assert_eq!(
        receipt["sourceTip"],
        json!(git(&writer, &["rev-parse", "HEAD"]))
    );
    let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(doc["targetRef"], json!("refs/heads/main"));
    assert_eq!(doc["targetCheckout"], json!(main.to_str().unwrap()));
    assert!(!field(&doc, "targetCheckout").is_empty());
    // Honest degradation: with no integration checkout configured the intent
    // is bound to the developer's canonical checkout, and the caller is told
    // that instead of being told it landed on a healthy queue.
    let document = &receipt["queueDocument"];
    assert_eq!(document["state"], json!("created"));
    assert_eq!(document["source"], json!("canonical-checkout"));
    assert_eq!(document["degraded"], json!(true));
    assert_eq!(document["targetCheckout"], json!(main.to_str().unwrap()));
    assert!(field(document, "detail").contains("no integration checkout is configured"));
}

#[test]
fn a_configured_integration_checkout_is_preferred_over_the_canonical_checkout() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let integration = root.path().join("integration");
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
    let integration = integration.canonicalize().unwrap();
    let mut configured = env();
    configured.insert(
        "TOFU_INTEGRATION_CHECKOUT".into(),
        integration.to_str().unwrap().into(),
    );

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, configured)
        .expect("a configured integration checkout owns the bootstrapped document");

    let doc: Value = serde_json::from_slice(&fs::read(queue_document(&main)).unwrap()).unwrap();
    assert_eq!(doc["targetCheckout"], json!(integration.to_str().unwrap()));
    assert_eq!(doc["targetRef"], json!("refs/heads/integration"));
    assert_ne!(doc["targetCheckout"], json!(main.to_str().unwrap()));
    // The configured binding is the non-degraded path: the service drives it.
    let document = &receipt["queueDocument"];
    assert_eq!(document["source"], json!("configured-integration-checkout"));
    assert_eq!(document["degraded"], json!(false));
    assert_eq!(
        document["targetCheckout"],
        json!(integration.to_str().unwrap())
    );
}

#[test]
fn a_blank_target_checkout_is_bootstrapped_instead_of_refused() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let path = queue_document(&main);
    fs::write(
        &path,
        br#"{"targetRef":"refs/heads/main","targetCheckout":"","records":{}}"#,
    )
    .unwrap();

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .expect("a document without target metadata bootstraps itself");

    assert_eq!(
        receipt["sourceTip"],
        json!(git(&writer, &["rev-parse", "HEAD"]))
    );
    let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(doc["targetCheckout"], json!(main.to_str().unwrap()));
    assert_eq!(doc["targetRef"], json!("refs/heads/main"));
    assert_eq!(receipt["queueDocument"]["state"], json!("repaired"));
    assert_eq!(receipt["queueDocument"]["degraded"], json!(true));
}

#[test]
fn a_document_already_bound_to_the_canonical_checkout_is_reported_as_degraded() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let path = queue_document(&main);
    fs::write(
        &path,
        format!(
            r#"{{"targetRef":"refs/heads/main","targetCheckout":{},"records":{{}}}}"#,
            json!(main.to_str().unwrap())
        ),
    )
    .unwrap();

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .expect("a bound document still accepts a checkpoint");

    // The document was not created here, but the receipt must still state
    // the verdict: an absent report would look as healthy as a configured
    // integration checkout.
    let document = &receipt["queueDocument"];
    assert_eq!(document["state"], json!("bound"));
    assert_eq!(document["source"], json!("canonical-checkout"));
    assert_eq!(document["degraded"], json!(true));
    assert_eq!(document["targetCheckout"], json!(main.to_str().unwrap()));
}

#[test]
fn a_document_already_bound_to_a_dedicated_checkout_is_reported_as_healthy() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let integration = root.path().join("integration");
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
    let integration = integration.canonicalize().unwrap();
    let path = queue_document(&main);
    fs::write(
        &path,
        format!(
            r#"{{"targetRef":"refs/heads/integration","targetCheckout":{},"records":{{}}}}"#,
            json!(integration.to_str().unwrap())
        ),
    )
    .unwrap();

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .expect("a dedicated checkout bound by the document accepts a checkpoint");

    let document = &receipt["queueDocument"];
    assert_eq!(document["state"], json!("bound"));
    assert_eq!(document["source"], json!("dedicated-checkout"));
    assert_eq!(document["degraded"], json!(false));
    assert_eq!(
        document["targetCheckout"],
        json!(integration.to_str().unwrap())
    );
}

#[test]
fn a_bound_queue_document_is_never_rewritten() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let path = queue_document(&main);
    let bound = format!(
        r#"{{"targetRef":"refs/heads/main","targetCheckout":{},"records":{{}},"note":"keep"}}"#,
        json!(main.to_str().unwrap())
    );
    fs::write(&path, &bound).unwrap();
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();

    let queue = LandingQueue::open(&main, env()).unwrap();
    assert_eq!(field(&queue.status().unwrap(), "note"), "keep");

    // A checkpoint that refuses before submission must leave the bound
    // document byte-identical instead of bootstrapping over it, and report
    // the exact dirty paths so workers can fix them on the next step.
    fs::write(writer.join("file"), "uncommitted\n").unwrap();
    let error = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("commit the verified writer changes before submitting"),
        "{error}"
    );
    assert!(
        error.contains("file"),
        "dirty checkpoint error must name uncommitted file so workers do not retry blindly: {error}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), bound);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp);
}

#[cfg(unix)]
#[test]
fn a_failed_bootstrap_names_what_failed_instead_of_a_missing_configuration() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let common = main.join(".git");
    let path = queue_document(&main);
    assert!(!path.exists());

    // Seal the common Git directory so the bootstrap can create neither its
    // lock nor the document. A privileged run ignores the mode bits, so it
    // gets a canonical checkout with no branch to bind instead: both are a
    // genuine bootstrap failure rather than a missing configuration.
    fs::set_permissions(&common, fs::Permissions::from_mode(0o500)).unwrap();
    if fs::write(common.join("probe"), b"").is_ok() {
        fs::remove_file(common.join("probe")).unwrap();
        git(&main, &["checkout", "-q", "--detach"]);
    }
    let error = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .unwrap_err()
        .to_string();
    fs::set_permissions(&common, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        error.contains("cannot create the merge queue document"),
        "{error}"
    );
    assert!(
        !error.contains("no configured integration checkout"),
        "{error}"
    );
    assert!(!path.exists());
}

/// Four branches queued at four known ages with no process holding the
/// driver lease: the shape a silently orphaned queue actually has.
fn stranded_queue(root: &TempDirGuard) -> (PathBuf, LandingQueue) {
    let (main, _writer) = repository(root);
    let queue = LandingQueue::open(&main, env()).unwrap();
    let ages = [7200_i64, 5400, 3600, 1800];
    for index in 0..ages.len() {
        let branch = format!("feat-{index}");
        git(&main, &["branch", &branch, "main"]);
        queue.submit(&branch, "owner-a", 1).unwrap();
    }
    let path = queue_document(&main);
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for (index, age) in ages.iter().enumerate() {
        doc["records"][format!("feat-{index}")]["submittedAt"] = json!(now() as i64 - age);
    }
    mq_atomic_write(&path.to_string_lossy(), &doc).unwrap();
    (main, queue)
}

#[test]
fn a_queued_intent_without_a_driver_reports_the_missing_driver() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    assert!(
        !main
            .join(".git")
            .join("tofu-merge-queue.driver.lock")
            .exists(),
        "no driver ever ran on this repository"
    );

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .expect("the intent is durably submitted");

    // `queued` alone reads as success. The receipt has to say nothing will
    // merge it, which driver is missing, and what would process it.
    assert_eq!(receipt["recordState"], json!("queued"));
    assert_eq!(receipt["state"], json!("blocked"));
    assert_eq!(receipt["blocked"], json!(true));
    assert_eq!(receipt["blockedReason"]["kind"], json!("no-driver"));
    assert_eq!(receipt["driver"]["state"], json!("absent"));
    assert_eq!(receipt["driver"]["process"], json!("serve-landing-queue"));
    let command = field(&receipt["driver"], "command");
    assert!(command.contains("serve-landing-queue"), "{command}");
    assert!(command.contains(main.to_str().unwrap()), "{command}");
    let reason = &receipt["blockedReason"];
    assert_eq!(reason["process"], json!("serve-landing-queue"));
    assert!(field(reason, "detail").contains("no process holds"));
    assert_eq!(receipt["pendingCount"], json!(1));
    assert_eq!(receipt["strandedCount"], json!(1));

    // The durable intent is untouched: it still names its queued record so a
    // driver can settle it, and the document was not rewritten to blocked.
    let doc: Value = serde_json::from_slice(&fs::read(queue_document(&main)).unwrap()).unwrap();
    assert_eq!(doc["records"]["writer"]["state"], json!("queued"));
    assert_eq!(doc["records"]["writer"]["sourceTip"], receipt["sourceTip"]);
    // Reporting the verdict must not invent the driver it reports missing.
    assert!(!main
        .join(".git")
        .join("tofu-merge-queue.driver.lock")
        .exists());
}

#[test]
fn a_live_driver_keeps_a_queued_intent_reported_as_queued() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let queue = LandingQueue::open(&main, env()).unwrap();
    let _driver = queue
        .try_acquire_driver_lock()
        .expect("this test is the live driver");

    let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
        .expect("a driven queue accepts a checkpoint");

    assert_eq!(receipt["driver"]["state"], json!("live"));
    assert_eq!(receipt["state"], json!("queued"));
    assert_eq!(receipt["recordState"], json!("queued"));
    assert_eq!(receipt["blocked"], json!(false));
    assert_eq!(receipt["strandedCount"], json!(0));
    assert!(receipt.get("blockedReason").is_none());
}

#[test]
fn stranded_intents_are_enumerable_with_their_age() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (_main, queue) = stranded_queue(&root);

    let report = queue.status_report().expect("the queue reports itself");
    assert_eq!(report["driver"]["state"], json!("absent"));
    assert_eq!(report["pendingCount"], json!(4));
    assert_eq!(report["strandedCount"], json!(4));
    assert!(
        report["oldestAgeSeconds"].as_u64().unwrap() >= 7200,
        "{report}"
    );
    let records = report["records"].as_array().expect("records enumerate");
    assert_eq!(records.len(), 4);
    for (index, age) in [7200_u64, 5400, 3600, 1800].iter().enumerate() {
        let record = records
            .iter()
            .find(|record| record["branch"] == json!(format!("feat-{index}")))
            .unwrap_or_else(|| panic!("feat-{index} is enumerated in {report}"));
        assert_eq!(record["stranded"], json!(true));
        assert!(
            record["ageSeconds"].as_u64().unwrap() >= *age,
            "feat-{index} age: {record}"
        );
    }

    // A live driver turns the same four records into four intents that are
    // being reconciled, so the report cannot be a hardcoded warning.
    let _driver = queue.try_acquire_driver_lock().unwrap();
    let driven = queue.status_report().unwrap();
    assert_eq!(driven["driver"]["state"], json!("live"));
    assert_eq!(driven["strandedCount"], json!(0));
    assert_eq!(driven["pendingCount"], json!(4));
    assert!(
        driven["oldestAgeSeconds"].as_u64().unwrap() >= 7200,
        "age survives the driver verdict: {driven}"
    );
}

#[cfg(unix)]
#[test]
fn dispatch_executable_normal_output_parity() {
    let request = json!({"commandId": "cmd-1", "owner": "alice"});
    let echoed =
        LandingQueue::dispatch_executable(Path::new("cat"), &request).expect("dispatch cat");
    assert_eq!(echoed, Some(request.clone()));

    let failed =
        LandingQueue::dispatch_executable(Path::new("false"), &request).expect("dispatch false");
    assert_eq!(failed, None);

    let empty =
        LandingQueue::dispatch_executable(Path::new("true"), &request).expect("dispatch true");
    assert_eq!(empty, None);
}

#[cfg(unix)]
#[test]
fn dispatch_executable_handles_large_stdin_without_deadlock() {
    let request = json!({
        "commandId": "cmd-large",
        "blob": "z".repeat(300 * 1024),
    });
    let echoed =
        LandingQueue::dispatch_executable(Path::new("cat"), &request).expect("dispatch large cat");
    assert_eq!(echoed, Some(request));
}

#[cfg(unix)]
#[test]
fn dispatch_executable_returns_none_on_broken_pipe_exit_zero() {
    let request = json!({
        "commandId": "cmd-broken-pipe",
        "blob": "b".repeat(512 * 1024),
    });
    let res = LandingQueue::dispatch_executable(Path::new("true"), &request)
        .expect("dispatch true on large payload");
    assert_eq!(res, None);
}

/// A Worker branch has two names for one owner: its assignment id
/// (`asgn-*`, held by the Coordinator's `review_project_work`) and the
/// Worker conversation id (`worker-<sha256(assignment_id)[:16]>`, recorded
/// by `integration_checkpoint` as its own `conversation_id`). A checkpoint
/// written under the Worker conversation must be landable under the
/// assignment id and keep the same canonical owner fields; a different
/// owner must still be refused.
#[test]
fn a_worker_checkpoint_lands_under_its_assignment_identity() {
    let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
    let (main, writer) = repository(&root);
    let assignment_id = "asgn-711fda8d669e";
    let worker = format!(
        "worker-{}",
        &tofu_bytes_util::sha256_hex(assignment_id.as_bytes())[..16]
    );
    let owner_user = 7;
    let branch = LandingQueue::current_branch(&writer, &env())
        .unwrap()
        .strip_prefix("refs/heads/")
        .expect("checked-out branch")
        .to_owned();

    let checked = LandingQueue::checkpoint(&writer, &worker, owner_user, env())
        .expect("the worker checkpoint is queued");
    assert_eq!(checked["owner"], json!(worker));
    assert_eq!(checked["ownerUserId"], json!(owner_user));

    let queue = LandingQueue::open(&main, env()).unwrap();
    let submitted = queue
        .submit(&branch, assignment_id, owner_user)
        .expect("the assignment id names the same owner as the worker checkpoint");
    assert_eq!(
        submitted["owner"],
        json!(worker),
        "the canonical owner is the Worker conversation"
    );
    assert_eq!(submitted["ownerUserId"], json!(owner_user));

    let foreign = queue
        .submit(&branch, "asgn-someone-else", owner_user)
        .expect_err("a foreign owner must still be refused");
    assert!(foreign.to_string().contains("different owner"), "{foreign}");

    let receipt = queue
        .land_branch(&branch, assignment_id, owner_user)
        .expect("the Coordinator lands the Worker's checkpoint");
    assert_eq!(receipt["landed"], json!(true), "{receipt}");
    assert_eq!(fs::read_to_string(main.join("file")).unwrap(), "writer\n");
}

fn merge_queue_ref_path(main: &Path, key: &str, oid: &str) -> PathBuf {
    main.join(".git")
        .join("refs/tofu/merge-queue")
        .join(key)
        .join(oid)
}

#[test]
fn merge_queue_pin_reconcile_removes_zero_byte_and_orphan_pins_but_never_live_pins() {
    let root = TempDirGuard::new("tofu-merge-queue-pins-").unwrap();
    let (main, writer) = repository(&root);
    let branch = LandingQueue::current_branch(&writer, &env())
        .unwrap()
        .strip_prefix("refs/heads/")
        .expect("checked-out branch")
        .to_owned();
    let queue = LandingQueue::open(&main, env()).unwrap();
    let submitted = queue.submit(&branch, "owner-a", 1).unwrap();
    let source = submitted["sourceTip"].as_str().unwrap().to_owned();
    let live_key = mq_fingerprint("", &branch, "");
    let live_path = merge_queue_ref_path(&main, &live_key, &source);
    assert_eq!(fs::metadata(&live_path).unwrap().len(), 41);
    assert_eq!(
        fs::read_to_string(&live_path).unwrap(),
        format!("{source}\n")
    );

    // 0-byte interrupted-write residue inside the merge-queue namespace.
    let zero_key = "a".repeat(64);
    let zero_oid = "b".repeat(40);
    let zero_path = merge_queue_ref_path(&main, &zero_key, &zero_oid);
    fs::create_dir_all(zero_path.parent().unwrap()).unwrap();
    fs::write(&zero_path, b"").unwrap();

    // Non-zero pin whose branch/source no longer exists in the queue document.
    let orphan_key = "c".repeat(64);
    let head = git(&main, &["rev-parse", "HEAD"]);
    let orphan_ref = format!("refs/tofu/merge-queue/{orphan_key}/{head}");
    git(&main, &["update-ref", &orphan_ref, &head]);
    let orphan_path = merge_queue_ref_path(&main, &orphan_key, &head);
    assert_eq!(fs::metadata(&orphan_path).unwrap().len(), 41);

    // A pin with an active `.lock` sibling is in flight and must survive.
    let locked_oid = "d".repeat(40);
    let locked_path = merge_queue_ref_path(&main, &"e".repeat(64), &locked_oid);
    fs::create_dir_all(locked_path.parent().unwrap()).unwrap();
    fs::write(&locked_path, format!("{locked_oid}\n")).unwrap();
    let locked_lock = PathBuf::from(format!("{}.lock", locked_path.to_string_lossy()));
    fs::write(&locked_lock, b"").unwrap();

    #[cfg(unix)]
    let symlink_path = {
        let p = merge_queue_ref_path(&main, &"f".repeat(64), &"1".repeat(40));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&live_path, &p).unwrap();
        p
    };

    let common = PathBuf::from(git(
        &main,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let dry =
        crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, false);
    assert_eq!(dry.errors, 0, "{dry:?}");
    assert_eq!(dry.repaired, 0, "{dry:?}");
    assert!(dry.corrupt_refs.iter().any(|r| r.kind == "loose_ref"
        && r.ref_name == format!("refs/tofu/merge-queue/{zero_key}/{zero_oid}")
        && r.action == "would_remove"));
    assert!(dry
        .corrupt_refs
        .iter()
        .any(|r| r.kind == "merge_queue_orphan_pin"
            && r.ref_name == orphan_ref
            && r.action == "would_remove"));
    assert!(zero_path.exists(), "dry-run must not delete");
    assert!(orphan_path.exists(), "dry-run must not delete");
    assert!(live_path.exists());
    assert!(locked_path.exists());

    let applied =
        crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
    assert_eq!(applied.errors, 0, "{applied:?}");
    assert_eq!(applied.repaired, 2, "{applied:?}");
    assert!(
        !zero_path.exists(),
        "0-byte merge-queue ref must be removed"
    );
    assert!(!orphan_path.exists(), "orphan pin must be removed");
    assert!(live_path.exists(), "live documented pin must be preserved");
    assert_eq!(fs::metadata(&live_path).unwrap().len(), 41);
    assert_eq!(
        fs::read_to_string(&live_path).unwrap(),
        format!("{source}\n")
    );
    assert!(locked_path.exists(), "locked pin must be preserved");
    #[cfg(unix)]
    assert!(
        fs::symlink_metadata(&symlink_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink must never be followed or removed"
    );

    // Re-entrant: a second apply finds nothing and keeps every live pin.
    let again =
        crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
    assert_eq!(again.errors, 0, "{again:?}");
    assert_eq!(again.repaired, 0, "{again:?}");
    assert!(live_path.exists());
    assert!(locked_path.exists());

    // Releasing the in-flight lock lets the next apply reconcile that pin too.
    fs::remove_file(&locked_lock).unwrap();
    let after_lock =
        crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
    assert_eq!(after_lock.errors, 0, "{after_lock:?}");
    assert_eq!(after_lock.repaired, 1, "{after_lock:?}");
    assert!(!locked_path.exists());
    assert!(live_path.exists());
}

#[test]
fn merge_queue_pin_reconcile_fails_closed_on_corrupt_document_and_recovers() {
    let root = TempDirGuard::new("tofu-merge-queue-pins-corrupt-").unwrap();
    let (main, writer) = repository(&root);
    let branch = LandingQueue::current_branch(&writer, &env())
        .unwrap()
        .strip_prefix("refs/heads/")
        .expect("checked-out branch")
        .to_owned();
    let queue = LandingQueue::open(&main, env()).unwrap();
    let submitted = queue.submit(&branch, "owner-a", 1).unwrap();
    let source = submitted["sourceTip"].as_str().unwrap().to_owned();
    let live_key = mq_fingerprint("", &branch, "");
    let live_path = merge_queue_ref_path(&main, &live_key, &source);

    let zero_path = merge_queue_ref_path(&main, &"2".repeat(64), &"3".repeat(40));
    fs::create_dir_all(zero_path.parent().unwrap()).unwrap();
    fs::write(&zero_path, b"").unwrap();
    let orphan_key = "4".repeat(64);
    let orphan_oid = "5".repeat(40);
    let orphan_path = merge_queue_ref_path(&main, &orphan_key, &orphan_oid);
    fs::create_dir_all(orphan_path.parent().unwrap()).unwrap();
    fs::write(&orphan_path, format!("{orphan_oid}\n")).unwrap();

    let doc_path = queue_document(&main);
    let healthy_doc = fs::read(&doc_path).unwrap();
    fs::write(&doc_path, b"{not-json").unwrap();

    let common = PathBuf::from(git(
        &main,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let unprovable =
        crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
    assert_eq!(unprovable.errors, 0, "{unprovable:?}");
    // 0-byte corruption is removed unconditionally; non-zero pins are unprovable
    // while the document is unreadable, so nothing else is deleted.
    assert!(!zero_path.exists());
    assert_eq!(unprovable.repaired, 1, "{unprovable:?}");
    assert!(
        orphan_path.exists(),
        "fail-closed: orphan pin stays without a doc"
    );
    assert!(
        live_path.exists(),
        "fail-closed: live pin stays without a doc"
    );

    // Restoring the document makes the same pass converge on the orphan only.
    fs::write(&doc_path, &healthy_doc).unwrap();
    let recovered =
        crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
    assert_eq!(recovered.errors, 0, "{recovered:?}");
    assert_eq!(recovered.repaired, 1, "{recovered:?}");
    assert!(!orphan_path.exists());
    assert!(live_path.exists());
    assert_eq!(fs::metadata(&live_path).unwrap().len(), 41);
}
