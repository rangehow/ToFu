//! Unit tests for `coordination_runtime` (extracted from `coordination_runtime.rs`
//! to keep production runtime code bounded and readable).

#[cfg(test)]
mod list_conversations_tests {
    use super::super::*;

    fn catalog_row(id: &str, updated_at: u64, project: &str) -> Value {
        json!({
            "metadata": {
                "id": id,
                "title": format!("Title {id}"),
                "updated_at": updated_at,
                "rev": 7,
                "settings": {"projectPath": project},
            },
            "messages": [],
            "source": "sidecar",
        })
    }

    #[test]
    fn catalog_row_reads_identity_from_metadata() {
        let row = catalog_row("conv-1", 1234, "/tmp/project-a");
        let item = conversation_catalog_row(&row, None, None).unwrap();
        assert_eq!(item["id"], "conv-1");
        assert_eq!(item["title"], "Title conv-1");
        assert_eq!(item["project_path"], "/tmp/project-a");
        assert_eq!(item["updated_at"], 1234);
        assert_eq!(item["rev"], 7);
    }

    #[test]
    fn catalog_row_drops_unusable_or_filtered_rows() {
        let row = catalog_row("conv-1", 1234, "/tmp/project-a");
        assert!(conversation_catalog_row(&row, Some("/tmp/other"), None).is_none());
        assert!(conversation_catalog_row(&row, None, Some("worker-")).is_none());
        let anonymous = json!({"metadata": {"title": "no id"}});
        assert!(conversation_catalog_row(&anonymous, None, None).is_none());
        assert!(conversation_catalog_row(&Value::Null, None, None).is_none());
    }

    #[test]
    fn page_cursor_uses_the_last_scanned_row() {
        let rows = vec![
            catalog_row("conv-2", 2000, "/tmp/project-a"),
            catalog_row("conv-1", 1000, "/tmp/project-b"),
        ];
        assert_eq!(
            catalog_page_cursor(&rows),
            Some((1000, "conv-1".to_owned()))
        );
        assert_eq!(catalog_page_cursor(&[]), None);
        let unpositioned = vec![json!({"metadata": {"id": "conv-9"}})];
        assert_eq!(catalog_page_cursor(&unpositioned), None);
    }
}

/// The accept/land path must never report a no-op merge as a landing.
///
/// `review_project_work(action="accept", land=true)` reaches git only through
/// `land_targets` + `land_worker_branch`; these tests drive that exact code
/// against scratch repos whose shape mirrors production (a `worker/<assignment>`
/// branch created at the canonical HEAD by `git worktree add -d -b … HEAD`).
#[cfg(test)]
mod land_worker_branch_tests {
    use super::super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScratchRepo {
        path: PathBuf,
    }

    impl Drop for ScratchRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        git_output(dir, args)
            .unwrap_or_else(|err| panic!("git {args:?} in {} failed: {err}", dir.display()))
    }

    fn scratch_dir(label: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "tofu-land-honesty-{label}-{}-{seq}",
            std::process::id()
        ))
    }

    /// A canonical-looking checkout: one commit on `main`, deterministic identity.
    fn scratch_repo(label: &str) -> ScratchRepo {
        let path = scratch_dir(label);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        let repo = ScratchRepo { path };
        let dir = repo.path.as_path();
        git(dir, &["init", "--initial-branch=main"]);
        git(dir, &["config", "user.email", "land-tests@tofu.invalid"]);
        git(dir, &["config", "user.name", "ToFu Land Tests"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("README.md"), "base\n").unwrap();
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-m", "base"]);
        repo
    }

    fn head(dir: &Path) -> String {
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A Worker branch that never received a commit — the shape produced when a
    /// Worker's work stayed in the worktree and was never committed.
    #[test]
    fn worker_branch_at_base_is_reported_as_nothing_to_land() {
        let repo = scratch_repo("no-commits");
        let dir = repo.path.clone();
        let base = head(&dir);
        git(&dir, &["branch", "worker/asgn-no-commits", &base]);

        let outcome = land_worker_branch(
            &dir,
            "worker/asgn-no-commits",
            "asgn-no-commits",
            "asgn-no-commits",
            1,
        )
        .expect("a no-op land is not an error, it is a report");

        assert!(!outcome.landed, "a base-tip branch must never be a landing");
        assert_eq!(outcome.landed_sha, None);
        assert_eq!(outcome.branch_tip, base);
        assert_eq!(outcome.base, base);
        let reason = outcome.reason.expect("a no-op land must explain itself");
        assert!(reason.contains("nothing to land"), "reason: {reason}");
        assert!(
            outcome.note.contains("Landing skipped"),
            "note must not claim a merge: {}",
            outcome.note
        );
        assert_eq!(head(&dir), base, "HEAD must be untouched");
        assert_eq!(
            git(&dir, &["status", "--porcelain"]),
            "",
            "the no-op must not leave a merge state behind"
        );
    }

    /// One real commit on the Worker branch: merge, then verify the tip is an
    /// ancestor of HEAD before claiming `landed: true`.
    #[test]
    fn worker_branch_with_one_commit_lands_and_verifies() {
        let repo = scratch_repo("one-commit");
        let dir = repo.path.clone();
        let base = head(&dir);
        git(&dir, &["checkout", "-b", "worker/asgn-one-commit"]);
        std::fs::write(dir.join("work.txt"), "worker output\n").unwrap();
        git(&dir, &["add", "work.txt"]);
        git(&dir, &["commit", "-m", "worker commit"]);
        let tip = head(&dir);
        git(&dir, &["checkout", "main"]);
        assert_eq!(head(&dir), base, "the canonical checkout is back at base");
        assert_ne!(tip, base);

        let outcome = land_worker_branch(
            &dir,
            "worker/asgn-one-commit",
            "asgn-one-commit",
            "asgn-one-commit",
            1,
        )
        .expect("a real merge must land");

        assert!(outcome.landed);
        let landed_sha = outcome.landed_sha.clone().expect("landed_sha");
        assert_ne!(landed_sha, base, "landed_sha must not be the base commit");
        assert_eq!(landed_sha, head(&dir));
        assert_eq!(outcome.branch_tip, tip);
        assert_eq!(outcome.base, base);
        assert_eq!(outcome.reason, None);
        assert!(outcome.note.contains("Merged"), "note: {}", outcome.note);
        assert!(
            git_is_ancestor(&dir, &tip, "HEAD").expect("ancestor check runs"),
            "the verified landing must satisfy merge-base --is-ancestor"
        );
        assert_eq!(
            git(&dir, &["rev-parse", "HEAD^2"]),
            tip,
            "--no-ff must record the Worker tip as the merge's second parent"
        );
        assert!(dir.join("work.txt").exists(), "landed content is present");
    }

    /// A missing `branch` (or `project_path`) on the assignment record is an
    /// explicit refusal, not a silent "accepted, nothing happened".
    #[test]
    fn missing_branch_name_is_an_error() {
        let err = land_targets(&json!({"project_path": "/tmp/project"}))
            .expect_err("no branch must not resolve a land target");
        assert!(err.contains("`branch`"), "detail: {err}");

        let err = land_targets(&json!({"project_path": "/tmp/project", "branch": "   "}))
            .expect_err("a blank branch must not resolve a land target");
        assert!(err.contains("`branch`"), "detail: {err}");

        let err = land_targets(&json!({"branch": "worker/asgn-x"}))
            .expect_err("no project_path must not resolve a land target");
        assert!(err.contains("`project_path`"), "detail: {err}");

        let ok = land_targets(&json!({
            "project_path": "/tmp/project",
            "branch": "worker/asgn-x",
        }))
        .expect("a complete record lands");
        assert_eq!(ok.project_path, "/tmp/project");
        assert_eq!(ok.branch, "worker/asgn-x");
    }

    /// An unresolvable branch tip fails loudly instead of being skipped.
    #[test]
    fn missing_branch_tip_is_an_error_not_a_skip() {
        let repo = scratch_repo("missing-tip");
        let dir = repo.path.clone();
        let base = head(&dir);

        let fail = land_worker_branch(
            &dir,
            "worker/asgn-never-created",
            "asgn-never-created",
            "asgn-never-created",
            1,
        )
        .expect_err("an unknown branch must fail");

        assert_eq!(fail.error, "branch_tip_unavailable");
        assert!(
            fail.detail.contains("worker/asgn-never-created"),
            "detail: {}",
            fail.detail
        );
        assert_eq!(fail.base.as_deref(), Some(base.as_str()));
        assert_eq!(fail.branch_tip, None);
        assert_eq!(head(&dir), base);
    }

    /// Re-accepting already-landed work reports "nothing to land" instead of a
    /// second, empty merge.
    #[test]
    fn already_landed_branch_is_reported_not_merged_again() {
        let repo = scratch_repo("reaccept");
        let dir = repo.path.clone();
        git(&dir, &["checkout", "-b", "worker/asgn-reaccept"]);
        std::fs::write(dir.join("work.txt"), "worker output\n").unwrap();
        git(&dir, &["add", "work.txt"]);
        git(&dir, &["commit", "-m", "worker commit"]);
        git(&dir, &["checkout", "main"]);

        let first = land_worker_branch(
            &dir,
            "worker/asgn-reaccept",
            "asgn-reaccept",
            "asgn-reaccept",
            1,
        )
        .expect("first land succeeds");
        assert!(first.landed);
        let landed_head = head(&dir);

        let second = land_worker_branch(
            &dir,
            "worker/asgn-reaccept",
            "asgn-reaccept",
            "asgn-reaccept",
            1,
        )
        .expect("re-accept is a report, not an error");
        assert!(
            !second.landed,
            "already-contained work is not a new landing"
        );
        assert_eq!(second.landed_sha, None);
        let reason = second.reason.expect("re-accept explains itself");
        assert!(reason.contains("nothing to land"), "reason: {reason}");
        assert_eq!(head(&dir), landed_head, "no second merge commit is created");
    }

    /// Pre-fix behaviour, kept as an executable record: the bare merge the old
    /// accept path ran exits 0 on a base-tip branch and leaves HEAD untouched,
    /// which the old code then reported as `landed_sha == base`.
    #[test]
    fn legacy_bare_merge_reported_the_noop_as_success_but_head_never_moved() {
        let repo = scratch_repo("legacy-noop");
        let dir = repo.path.clone();
        let base = head(&dir);
        git(&dir, &["branch", "worker/asgn-legacy", &base]);

        // Exactly the pre-fix call: no pre-HEAD capture, no ancestor check.
        let merge_output = git(
            &dir,
            &[
                "merge",
                "--no-ff",
                "worker/asgn-legacy",
                "-m",
                "Merge worker assignment asgn-legacy (worker/asgn-legacy)",
            ],
        );
        assert!(
            merge_output.contains("Already up to date"),
            "unexpected merge output: {merge_output:?}"
        );
        assert_eq!(
            head(&dir),
            base,
            "the legacy merge reported success while HEAD stayed at base — \
             the false landing this fix refuses to report"
        );

        // The honest path refuses to call the same state a landing.
        let honest =
            land_worker_branch(&dir, "worker/asgn-legacy", "asgn-legacy", "asgn-legacy", 1)
                .expect("honest path reports instead of failing");
        assert!(!honest.landed);
        assert_ne!(honest.landed_sha, Some(base));
    }

    /// A path that is not a git work tree is refused before any merge is tried:
    /// `is_git_repo` is the tool's guard, and it must be false for anything git
    /// cannot resolve (for example a directory that does not exist).
    #[test]
    fn non_repo_path_is_not_landable() {
        let path = scratch_dir("not-a-repo");
        let _ = std::fs::remove_dir_all(&path);
        assert!(!path.exists());
        assert!(
            !is_git_repo(&path),
            "a missing path is not a git repo: {}",
            path.display()
        );
    }

    /// The Worker's `integration_checkpoint` records its own conversation as
    /// the landing-queue owner, while the Coordinator's accept+land path holds
    /// the assignment id. Resolving the authoritative assignment record's
    /// `worker_conversation_id` lands the same checkpoint without record
    /// surgery, keeps the owner fields stable, and still refuses a foreign
    /// owner and a foreign user id.
    #[test]
    fn a_checkpointed_worker_branch_lands_from_the_authoritative_assignment_record() {
        let repo = scratch_repo("checkpointed");
        let dir = repo.path.clone();
        let worktree = scratch_dir("checkpointed-wt");
        let _ = std::fs::remove_dir_all(&worktree);
        git(
            &dir,
            &[
                "worktree",
                "add",
                "-qb",
                "worker/asgn-checkpointed",
                worktree.to_str().unwrap(),
            ],
        );
        let worktree = worktree.canonicalize().unwrap();
        std::fs::write(worktree.join("work.txt"), "worker output\n").unwrap();
        git(&worktree, &["add", "work.txt"]);
        git(&worktree, &["commit", "-m", "worker commit"]);

        let assignment_id = "asgn-checkpointed";
        let worker_conv = tofu_contracts::worker_assignment::worker_conversation_id(assignment_id);
        let owner_user: i64 = 7;
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let checked = tofu_project::git_landing_engine::queue::LandingQueue::checkpoint(
            &worktree,
            &worker_conv,
            owner_user,
            env.clone(),
        )
        .expect("the worker checkpoint is queued");
        assert_eq!(checked["owner"], json!(worker_conv));
        assert_eq!(checked["ownerUserId"], json!(owner_user));

        let doc = json!({
            "assignment_id": assignment_id,
            "worker_conversation_id": worker_conv,
            "project_path": dir.to_string_lossy(),
            "branch": "worker/asgn-checkpointed",
        });
        let targets = land_targets(&doc).expect("the assignment names its branch");
        let owner = worker_landing_owner(&doc, assignment_id);
        assert_eq!(owner, worker_conv);
        assert_eq!(
            worker_landing_owner(&json!({}), assignment_id),
            worker_conv,
            "a record without the field falls back to the derived Worker conversation"
        );
        assert_eq!(
            worker_landing_owner(
                &json!({"worker_conversation_id": "worker-custom"}),
                "asgn-x"
            ),
            "worker-custom"
        );

        let queue = tofu_project::git_landing_engine::queue::LandingQueue::open(&dir, env)
            .expect("the queue document was bootstrapped by the checkpoint");
        let submitted = queue
            .submit(&targets.branch, &owner, owner_user)
            .expect("the land owner matches the checkpointed owner");
        assert_eq!(submitted["owner"], json!(worker_conv));
        assert_eq!(submitted["ownerUserId"], json!(owner_user));
        let foreign_owner = queue
            .submit(&targets.branch, "worker-foreign", owner_user)
            .expect_err("a foreign owner must still be refused");
        assert!(
            foreign_owner.to_string().contains("different owner"),
            "{foreign_owner}"
        );
        let foreign_user = queue
            .submit(&targets.branch, &owner, owner_user + 1)
            .expect_err("a foreign user id must still be refused");
        assert!(
            foreign_user.to_string().contains("different owner"),
            "{foreign_user}"
        );

        let outcome = land_worker_branch(&dir, &targets.branch, assignment_id, &owner, owner_user)
            .expect("the Coordinator lands the Worker's checkpoint");
        assert!(outcome.landed, "landing must publish the checkpoint");
        assert_eq!(
            std::fs::read_to_string(dir.join("work.txt")).unwrap(),
            "worker output\n"
        );
        let _ = std::fs::remove_dir_all(&worktree);
    }

    #[test]
    fn cleanup_settled_worker_worktree_removes_only_clean_merged_managed_worktrees() {
        let repo = scratch_repo("cleanup-settled");
        let dir = repo.path.clone();
        let wt_root = dir.join("data/worktrees");
        std::fs::create_dir_all(&wt_root).unwrap();

        // 1. Clean merged (no extra commits) -> cleaned and branch deleted.
        let clean_ws = wt_root.join("asgn-clean-merged");
        git(
            &dir,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-clean-merged",
                clean_ws.to_str().unwrap(),
                "HEAD",
            ],
        );
        let outcome = land_worker_branch(
            &dir,
            "worker/asgn-clean-merged",
            "asgn-clean-merged",
            "asgn-clean-merged",
            1,
        )
        .expect("already-merged is Ok");
        assert!(!outcome.landed);
        assert!(outcome.already_merged);
        let cleaned = cleanup_settled_worker_worktree_if_merged(
            &dir,
            &clean_ws,
            Some("worker/asgn-clean-merged"),
            true,
        );
        assert_eq!(cleaned["cleaned"], json!(true), "{cleaned}");
        assert_eq!(cleaned["branch_deleted"], json!(true), "{cleaned}");
        assert!(!clean_ws.exists());

        // 2. Dirty merged -> retained.
        let dirty_ws = wt_root.join("asgn-dirty-merged");
        git(
            &dir,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-dirty-merged",
                dirty_ws.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(dirty_ws.join("wip.txt"), "keep\n").unwrap();
        let dirty_res = cleanup_settled_worker_worktree_if_merged(
            &dir,
            &dirty_ws,
            Some("worker/asgn-dirty-merged"),
            true,
        );
        assert_eq!(dirty_res["cleaned"], json!(false), "{dirty_res}");
        assert_eq!(dirty_res["reason"], json!("dirty_worktree_retained"));
        assert!(dirty_ws.join("wip.txt").is_file());

        // 3. Clean unmerged -> retained.
        let unmerged_ws = wt_root.join("asgn-unmerged");
        git(
            &dir,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-unmerged",
                unmerged_ws.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(unmerged_ws.join("new.txt"), "commit me\n").unwrap();
        git(&unmerged_ws, &["add", "new.txt"]);
        git(&unmerged_ws, &["commit", "-m", "unmerged"]);
        let unmerged_res = cleanup_settled_worker_worktree_if_merged(
            &dir,
            &unmerged_ws,
            Some("worker/asgn-unmerged"),
            true,
        );
        assert_eq!(unmerged_res["cleaned"], json!(false), "{unmerged_res}");
        assert_eq!(unmerged_res["reason"], json!("unmerged_commits_retained"));
        assert!(unmerged_ws.is_dir());
    }
}

#[cfg(test)]
mod dispatch_pairing_tests {
    /// `tofu-conversation-sync` (front host) and `tofu-contracts` (engine +
    /// `tofu-db` admission) both name the executor dispatch mode; they must stay
    /// one wire value, because a Turn that states any other mode is refused by
    /// `turn.create_pair` and every delegated Worker birth dies with it.
    #[test]
    fn every_crate_names_the_same_executor_dispatch_mode() {
        assert_eq!(
            tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
            tofu_conversation_sync::dispatch_contract::CONVERSATION_EXECUTOR_DISPATCH_MODE,
        );
        assert_eq!(
            tofu_contracts::conversation_dispatch::resolved_dispatch_mode("", true),
            tofu_conversation_sync::dispatch_contract::CONVERSATION_EXECUTOR_DISPATCH_MODE,
        );
    }

    #[test]
    fn canonical_nonhuman_origin_classifies_every_internal_wake() {
        use super::super::canonical_nonhuman_origin;

        assert_eq!(
            canonical_nonhuman_origin(
                "[Worker Settlement Notice · assignment_id=asgn-1 · status=completed]\nTitle: Fix",
                "peer_msg"
            ),
            serde_json::json!({"blockId": "origin", "initiator": "brain"})
        );
        assert_eq!(
            canonical_nonhuman_origin(
                "[Watchdog Notice · severity=warning]\nSubject: Stalled",
                "peer_msg"
            ),
            serde_json::json!({"blockId": "origin", "initiator": "peer"})
        );
        assert_eq!(
            canonical_nonhuman_origin(
                "[Watchdog Stalled-Lead Resume]\nReason: Stalled",
                "peer_msg"
            ),
            serde_json::json!({"blockId": "origin", "initiator": "proactive"})
        );
        assert_eq!(
            canonical_nonhuman_origin(
                "[Conversation Watch Event: completed]\nDetails: {}",
                "peer_msg"
            ),
            serde_json::json!({"blockId": "origin", "initiator": "peer"})
        );
        assert_eq!(
            canonical_nonhuman_origin(
                "Scheduled Watchdog review: 12 open fault signal(s) detected.",
                "peer_msg"
            ),
            serde_json::json!({"blockId": "origin", "initiator": "proactive"})
        );
        assert_eq!(
            canonical_nonhuman_origin("Continue the request.", "peer_msg"),
            serde_json::json!({"blockId": "origin", "initiator": "brain"})
        );
        assert_eq!(
            canonical_nonhuman_origin("Keep advancing.", "autopilot"),
            serde_json::json!({"blockId": "origin", "initiator": "autopilot"})
        );
    }
}

#[cfg(test)]
mod supply_and_liveness_tests {
    use std::io::{BufRead, BufReader, PipeWriter, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use serde_json::{json, Value};
    use tofu_contracts::storage_protocol::{read_frame, write_frame, Message, Response};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_resource_fabric::supply::{
        ResourceStrategy, SupplyHealthLedger, SupplyTier, SupplyUnit, WorkClass,
    };
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    use super::super::super::storage_tools::StorageToolContext;
    use super::super::super::tool_role_policy::SessionRole;
    use super::super::{
        binding_key, enqueue_live_turn, enqueue_or_steer_live_turn, find_assignment,
        infer_worker_work_class, merge_enqueued_assignment_doc, normalize_project_path,
        now_unix_ms, reconcile_orphaned_delegated_workers, record_delegated_worker_restart_handoff,
        record_get, record_put, release_dependent_assignments, router_home_path,
        select_native_supply_models, settle_delegated_worker_attempt, tool_cancel_project_work,
        tool_dispatch_project_assignment, tool_get_conversation, tool_request_user_decision,
        tool_send_project_message, worker_assignment_key, worker_restart_handoff_command_id,
        worker_wake_command_id, CoordinationContext, COORDINATION_BINDING_NAMESPACE,
        MAX_RECEIPT_COMMAND_ID_BYTES, WORKER_ASSIGNMENT_NAMESPACE,
    };

    const TENANT_ID: u64 = 1;
    const OWNER_ID: u64 = 1;
    const SECRET: &[u8] = b"supply-liveness-test-secret-0123456789";

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tofu-w10-sl-{label}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct IsolatedDb {
        _root: ScratchDir,
        lease: Option<PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
    }

    impl IsolatedDb {
        fn start(label: &str) -> Self {
            let root = ScratchDir::new(label);
            let db_dir = root.0.join("db");
            drop(Engine::initialize(&db_dir).expect("init db"));
            let cfg = DaemonConfig::new(&db_dir, OWNER_ID, Some(TENANT_ID), &mut SECRET.to_vec())
                .expect("daemon config");
            let (reader, lease) = std::io::pipe().expect("lease pipe");
            let (ready, mut writer) = std::io::pipe().expect("ready pipe");
            let worker = thread::spawn(move || {
                let _ = serve_supervised(cfg, reader, &mut writer);
            });
            let mut line = String::new();
            BufReader::new(ready)
                .read_line(&mut line)
                .expect("readiness");
            let info: Value = serde_json::from_str(&line).expect("readiness json");
            Self {
                _root: root,
                lease: Some(lease),
                worker: Some(worker),
                port: info["port"].as_u64().expect("port") as u16,
            }
        }
    }

    impl Drop for IsolatedDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    type FaultPredicate = Arc<dyn Fn(&str, &Value) -> bool + Send + Sync>;

    struct FaultProxy {
        port: u16,
        stop: Arc<AtomicBool>,
        fail_op: Arc<Mutex<Option<String>>>,
        fail_pred: Arc<Mutex<Option<FaultPredicate>>>,
        recorded: Arc<Mutex<Vec<(String, Option<String>)>>>,
        recorded_payloads: Arc<Mutex<Vec<(String, Value)>>>,
        accept_thread: Option<JoinHandle<()>>,
    }

    impl FaultProxy {
        fn start(backend_port: u16) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
            let port = listener.local_addr().expect("proxy addr").port();
            let stop = Arc::new(AtomicBool::new(false));
            let fail_op: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let fail_pred: Arc<Mutex<Option<FaultPredicate>>> = Arc::new(Mutex::new(None));
            let recorded: Arc<Mutex<Vec<(String, Option<String>)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let recorded_payloads: Arc<Mutex<Vec<(String, Value)>>> =
                Arc::new(Mutex::new(Vec::new()));

            let stop_bg = Arc::clone(&stop);
            let fail_bg = Arc::clone(&fail_op);
            let pred_bg = Arc::clone(&fail_pred);
            let rec_bg = Arc::clone(&recorded);
            let rec_pay_bg = Arc::clone(&recorded_payloads);
            let accept_thread = thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let Ok((mut downstream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let fail_conn = Arc::clone(&fail_bg);
                    let pred_conn = Arc::clone(&pred_bg);
                    let rec_conn = Arc::clone(&rec_bg);
                    let rec_pay_conn = Arc::clone(&rec_pay_bg);
                    thread::spawn(move || {
                        let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", backend_port))
                        else {
                            return;
                        };
                        let _ = downstream.set_nodelay(true);
                        let _ = upstream.set_nodelay(true);
                        while let Ok(msg) = read_frame(&mut downstream) {
                            if let Message::Request(ref req) = msg {
                                let payload_val = serde_json::from_slice::<Value>(&req.payload)
                                    .unwrap_or(Value::Null);
                                rec_conn
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push((req.operation.clone(), req.command_id.clone()));
                                rec_pay_conn
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push((req.operation.clone(), payload_val.clone()));
                                let should_fail = fail_conn
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .as_deref()
                                    == Some(req.operation.as_str())
                                    || pred_conn
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .as_ref()
                                        .is_some_and(|f| f(&req.operation, &payload_val));
                                if should_fail {
                                    let err_resp = Message::Response(Response {
                                        correlation_id: req.correlation_id,
                                        schema_id: req.schema_id,
                                        payload: Vec::new(),
                                        status: 500,
                                        error_code: Some("injected_fault".into()),
                                        error_message: Some("injected test fault".into()),
                                        retryable: false,
                                    });
                                    if write_frame(&mut downstream, &err_resp).is_err()
                                        || downstream.flush().is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                            }
                            if write_frame(&mut upstream, &msg).is_err()
                                || upstream.flush().is_err()
                            {
                                break;
                            }
                            loop {
                                let Ok(resp) = read_frame(&mut upstream) else {
                                    return;
                                };
                                let done =
                                    !matches!(&resp, Message::ResponseChunk(c) if !c.final_chunk);
                                if write_frame(&mut downstream, &resp).is_err()
                                    || downstream.flush().is_err()
                                {
                                    return;
                                }
                                if done {
                                    break;
                                }
                            }
                        }
                    });
                }
            });

            Self {
                port,
                stop,
                fail_op,
                fail_pred,
                recorded,
                recorded_payloads,
                accept_thread: Some(accept_thread),
            }
        }

        fn client(&self) -> StorageV2Client {
            let client = StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .expect("proxy client");
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }

        fn set_fail_op(&self, op: Option<&str>) {
            *self.fail_op.lock().unwrap_or_else(|p| p.into_inner()) = op.map(str::to_owned);
        }

        fn set_fail_pred(&self, pred: Option<FaultPredicate>) {
            *self.fail_pred.lock().unwrap_or_else(|p| p.into_inner()) = pred;
        }

        fn take_recorded(&self) -> Vec<(String, Option<String>)> {
            std::mem::take(&mut *self.recorded.lock().unwrap_or_else(|p| p.into_inner()))
        }

        fn take_recorded_payloads(&self) -> Vec<(String, Value)> {
            std::mem::take(
                &mut *self
                    .recorded_payloads
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            )
        }
    }

    impl Drop for FaultProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).expect("mkdir repo");
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.test"],
            &["config", "user.name", "Test"],
        ] {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "{:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::fs::write(dir.join("README.md"), "# repo\n").expect("write readme");
        let add = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["add", "README.md"])
            .output()
            .expect("add");
        assert!(add.status.success());
        let commit = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["commit", "-m", "init"])
            .output()
            .expect("commit");
        assert!(commit.status.success());
    }

    fn create_conv(client: &StorageV2Client, conv_id: &str, project_path: &str, role: &str) {
        let ts = now_unix_ms();
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": OWNER_ID,
                    "title": conv_id,
                    "created_at": ts,
                    "updated_at": ts,
                    "settings": {
                        "model": "test-model",
                        "projectPath": project_path,
                        "sessionRole": role,
                    },
                })
                .as_object(),
                Some(&format!("create-conv:{conv_id}")),
                None,
            )
            .expect("create conversation");
    }

    fn seed_assignment(client: &StorageV2Client, key: &str, doc: Value) {
        record_put(
            client,
            OWNER_ID,
            WORKER_ASSIGNMENT_NAMESPACE,
            key,
            doc,
            None,
            &format!("seed:{key}"),
        )
        .expect("seed assignment");
    }

    /// A logical `record.put` retry whose snapshot payload was recomputed
    /// (timestamps/fields changed) must get a distinct receipt instead of
    /// colliding with the previous request on the same command id.
    #[test]
    fn record_put_reuses_logical_id_only_for_identical_payload() {
        let db = IsolatedDb::start("record-put-content-addressed");
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("storage client");
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let key = format!("{OWNER_ID}:asgn-cmd-1");
        let logical = "worker-settle:asgn-cmd-1:att-1:completed";
        let first = json!({
            "owner": OWNER_ID,
            "assignment_id": "asgn-cmd-1",
            "status": "running",
            "updated_at_ms": 1,
        });
        let r1 = record_put(
            &client,
            OWNER_ID,
            WORKER_ASSIGNMENT_NAMESPACE,
            &key,
            first.clone(),
            None,
            logical,
        )
        .expect("first put");
        assert_eq!(r1["version"], json!(1));

        // An identical replay under the same logical id returns the committed receipt.
        let replay = record_put(
            &client,
            OWNER_ID,
            WORKER_ASSIGNMENT_NAMESPACE,
            &key,
            first,
            None,
            logical,
        )
        .expect("identical replay");
        assert_eq!(replay["version"], json!(1));

        // A retried logical operation with a recomputed payload must not be
        // rejected as `command_id was reused for a different request`.
        let second = json!({
            "owner": OWNER_ID,
            "assignment_id": "asgn-cmd-1",
            "status": "completed",
            "updated_at_ms": 2,
        });
        let r2 = record_put(
            &client,
            OWNER_ID,
            WORKER_ASSIGNMENT_NAMESPACE,
            &key,
            second,
            Some(1),
            logical,
        )
        .expect("recomputed payload must use a distinct receipt");
        assert_eq!(r2["version"], json!(2));
    }

    #[test]
    fn cancel_project_work_surfaces_assignment_record_put_failure() {
        let db = IsolatedDb::start("cancel-record-put-fail");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("cancel-record-put-fail-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-cancel-fail"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-cancel-fail",
                "parent_conversation_id": "coord-cancel-fail",
                "worker_conversation_id": "worker-cancel-fail",
                "project_path": proj_str,
                "workspace": "",
                "title": "Cancel persistence",
                "status": "pending",
            }),
        );
        proxy.set_fail_pred(Some(Arc::new(|op, payload| {
            op == "record.put"
                && payload.get("namespace") == Some(&json!(WORKER_ASSIGNMENT_NAMESPACE))
                && payload.pointer("/value/status") == Some(&json!("cancelled"))
        })));
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-cancel-fail",
            task_id: "task-cancel-fail",
            turn_id: "turn-cancel-fail",
            call_id: "call-cancel-fail",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let run = tool_cancel_project_work(
            &cc,
            &json!({
                "assignment_id": "asgn-cancel-fail",
                "cause": "superseded",
                "reason": "record persistence failure test",
            }),
        );
        let crate::engine::types::ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished tool output");
        };
        assert!(is_error, "record.put failure must surface: {output}");
        assert!(
            output.contains("assignment asgn-cancel-fail record update failed"),
            "unexpected output: {output}"
        );
        assert!(
            output.contains("injected test fault"),
            "unexpected output: {output}"
        );
    }

    #[test]
    fn record_delegated_worker_restart_handoff_surfaces_record_put_failure() {
        let db = IsolatedDb::start("handoff-record-put-fail");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-handoff-fail"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-handoff-fail",
                "status": "running",
                "attempt_id": "att-1",
                "task_id": "conversation-attempt:att-1",
            }),
        );
        proxy.set_fail_op(Some("record.put"));
        let err = record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": "asgn-handoff-fail"}),
            "att-1",
            "att-2",
        )
        .expect_err("failing record.put must surface an error");
        assert!(
            err.contains("delegated worker restart handoff persistence failed"),
            "unexpected error: {err}"
        );
        assert!(
            err.contains("injected test fault"),
            "unexpected error: {err}"
        );
        proxy.set_fail_op(None);
        let (_, doc, _) = find_assignment(&client, OWNER_ID, "asgn-handoff-fail")
            .unwrap()
            .unwrap();
        assert_eq!(doc["attempt_id"], json!("att-1"));
    }

    fn make_unit(
        id: &str,
        tier: SupplyTier,
        runtime: Option<&str>,
        model_id: Option<&str>,
    ) -> SupplyUnit {
        SupplyUnit {
            id: id.into(),
            label: id.into(),
            provider: id.into(),
            tier,
            runtime: runtime.map(str::to_owned),
            model_id: model_id.map(str::to_owned),
            family: None,
            local_only: tier == SupplyTier::LocalHosted,
            enabled: true,
            resets_at_ms: None,
            expires_at_ms: None,
            used_percent: None,
            unit_cost_usd_per_mtok: None,
        }
    }

    #[test]
    fn native_supply_selection_ignores_local_cli_and_provider_level_units() {
        let ledger = SupplyHealthLedger::default();
        let non_native_only = vec![
            // Even if mis-tagged as LocalHosted + tofu_native, missing model_id must never yield "antigravity".
            make_unit(
                "provider:local_cli:antigravity",
                SupplyTier::LocalHosted,
                Some("tofu_native"),
                None,
            ),
            make_unit(
                "provider:local_cli:antigravity",
                SupplyTier::Subscription,
                Some("local_cli"),
                None,
            ),
            make_unit(
                "free_api:local_cli:opencode:minimax-free",
                SupplyTier::Free,
                Some("local_cli"),
                Some("minimax-free"),
            ),
            make_unit(
                "provider:openai",
                SupplyTier::PaidByo,
                Some("tofu_native"),
                None,
            ),
            make_unit(
                "opencode:opencode/minimax-free",
                SupplyTier::Free,
                Some("opencode_acp"),
                Some("opencode/minimax-free"),
            ),
            make_unit(
                "free_api:openrouter:untagged-runtime",
                SupplyTier::Free,
                None,
                Some("untagged-runtime"),
            ),
            make_unit(
                "free_api:openrouter:auto",
                SupplyTier::Free,
                Some("tofu_native"),
                Some("auto"),
            ),
        ];
        assert_eq!(
            select_native_supply_models(
                &non_native_only,
                WorkClass::BulkFree,
                ResourceStrategy::FreeFirst,
                None,
                &ledger,
                None,
                1_000,
            ),
            (None, Vec::new())
        );

        let mut with_native = non_native_only;
        with_native.push(make_unit(
            "free_api:openrouter:qwen/qwen3:free",
            SupplyTier::Free,
            Some("tofu_native"),
            Some("qwen/qwen3:free"),
        ));
        let (primary, fallbacks) = select_native_supply_models(
            &with_native,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            None,
            1_000,
        );
        assert_eq!(primary.as_deref(), Some("qwen/qwen3:free"));
        assert!(fallbacks.is_empty());
    }

    #[test]
    fn merge_enqueued_assignment_doc_recovers_premature_orphan_kill_and_preserves_real_terminal() {
        let mut killed = json!({
            "status": "failed",
            "error_detail": "orphaned_no_live_worker",
            "attempt_id": "",
            "turn_id": "",
            "task_id": "",
            "settled_attempt_id": "initial",
            "parent_notified_status": "failed",
            "parent_notified_attempt_id": "initial",
            "completed_at": "2026-12-17T00:00:00Z",
        });
        merge_enqueued_assignment_doc(
            &mut killed,
            "turn-1",
            "att-1",
            "conversation-attempt:att-1",
            "2026-12-17T00:00:01Z",
            1234,
        );
        assert_eq!(killed["status"], json!("running"));
        assert_eq!(killed["attempt_id"], json!("att-1"));
        assert_eq!(killed["turn_id"], json!("turn-1"));
        assert_eq!(killed["task_id"], json!("conversation-attempt:att-1"));
        assert!(killed.get("error_detail").is_none());
        assert!(killed.get("settled_attempt_id").is_none());
        assert!(killed.get("parent_notified_status").is_none());
        assert!(killed.get("completed_at").is_none());

        let mut real_done = json!({
            "status": "completed",
            "attempt_id": "att-1",
            "turn_id": "",
            "task_id": "",
            "settled_attempt_id": "att-1",
        });
        merge_enqueued_assignment_doc(
            &mut real_done,
            "turn-1",
            "att-other",
            "conversation-attempt:att-other",
            "2026-12-17T00:00:02Z",
            2345,
        );
        assert_eq!(real_done["status"], json!("completed"));
        assert_eq!(real_done["attempt_id"], json!("att-1"));
        assert_eq!(real_done["turn_id"], json!("turn-1"));
    }

    #[test]
    fn reconcile_skips_mid_launch_pending_unbound_pending_attempt_and_queue_list_error() {
        let db = IsolatedDb::start("skip-guards");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("skip-guards-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-skip", &proj_str, "project_coordinator_l1");
        let now = now_unix_ms();

        // 1. Fresh `pending` assignment with non-empty `worker_conversation_id` and empty `attempt_id`.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-mid-fresh"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-mid-fresh",
                "parent_conversation_id": "coord-skip",
                "worker_conversation_id": "worker-mid-fresh",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "pending",
                "attempt_id": "",
                "task_id": "",
                "created_at_ms": now,
                "updated_at_ms": now,
            }),
        );

        // 2. `pending` assignment with empty `attempt_id` and omitted timestamps (fail-closed).
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-mid-notime"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-mid-notime",
                "parent_conversation_id": "coord-skip",
                "worker_conversation_id": "worker-mid-notime",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "pending",
                "attempt_id": "",
                "task_id": "",
            }),
        );

        // 3. Accepted unbound `pending` attempt (`dispatch_worker: false` -> `taskId == ""`).
        let created = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "worker-unbound",
                    "user_id": OWNER_ID,
                    "command_id": "create-unbound-worker",
                    "lane_id": "main",
                    "output_actor": "assistant",
                    "kind": "reply",
                    "input_actor": "virtual_user",
                    "input_kind": "input",
                    "dispatch_worker": false,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "require_new_conversation": true,
                    "require_lane_idle": false,
                    "reject_if_human_queued": false,
                    "input_projection": {"role": "user", "content": "hi", "timestamp": now},
                    "conversation_defaults": {"allowCreate": true, "title": "unbound", "createdAt": now, "settings": {"model": "test-model"}},
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("create-unbound-worker"),
                None,
            )
            .expect("create unbound pending attempt");
        let unbound_att = created["attempt"]["attemptId"]
            .as_str()
            .expect("unbound attemptId")
            .to_owned();
        assert_eq!(created["attempt"]["status"], json!("pending"));
        assert_eq!(created["attempt"]["taskId"], json!(""));
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-unbound"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-unbound",
                "parent_conversation_id": "coord-skip",
                "worker_conversation_id": "worker-unbound",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "running",
                "attempt_id": unbound_att,
                "task_id": "",
            }),
        );

        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            0,
            "mid-launch pending rows and unbound pending attempt must be skipped"
        );
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-mid-fresh")
                .unwrap()
                .unwrap()
                .1["status"],
            json!("pending")
        );
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-mid-notime")
                .unwrap()
                .unwrap()
                .1["status"],
            json!("pending")
        );
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-unbound")
                .unwrap()
                .unwrap()
                .1["status"],
            json!("running")
        );

        // 4. Dead running assignment skipped when `queue.list` returns Err (fail-closed), then settled once recovered.
        create_conv(&client, "worker-qfail", &proj_str, "task_worker_l2");
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-qfail"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-qfail",
                "parent_conversation_id": "coord-skip",
                "worker_conversation_id": "worker-qfail",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "running",
                "attempt_id": "att-missing-qfail",
                "task_id": "conversation-attempt:att-missing-qfail",
            }),
        );
        proxy.set_fail_op(Some("queue.list"));
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            0,
            "queue.list failure must fail closed and skip killing assignment"
        );
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-qfail")
                .unwrap()
                .unwrap()
                .1["status"],
            json!("running")
        );

        proxy.set_fail_op(None);
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        let settled = find_assignment(&client, OWNER_ID, "asgn-qfail")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(settled["status"], json!("failed"));
        assert_eq!(settled["error_detail"], json!("orphaned_no_live_worker"));

        // 5. Stale `pending` assignment past `WORKER_LEASE_MS` with dead parent is reaped.
        let stale_ts = now.saturating_sub(crate::engine::serve::WORKER_LEASE_MS + 10_000);
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-mid-stale"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-mid-stale",
                "parent_conversation_id": "coord-skip",
                "parent_task_id": "task-dead-parent",
                "worker_conversation_id": "worker-mid-stale",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "pending",
                "attempt_id": "",
                "task_id": "",
                "created_at_ms": stale_ts,
                "updated_at_ms": stale_ts,
            }),
        );
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-mid-stale")
                .unwrap()
                .unwrap()
                .1["status"],
            json!("failed")
        );
    }

    #[test]
    fn settle_defers_parent_notified_status_until_wake_succeeds_and_sweep_retries_same_cmd() {
        let db = IsolatedDb::start("wake-retry");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("wake-retry-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-wake", &proj_str, "project_coordinator_l1");

        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-wake-1"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-wake-1",
                "parent_conversation_id": "coord-wake",
                "worker_conversation_id": "worker-wake-1",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Wake test",
                "status": "running",
                "attempt_id": "att-w1",
            }),
        );
        // Coordinator-cancelled row without `settled_attempt_id` must NOT be woken by sweep.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-cancelled-by-coord"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-cancelled-by-coord",
                "parent_conversation_id": "coord-wake",
                "worker_conversation_id": "worker-cancelled-by-coord",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "cancelled",
                "attempt_id": "att-c1",
            }),
        );

        let expected_cmd = worker_wake_command_id("asgn-wake-1", "att-w1", "completed");
        let scope = json!({
            "assignmentId": "asgn-wake-1",
            "parentConversationId": "coord-wake",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Wake test",
        });

        proxy.take_recorded();
        proxy.set_fail_op(Some("turn.create_pair"));
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-wake-1",
            Some("att-w1"),
            &scope,
            "completed",
            "done",
            None,
            &data_root.0,
            None,
        );
        let first_cmds: Vec<Option<String>> = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "turn.create_pair")
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(first_cmds, vec![Some(expected_cmd.clone())]);

        let after_fail = find_assignment(&client, OWNER_ID, "asgn-wake-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(after_fail["status"], json!("completed"));
        assert_eq!(after_fail["settled_attempt_id"], json!("att-w1"));
        assert!(
            after_fail.get("parent_notified_status").is_none(),
            "parent_notified_status must stay unset when wake fails: {after_fail}"
        );

        // Once storage recovers, sweep retries with the exact same deterministic wake_cmd.
        proxy.set_fail_op(None);
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        let retry_cmds: Vec<Option<String>> = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "turn.create_pair")
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(retry_cmds, vec![Some(expected_cmd)]);

        let after_ok = find_assignment(&client, OWNER_ID, "asgn-wake-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(after_ok["parent_notified_status"], json!("completed"));
        assert_eq!(after_ok["parent_notified_attempt_id"], json!("att-w1"));

        // Cancelled row without `settled_attempt_id` stayed untouched, and next sweep is a no-op.
        let cancelled = find_assignment(&client, OWNER_ID, "asgn-cancelled-by-coord")
            .unwrap()
            .unwrap()
            .1;
        assert!(cancelled.get("parent_notified_status").is_none());
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            0
        );
    }

    #[test]
    fn busy_lane_wake_steers_and_queues_without_a_refused_create_pair() {
        let db = IsolatedDb::start("busy-lane-wake");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("busy-lane-wake-data");
        let proj_str = normalize_project_path(&data_root.0.join("repo").to_string_lossy());
        create_conv(
            &client,
            "coord-busy-wake",
            &proj_str,
            "project_coordinator_l1",
        );

        // One live attempt occupies the conversation's main lane.
        let seeded = enqueue_live_turn(
            &client,
            OWNER_ID,
            "coord-busy-wake",
            "initial active turn",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "seed-busy-wake",
        )
        .expect("seed live turn");
        let active_attempt = seeded["attempt"]["attemptId"]
            .as_str()
            .expect("seeded attempt id")
            .to_owned();

        // A busy-lane steer wake must steer the live attempt directly: issuing
        // `turn.create_pair` first deterministically refuses `turn_in_progress`.
        proxy.take_recorded();
        let steered = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-busy-wake",
            "wake while busy",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "peer_msg",
            "wake-busy-steer-1",
        )
        .expect("steer wake");
        assert_eq!(steered["delivery"], json!("steered"), "{steered}");
        assert_eq!(steered["attempt_id"], json!(active_attempt), "{steered}");
        let ops = proxy.take_recorded();
        assert!(
            !ops.iter().any(|(op, _)| op == "turn.create_pair"),
            "busy lane steer must not issue a refused turn.create_pair: {ops:?}"
        );
        assert!(
            ops.iter().any(|(op, cmd)| op == "turn.steer.commit"
                && cmd.as_deref() == Some("wake-busy-steer-1:steer")),
            "expected the busy-lane steer command: {ops:?}"
        );

        // A non-steer wake on the same busy lane goes straight to the queue.
        proxy.take_recorded();
        let queued = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-busy-wake",
            "queued while busy",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            false,
            "peer_msg",
            "wake-busy-queue-1",
        )
        .expect("queue wake");
        assert_eq!(queued["delivery"], json!("queued"), "{queued}");
        let ops = proxy.take_recorded();
        assert!(
            !ops.iter().any(|(op, _)| op == "turn.create_pair"),
            "busy lane queue fallback must not issue a refused turn.create_pair: {ops:?}"
        );
        assert!(
            ops.iter().any(|(op, _)| op == "queue.enqueue"),
            "expected durable queue admission: {ops:?}"
        );

        // Replaying the exact command that created the live attempt stays a
        // create_pair replay, never a duplicate steer of the same notice.
        proxy.take_recorded();
        let replayed = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-busy-wake",
            "initial active turn",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "peer_msg",
            "seed-busy-wake",
        )
        .expect("replay wake");
        assert_eq!(replayed["delivery"], json!("turn"), "{replayed}");
        assert_eq!(
            replayed["raw"]["idempotentReplay"],
            json!(true),
            "{replayed}"
        );
        let ops = proxy.take_recorded();
        assert!(
            !ops.iter().any(|(op, _)| op == "turn.steer.commit"),
            "command replay must not duplicate the notice as a steer: {ops:?}"
        );
    }

    #[test]
    fn settled_command_replay_stays_idempotent_when_another_attempt_is_live() {
        let db = IsolatedDb::start("settled-command-replay");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("settled-command-replay-data");
        let proj_str = normalize_project_path(&data_root.0.join("repo").to_string_lossy());
        create_conv(
            &client,
            "coord-settled-replay",
            &proj_str,
            "project_coordinator_l1",
        );

        // Command W creates and settles attempt A.
        let (old_turn, old_attempt, _task) = complete_worker_turn(
            &client,
            "coord-settled-replay",
            "old prompt",
            "old reply",
            "old-w",
        );
        // Another command B keeps a live attempt on the same main lane.
        let active_b = enqueue_live_turn(
            &client,
            OWNER_ID,
            "coord-settled-replay",
            "active b",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "active-b",
        )
        .expect("active b");
        let active_b_attempt = active_b["attempt"]["attemptId"]
            .as_str()
            .expect("active b attempt id")
            .to_owned();
        assert_ne!(active_b_attempt, old_attempt);

        // Retrying W must replay its committed Attempt A idempotently, never
        // steer the live B attempt or enqueue a duplicate notice.
        proxy.take_recorded();
        let replayed = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-settled-replay",
            "old prompt",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "peer_msg",
            "enqueue:old-w",
        )
        .expect("replay settled command");
        assert_eq!(replayed["delivery"], json!("turn"), "{replayed}");
        assert_eq!(
            replayed["raw"]["idempotentReplay"],
            json!(true),
            "{replayed}"
        );
        assert_eq!(
            replayed["attempt"]["attemptId"],
            json!(old_attempt),
            "{replayed}"
        );
        assert_eq!(replayed["turn"]["turnId"], json!(old_turn), "{replayed}");
        let ops = proxy.take_recorded();
        assert!(
            ops.iter().any(
                |(op, cmd)| op == "turn.create_pair" && cmd.as_deref() == Some("enqueue:old-w")
            ),
            "settled command replay must reach turn.create_pair: {ops:?}"
        );
        assert!(
            !ops.iter()
                .any(|(op, _)| op == "turn.steer.commit" || op == "queue.enqueue"),
            "settled command replay must not steer or queue: {ops:?}"
        );

        // The same replay on the non-steer path must not enqueue either.
        proxy.take_recorded();
        let replayed_queue = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-settled-replay",
            "old prompt",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            false,
            "peer_msg",
            "enqueue:old-w",
        )
        .expect("replay settled command queue path");
        assert_eq!(
            replayed_queue["delivery"],
            json!("turn"),
            "{replayed_queue}"
        );
        assert_eq!(
            replayed_queue["raw"]["idempotentReplay"],
            json!(true),
            "{replayed_queue}"
        );
        let ops = proxy.take_recorded();
        assert!(
            !ops.iter()
                .any(|(op, _)| op == "turn.steer.commit" || op == "queue.enqueue"),
            "settled command replay must not steer or queue: {ops:?}"
        );
    }

    #[test]
    fn branch_lane_active_attempt_does_not_redirect_main_lane_wake() {
        let db = IsolatedDb::start("branch-lane-wake");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("branch-lane-wake-data");
        let proj_str = normalize_project_path(&data_root.0.join("repo").to_string_lossy());
        create_conv(
            &client,
            "coord-branch-lane",
            &proj_str,
            "project_coordinator_l1",
        );

        // A branch composer creates a live attempt on a non-main lane.
        let branch = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "coord-branch-lane",
                    "user_id": OWNER_ID,
                    "command_id": "branch-live-1",
                    "lane_id": "branch-review",
                    "input_actor": "virtual_user",
                    "output_actor": "assistant",
                    "kind": "reply",
                    "input_projection": {"role": "user", "content": "branch work"},
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "require_lane_idle": true,
                    "reject_if_human_queued": false,
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("branch-live-1"),
                None,
            )
            .expect("branch lane turn");
        let branch_attempt = branch["attempt"]["attemptId"]
            .as_str()
            .expect("branch attempt id")
            .to_owned();

        // The main lane is idle: its wake must create a main-lane Turn instead
        // of steering the branch-lane attempt.
        proxy.take_recorded();
        let wake = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-branch-lane",
            "main wake",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "peer_msg",
            "main-wake-review",
        )
        .expect("main lane wake");
        assert_eq!(wake["delivery"], json!("turn"), "{wake}");
        let main_attempt = wake["attempt"]["attemptId"]
            .as_str()
            .expect("main attempt id")
            .to_owned();
        assert_ne!(main_attempt, branch_attempt, "{wake}");
        let ops = proxy.take_recorded();
        assert!(
            ops.iter()
                .any(|(op, cmd)| op == "turn.create_pair"
                    && cmd.as_deref() == Some("main-wake-review")),
            "main-lane wake must reach turn.create_pair: {ops:?}"
        );
        assert!(
            !ops.iter().any(|(op, _)| op == "turn.steer.commit"),
            "main-lane wake must not steer a branch-lane attempt: {ops:?}"
        );
        let main_turns = client
            .query(
                "turn.list",
                json!({
                    "conversation_id": "coord-branch-lane",
                    "user_id": OWNER_ID,
                    "lane_id": "main",
                    "include_projection": false,
                })
                .as_object(),
                None,
                None,
            )
            .expect("main turns");
        assert!(
            main_turns
                .as_array()
                .expect("turn array")
                .iter()
                .any(|turn| turn["currentAttemptId"] == json!(main_attempt)),
            "{main_turns}"
        );
    }

    #[test]
    fn failed_lane_probe_falls_back_to_the_create_pair_path() {
        let db = IsolatedDb::start("probe-fallback");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("probe-fallback-data");
        let proj_str = normalize_project_path(&data_root.0.join("repo").to_string_lossy());
        create_conv(
            &client,
            "coord-probe-fallback",
            &proj_str,
            "project_coordinator_l1",
        );
        enqueue_live_turn(
            &client,
            OWNER_ID,
            "coord-probe-fallback",
            "seed active",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "seed-probe-fallback",
        )
        .expect("seed active main lane");

        // Without an authoritative lane read, the shortcut must not fire: the
        // original create_pair path runs, then the failed re-probe queues.
        proxy.set_fail_op(Some("turn.get"));
        proxy.take_recorded();
        let outcome = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-probe-fallback",
            "wake without lane proof",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "peer_msg",
            "wake-probe-fallback",
        )
        .expect("probe failure fallback");
        proxy.set_fail_op(None);
        assert_eq!(outcome["delivery"], json!("queued"), "{outcome}");
        let ops = proxy.take_recorded();
        assert!(
            ops.iter().any(|(op, cmd)| op == "turn.create_pair"
                && cmd.as_deref() == Some("wake-probe-fallback")),
            "unproven lane identity must fall back to turn.create_pair: {ops:?}"
        );
        assert!(
            !ops.iter().any(|(op, _)| op == "turn.steer.commit"),
            "unproven lane identity must not steer: {ops:?}"
        );
        assert!(
            ops.iter().any(|(op, _)| op == "queue.enqueue"),
            "busy lane fallback must preserve the message in the queue: {ops:?}"
        );
    }

    #[test]
    fn failed_steer_race_retries_create_pair_once_before_queueing() {
        let db = IsolatedDb::start("steer-race-fallback");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("steer-race-fallback-data");
        let proj_str = normalize_project_path(&data_root.0.join("repo").to_string_lossy());
        create_conv(
            &client,
            "coord-steer-race",
            &proj_str,
            "project_coordinator_l1",
        );
        enqueue_live_turn(
            &client,
            OWNER_ID,
            "coord-steer-race",
            "seed active",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "seed-steer-race",
        )
        .expect("seed active main lane");

        let failed_once = Arc::new(AtomicBool::new(false));
        let failed_probe = Arc::clone(&failed_once);
        proxy.set_fail_pred(Some(Arc::new(move |op, _| {
            op == "turn.steer.commit" && !failed_probe.swap(true, Ordering::SeqCst)
        })));
        proxy.take_recorded();
        let outcome = enqueue_or_steer_live_turn(
            &client,
            OWNER_ID,
            "coord-steer-race",
            "wake during steer race",
            "virtual_user",
            serde_json::Map::new(),
            None,
            None,
            false,
            true,
            "peer_msg",
            "wake-steer-race",
        )
        .expect("steer race fallback");
        proxy.set_fail_pred(None);
        assert_eq!(outcome["delivery"], json!("queued"), "{outcome}");
        let ops = proxy.take_recorded();
        assert!(
            ops.iter().any(|(op, _)| op == "turn.steer.commit"),
            "steer was attempted first: {ops:?}"
        );
        assert!(
            ops.iter().any(|(op, cmd)| op == "turn.create_pair"
                && cmd.as_deref() == Some("wake-steer-race:retry")),
            "steer race must retry create_pair once: {ops:?}"
        );
        assert!(
            ops.iter().any(|(op, _)| op == "queue.enqueue"),
            "still-busy retry must preserve the message in the queue: {ops:?}"
        );
    }

    #[test]
    fn reconcile_converges_waiting_deps_missing_prereq_crashed_launching_and_legacy_key() {
        let db = IsolatedDb::start("dag-sweep");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("dag-sweep-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-dag", &proj_str, "project_coordinator_l1");
        let now = now_unix_ms();
        let stale_ts = now.saturating_sub(crate::engine::serve::WORKER_LEASE_MS + 10_000);

        // Completed & already-notified prerequisite.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-prereq-done"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-prereq-done",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-prereq-done",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "completed",
                "settled_attempt_id": "att-done",
                "parent_notified_status": "completed",
                "parent_notified_attempt_id": "att-done",
            }),
        );

        // Stranded `waiting_dependencies` whose prerequisite is already completed.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-dep-ready"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-dep-ready",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-dep-ready",
                "project_path": proj_str,
                "status": "waiting_dependencies",
                "dependencies": ["asgn-prereq-done"],
                "waiting_on": ["asgn-prereq-done"],
                "pending_launch": {
                    "objective": "Run ready dependent",
                    "title": "Ready dep",
                    "read_only": true,
                    "use_worktree": false,
                    "worker_model": "test-model",
                },
            }),
        );

        // Stranded `waiting_dependencies` with missing prerequisite + transitive dependent.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-dep-missing"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-dep-missing",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-dep-missing",
                "project_path": proj_str,
                "status": "waiting_dependencies",
                "dependencies": ["asgn-never-existed"],
                "waiting_on": ["asgn-never-existed"],
            }),
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-dep-transitive"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-dep-transitive",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-dep-transitive",
                "project_path": proj_str,
                "status": "waiting_dependencies",
                "dependencies": ["asgn-dep-missing"],
                "waiting_on": ["asgn-dep-missing"],
            }),
        );

        // Stale crashed `launching` with intact `pending_launch` and no live worker/conversation.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-crashed-launch"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-crashed-launch",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-crashed-launch",
                "project_path": proj_str,
                "status": "launching",
                "dependencies": ["asgn-prereq-done"],
                "updated_at_ms": stale_ts,
                "pending_launch": {
                    "objective": "Recover crashed launch",
                    "title": "Recovered launch",
                    "read_only": true,
                    "use_worktree": false,
                    "worker_model": "test-model",
                },
            }),
        );

        // Fresh `launching` within `WORKER_LEASE_MS` must NOT be stolen.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-fresh-launch"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-fresh-launch",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-fresh-launch",
                "project_path": proj_str,
                "status": "launching",
                "dependencies": ["asgn-prereq-done"],
                "updated_at_ms": now,
                "pending_launch": {
                    "objective": "In-flight launch",
                    "title": "Fresh launch",
                    "read_only": true,
                    "use_worktree": false,
                    "worker_model": "test-model",
                },
            }),
        );

        // Legacy unprefixed `asgn-*` key.
        create_conv(&client, "worker-legacy-dead", &proj_str, "task_worker_l2");
        seed_assignment(
            &client,
            "asgn-legacy-dead",
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-legacy-dead",
                "parent_conversation_id": "coord-dag",
                "worker_conversation_id": "worker-legacy-dead",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "running",
                "attempt_id": "att-legacy-missing",
                "task_id": "conversation-attempt:att-legacy-missing",
            }),
        );

        let count = reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None);
        assert_eq!(
            count, 5,
            "expected ready+missing+transitive+crashed_launch+legacy"
        );

        let ready = find_assignment(&client, OWNER_ID, "asgn-dep-ready")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(ready["status"], json!("running"), "{ready}");
        assert!(ready.get("pending_launch").is_none());

        let missing = find_assignment(&client, OWNER_ID, "asgn-dep-missing")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(missing["status"], json!("blocked"), "{missing}");
        assert_eq!(missing["blocked_by"], json!("asgn-never-existed"));

        let trans = find_assignment(&client, OWNER_ID, "asgn-dep-transitive")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(trans["status"], json!("blocked"), "{trans}");
        assert_eq!(trans["blocked_by"], json!("asgn-dep-missing"));

        let crashed = find_assignment(&client, OWNER_ID, "asgn-crashed-launch")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(crashed["status"], json!("running"), "{crashed}");
        assert!(crashed.get("pending_launch").is_none());

        let fresh = find_assignment(&client, OWNER_ID, "asgn-fresh-launch")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(fresh["status"], json!("launching"), "{fresh}");

        let legacy = find_assignment(&client, OWNER_ID, "asgn-legacy-dead")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(legacy["status"], json!("failed"), "{legacy}");
        assert_eq!(legacy["error_detail"], json!("orphaned_no_live_worker"));

        // Verify `release_dependent_assignments` performs a single snapshot scan across multi-hop BFS.
        for (aid, dep) in [
            ("asgn-bfs-1", "asgn-bfs-root"),
            ("asgn-bfs-2", "asgn-bfs-1"),
            ("asgn-bfs-3", "asgn-bfs-2"),
        ] {
            seed_assignment(
                &client,
                &worker_assignment_key(OWNER_ID, aid),
                json!({
                    "owner": OWNER_ID,
                    "assignment_id": aid,
                    "parent_conversation_id": "coord-dag",
                    "worker_conversation_id": format!("worker-{aid}"),
                    "project_path": proj_str,
                    "status": "waiting_dependencies",
                    "dependencies": [dep],
                    "waiting_on": [dep],
                }),
            );
        }
        proxy.take_recorded();
        let (_, blocked) = release_dependent_assignments(
            &client,
            OWNER_ID,
            "coord-dag",
            "asgn-bfs-root",
            "failed",
            &data_root.0,
        );
        assert_eq!(blocked.len(), 3);
        let list_calls = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.list")
            .count();
        assert_eq!(
            list_calls, 2,
            "expected exactly 1 prefixed + 1 legacy record.list call across 3-hop BFS, got {list_calls}"
        );
    }

    fn create_conv_with_settings(client: &StorageV2Client, conv_id: &str, settings: Value) {
        let ts = now_unix_ms();
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": OWNER_ID,
                    "title": conv_id,
                    "created_at": ts,
                    "updated_at": ts,
                    "settings": settings,
                })
                .as_object(),
                Some(&format!("create-conv-settings:{conv_id}")),
                None,
            )
            .expect("create conversation with settings");
    }

    fn bind_lead(client: &StorageV2Client, project_path: &str, conv_id: &str) -> u64 {
        let rec = record_put(
            client,
            OWNER_ID,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(OWNER_ID, project_path),
            json!({
                "owner": OWNER_ID,
                "user_id": OWNER_ID,
                "projectPath": project_path,
                "conversationId": conv_id,
                "lifecycleState": "active",
                "availability": "available",
            }),
            None,
            &format!("bind-lead:{conv_id}"),
        )
        .expect("bind lead");
        rec["version"].as_u64().expect("binding version")
    }

    fn latest_attempt_config(client: &StorageV2Client, conv_id: &str) -> Value {
        let turns = client
            .query(
                "turn.list",
                json!({"conversation_id": conv_id, "user_id": OWNER_ID, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .expect("turn.list");
        let reply = turns
            .as_array()
            .expect("turns array")
            .iter()
            .rev()
            .find(|t| t["kind"] == json!("reply"))
            .expect("reply turn");
        let att_id = reply["currentAttemptId"].as_str().expect("attempt id");
        let att = client
            .query(
                "turn.attempt.get",
                json!({
                    "user_id": OWNER_ID,
                    "attempt_id": att_id,
                    "include_execution_config": true,
                })
                .as_object(),
                None,
                None,
            )
            .expect("turn.attempt.get");
        att["config"].clone()
    }

    #[test]
    fn wake_execution_config_preserves_routing_pins_across_all_wake_sites() {
        let db = IsolatedDb::start("wake-pins");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("wake-pins-data");
        let proj_a = data_root.0.join("repo-a");
        let proj_b = data_root.0.join("repo-b");
        let proj_empty = data_root.0.join("repo-empty");
        init_repo(&proj_a);
        init_repo(&proj_b);
        init_repo(&proj_empty);
        let proj_a_str = normalize_project_path(&proj_a.to_string_lossy());
        let proj_b_str = normalize_project_path(&proj_b.to_string_lossy());
        let proj_empty_str = normalize_project_path(&proj_empty.to_string_lossy());
        let router_home = router_home_path(&data_root.0, OWNER_ID);
        std::fs::create_dir_all(&router_home).expect("mkdir router home");

        let model_ref = json!({
            "provider_id": "prov-pinned",
            "offering_id": "off-pinned",
            "model_id": "pinned-model",
        });
        let external_runtime = json!({
            "runtime": "antigravity",
            "subscription": "team",
        });
        let make_pinned_settings = |proj: &str, role: &str| {
            json!({
                "model": "pinned-model",
                "fallbackModel": "fallback-model",
                "preferredProviderId": "prov-pinned",
                "modelRef": model_ref,
                "offeringId": "off-pinned",
                "externalRuntime": external_runtime,
                "projectPath": proj,
                "sessionRole": role,
            })
        };

        create_conv_with_settings(
            &client,
            "lead-a",
            make_pinned_settings(&proj_a_str, "project_coordinator_l1"),
        );
        create_conv_with_settings(
            &client,
            "lead-b",
            make_pinned_settings(&proj_b_str, "project_coordinator_l1"),
        );
        create_conv_with_settings(
            &client,
            "global-router",
            make_pinned_settings(&router_home, "global_router_l0"),
        );
        create_conv_with_settings(
            &client,
            "lead-empty",
            json!({
                "model": "plain-model",
                "fallbackModel": "   ",
                "preferredProviderId": null,
                "modelRef": {},
                "offeringId": "",
                "externalRuntime": null,
                "projectPath": proj_empty_str,
                "sessionRole": "project_coordinator_l1",
            }),
        );
        let rev_a = bind_lead(&client, &proj_a_str, "lead-a");
        let rev_b = bind_lead(&client, &proj_b_str, "lead-b");
        let rev_router = bind_lead(&client, &router_home, "global-router");

        let assert_pins = |label: &str, cfg: &Value, expected_role: &str, expected_rev: u64| {
            assert_eq!(cfg["model"], json!("pinned-model"), "{label}: {cfg}");
            assert_eq!(
                cfg["fallbackModel"],
                json!("fallback-model"),
                "{label}: {cfg}"
            );
            assert_eq!(
                cfg["preferredProviderId"],
                json!("prov-pinned"),
                "{label}: {cfg}"
            );
            assert_eq!(cfg["modelRef"], model_ref, "{label}: {cfg}");
            assert_eq!(cfg["offeringId"], json!("off-pinned"), "{label}: {cfg}");
            assert_eq!(cfg["externalRuntime"], external_runtime, "{label}: {cfg}");
            assert_eq!(cfg["sessionRole"], json!(expected_role), "{label}: {cfg}");
            assert_eq!(
                cfg["coordinatorBindingRevision"],
                json!(expected_rev),
                "{label}: {cfg}"
            );
        };

        // 1. Parent wake via `settle_delegated_worker_attempt`.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-pin-1"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-pin-1",
                "parent_conversation_id": "lead-a",
                "worker_conversation_id": "worker-pin-1",
                "project_path": proj_a_str,
                "workspace": proj_a_str,
                "title": "Pin test",
                "status": "running",
                "attempt_id": "att-pin-1",
            }),
        );
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-pin-1",
            Some("att-pin-1"),
            &json!({
                "assignmentId": "asgn-pin-1",
                "parentConversationId": "lead-a",
                "projectPath": proj_a_str,
                "workspace": proj_a_str,
                "title": "Pin test",
            }),
            "completed",
            "ok",
            None,
            &data_root.0,
            None,
        );
        let parent_wake_cfg = latest_attempt_config(&client, "lead-a");
        assert_pins(
            "parent_wake",
            &parent_wake_cfg,
            "project_coordinator_l1",
            rev_a,
        );
        assert_eq!(
            parent_wake_cfg[tofu_contracts::router_report_notice::ATTEMPT_DESTINATION],
            json!({
                "owner": OWNER_ID,
                "projectPath": router_home,
                "coordinatorId": "global-router",
                "bindingRevision": rev_router,
            }),
            "Worker-Settlement wake must carry the resolved Router relay destination"
        );

        // 2. Cross-lead wake via `tool_send_project_message`.
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "lead-a",
            task_id: "task-lead-a",
            turn_id: "turn-lead-a",
            call_id: "call-send-b",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj_a,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_a_str),
            channel_outbox_wake: None,
        };
        let run = tool_send_project_message(
            &cc,
            &json!({
                "target_project_path": proj_b_str,
                "content": "hello lead B",
            }),
        );
        assert!(
            matches!(
                run,
                crate::engine::types::ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "send_project_message failed: {run:?}"
        );
        let cross_lead_cfg = latest_attempt_config(&client, "lead-b");
        assert_pins(
            "cross_lead_wake",
            &cross_lead_cfg,
            "project_coordinator_l1",
            rev_b,
        );
        assert_eq!(
            cross_lead_cfg[tofu_contracts::router_report_notice::ATTEMPT_DESTINATION],
            json!({
                "owner": OWNER_ID,
                "projectPath": router_home,
                "coordinatorId": "global-router",
                "bindingRevision": rev_router,
            }),
            "cross-lead wake must carry the resolved Router relay destination"
        );

        // 3. Relay-question Global Router wake via `tool_request_user_decision`.
        let st_ctx_q = StorageToolContext {
            call_id: "call-ask-router",
            ..st_ctx
        };
        let cc_q = CoordinationContext {
            storage: &st_ctx_q,
            role: SessionRole::AttendedCoordinator,
            ..cc
        };
        let run_q = tool_request_user_decision(
            &cc_q,
            &json!({
                "question": "Approve deployment?",
                "options": ["Yes", "No"],
            }),
        );
        assert!(
            matches!(
                run_q,
                crate::engine::types::ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "request_user_decision failed: {run_q:?}"
        );
        let relay_question_cfg = latest_attempt_config(&client, "global-router");
        assert_pins(
            "relay_question_wake",
            &relay_question_cfg,
            "global_router_l0",
            rev_router,
        );
        assert!(
            relay_question_cfg
                .get(tofu_contracts::router_report_notice::ATTEMPT_DESTINATION)
                .is_none(),
            "the Global Router never relays to itself: {relay_question_cfg}"
        );

        // 4. Empty/null routing pins are omitted cleanly.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-pin-empty"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-pin-empty",
                "parent_conversation_id": "lead-empty",
                "worker_conversation_id": "worker-pin-empty",
                "project_path": proj_empty_str,
                "workspace": proj_empty_str,
                "title": "Empty pins",
                "status": "running",
                "attempt_id": "att-pin-empty",
            }),
        );
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-pin-empty",
            Some("att-pin-empty"),
            &json!({
                "assignmentId": "asgn-pin-empty",
                "parentConversationId": "lead-empty",
                "projectPath": proj_empty_str,
                "workspace": proj_empty_str,
                "title": "Empty pins",
            }),
            "completed",
            "ok",
            None,
            &data_root.0,
            None,
        );
        let empty_cfg = latest_attempt_config(&client, "lead-empty");
        let empty_obj = empty_cfg.as_object().expect("config object");
        for omitted in [
            "fallbackModel",
            "preferredProviderId",
            "modelRef",
            "offeringId",
            "externalRuntime",
        ] {
            assert!(
                !empty_obj.contains_key(omitted),
                "expected empty/null `{omitted}` to be omitted: {empty_cfg}"
            );
        }
    }

    #[test]
    fn worker_settlement_wake_report_creates_router_notice_job() {
        let db = IsolatedDb::start("wake-report-router-notice");
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                db.port,
                SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .expect("storage client"),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let data_root = ScratchDir::new("wake-report-data");
        let proj = data_root.0.join("repo-wake-report");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        let router_home = router_home_path(&data_root.0, OWNER_ID);
        std::fs::create_dir_all(&router_home).expect("mkdir router home");
        create_conv_with_settings(
            &client,
            "lead-wake-report",
            json!({"model": "test-model", "projectPath": proj_str, "sessionRole": "project_coordinator_l1"}),
        );
        create_conv_with_settings(
            &client,
            "global-router-wake",
            json!({
                "model": "test-model", "projectPath": router_home,
                "sessionRole": "global_router_l0", "_globalRouter": true,
            }),
        );
        let rev_lead = bind_lead(&client, &proj_str, "lead-wake-report");
        let rev_router = bind_lead(&client, &router_home, "global-router-wake");
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-wake-report"),
            json!({
                "owner": OWNER_ID, "assignment_id": "asgn-wake-report",
                "parent_conversation_id": "lead-wake-report",
                "worker_conversation_id": "worker-wake-report",
                "project_path": proj_str, "workspace": proj_str,
                "title": "Wake report", "status": "running", "attempt_id": "att-wake-report",
            }),
        );
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-wake-report",
            Some("att-wake-report"),
            &json!({
                "assignmentId": "asgn-wake-report",
                "parentConversationId": "lead-wake-report",
                "projectPath": proj_str, "workspace": proj_str, "title": "Wake report",
            }),
            "completed",
            "ok",
            None,
            &data_root.0,
            None,
        );
        let turns = client
            .query(
                "turn.list",
                json!({"conversation_id": "lead-wake-report", "user_id": OWNER_ID, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .expect("turn.list");
        let reply = turns
            .as_array()
            .expect("turns array")
            .iter()
            .rev()
            .find(|t| t["kind"] == json!("reply"))
            .expect("wake reply turn");
        let wake_turn_id = reply["turnId"].as_str().expect("wake turnId").to_owned();
        let wake_attempt = reply["currentAttemptId"]
            .as_str()
            .expect("wake attempt")
            .to_owned();
        let attempt = client
            .query(
                "turn.attempt.get",
                json!({"user_id": OWNER_ID, "attempt_id": wake_attempt, "include_execution_config": true})
                    .as_object(),
                None,
                None,
            )
            .expect("turn.attempt.get");
        assert_eq!(
            attempt["config"][tofu_contracts::router_report_notice::ATTEMPT_DESTINATION],
            json!({
                "owner": OWNER_ID, "projectPath": router_home,
                "coordinatorId": "global-router-wake", "bindingRevision": rev_router,
            }),
            "Worker-Settlement wake config must stamp the Router destination"
        );
        let claim = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": OWNER_ID, "task_kinds": ["conversation-attempt"],
                    "worker_id": "wake-report-worker", "lease_ms": 300_000,
                    "now_ms": now_unix_ms(),
                })
                .as_object(),
                Some("claim-wake-report"),
                None,
            )
            .expect("claim wake attempt");
        assert_eq!(claim["payload"]["conversationId"], "lead-wake-report");
        let task_id = claim["taskId"].as_str().expect("taskId").to_owned();
        let fence = claim["fencingToken"].as_u64().expect("fencing token");
        client
            .command(
                "turn.attempt.start",
                json!({
                    "user_id": OWNER_ID, "attempt_id": wake_attempt, "task_id": task_id,
                    "worker_claim": {"worker_id": "wake-report-worker", "fencing_token": fence},
                })
                .as_object(),
                Some("start-wake-report"),
                None,
            )
            .expect("start wake attempt");
        let scope = tofu_contracts::coordinator_report::ReportScope {
            owner: OWNER_ID,
            project_path: proj_str.clone(),
            coordinator_id: "lead-wake-report".to_owned(),
            binding_revision: rev_lead,
        };
        let publication = json!({
            "scope": scope,
            "request": {
                "kind": "progress", "title": "Worker settled",
                "message": "Wake-turn report relayed", "idempotency_key": "wake-report-relay",
            },
            "turn_id": wake_turn_id, "attempt_id": wake_attempt, "task_id": task_id,
            "worker_claim": {"worker_id": "wake-report-worker", "fencing_token": fence},
        });
        let receipt = client
            .command(
                tofu_contracts::coordinator_report::PUBLISH_OPERATION,
                publication.as_object(),
                Some("publish-wake-report"),
                None,
            )
            .expect("publish report from Worker-Settlement wake turn");
        let report_turn_id = receipt["turnId"].as_str().expect("report turnId");
        let router_scope = tofu_contracts::coordinator_report::ReportScope {
            owner: OWNER_ID,
            project_path: router_home,
            coordinator_id: "global-router-wake".to_owned(),
            binding_revision: rev_router,
        };
        let expected = tofu_contracts::router_report_notice::Reservation::from_destination(
            &scope,
            report_turn_id,
            router_scope,
        )
        .expect("valid reservation")
        .task_id(|input| super::super::sha256_hex(input.as_bytes()));
        let notice = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": OWNER_ID,
                    "task_kinds": [tofu_contracts::router_report_notice::JOB_KIND],
                    "worker_id": "wake-report-router-worker", "lease_ms": 300_000,
                    "now_ms": now_unix_ms(),
                })
                .as_object(),
                Some("claim-wake-report-notice"),
                None,
            )
            .expect("claim router notice job");
        assert_eq!(notice["taskId"], expected, "{notice}");
        assert_eq!(
            notice["taskKind"],
            tofu_contracts::router_report_notice::JOB_KIND,
            "{notice}"
        );
    }

    fn complete_worker_turn(
        client: &StorageV2Client,
        conv_id: &str,
        prompt: &str,
        reply_content: &str,
        tag: &str,
    ) -> (String, String, String) {
        let mut cfg = serde_json::Map::new();
        cfg.insert("model".into(), json!("test-model"));
        let created = enqueue_live_turn(
            client,
            OWNER_ID,
            conv_id,
            prompt,
            "virtual_user",
            cfg,
            None,
            None,
            false,
            false,
            &format!("enqueue:{tag}"),
        )
        .expect("enqueue worker turn");
        let turn_id = created["turn"]["turnId"]
            .as_str()
            .expect("turnId")
            .to_owned();
        let attempt_id = created["attempt"]["attemptId"]
            .as_str()
            .expect("attemptId")
            .to_owned();
        let base_rev = created["turn"]["projectionRevision"].as_u64().unwrap_or(0);
        let now_ms = now_unix_ms();
        let claim = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": OWNER_ID,
                    "task_kinds": ["conversation-attempt"],
                    "worker_id": format!("worker-{tag}"),
                    "lease_ms": 300_000,
                    "now_ms": now_ms,
                })
                .as_object(),
                Some(&format!("claim:{tag}")),
                None,
            )
            .expect("claim worker job");
        let task_id = claim["taskId"].as_str().expect("taskId").to_owned();
        let fence = claim["fencingToken"].as_u64().expect("fencingToken");
        client
            .command(
                "turn.attempt.start",
                json!({
                    "user_id": OWNER_ID,
                    "attempt_id": attempt_id,
                    "task_id": task_id,
                    "worker_claim": {"worker_id": format!("worker-{tag}"), "fencing_token": fence},
                })
                .as_object(),
                Some(&format!("start:{tag}")),
                None,
            )
            .expect("start attempt");
        let turn_meta = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": conv_id,
                    "user_id": OWNER_ID,
                    "turn_id": turn_id,
                    "include_projection": false,
                })
                .as_object(),
                None,
                None,
            )
            .expect("read started turn revision");
        let base_rev = turn_meta["projectionRevision"].as_u64().unwrap_or(base_rev);
        let settled = client
            .command(
                "turn.event.record",
                json!({
                    "attempt_id": attempt_id,
                    "task_id": task_id,
                    "user_id": OWNER_ID,
                    "worker_claim": {"worker_id": format!("worker-{tag}"), "fencing_token": fence},
                    "terminal": true,
                    "status": "completed",
                    "event_type": "terminal_settlement",
                    "settlement": {
                        "outcome": "completed",
                        "cause": "completed",
                        "resumeOptions": [],
                    },
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": base_rev,
                        "targetRevision": base_rev + 1,
                        "operations": [{
                            "op": "set",
                            "path": [],
                            "value": {
                                "role": "assistant",
                                "content": reply_content,
                                "timestamp": now_ms,
                            },
                        }],
                    },
                })
                .as_object(),
                Some(&format!("settle:{tag}")),
                None,
            )
            .expect("record completed terminal settlement");
        assert_eq!(settled["applied"], json!(true), "settle failed: {settled}");
        crate::engine::storage_v2::complete_worker_job(
            client,
            &task_id,
            &crate::engine::storage_v2::WorkerClaim {
                worker_id: format!("worker-{tag}"),
                fencing_token: fence,
            },
            "succeeded",
            &task_id,
            json!({}),
            now_ms + 1,
            &format!("complete-job:{tag}"),
        )
        .expect("complete worker job");
        (turn_id, attempt_id, task_id)
    }

    fn coord_turn_text(client: &StorageV2Client, conv_id: &str) -> String {
        let turns = client
            .query(
                "turn.list",
                json!({"conversation_id": conv_id, "user_id": OWNER_ID, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .expect("coord turns");
        turns
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|t| t.pointer("/projection/content").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tool_json_output(run: crate::engine::types::ToolRun, label: &str) -> Value {
        let crate::engine::types::ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished tool output for {label}");
        };
        assert!(!is_error, "{label} failed: {output}");
        serde_json::from_str(&output).expect("valid tool json")
    }

    fn start_enqueued_worker_attempt(
        client: &StorageV2Client,
        attempt_id: &str,
        tag: &str,
    ) -> (String, u64) {
        let now_ms = now_unix_ms();
        let claim = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": OWNER_ID,
                    "task_kinds": ["conversation-attempt"],
                    "worker_id": format!("worker-{tag}"),
                    "lease_ms": 300_000,
                    "now_ms": now_ms,
                })
                .as_object(),
                Some(&format!("claim:{tag}")),
                None,
            )
            .expect("claim worker job");
        let task_id = claim["taskId"].as_str().expect("taskId").to_owned();
        let fence = claim["fencingToken"].as_u64().expect("fencingToken");
        client
            .command(
                "turn.attempt.start",
                json!({
                    "user_id": OWNER_ID,
                    "attempt_id": attempt_id,
                    "task_id": task_id,
                    "worker_claim": {"worker_id": format!("worker-{tag}"), "fencing_token": fence},
                })
                .as_object(),
                Some(&format!("start:{tag}")),
                None,
            )
            .expect("start attempt");
        (task_id, fence)
    }

    fn finish_worker_attempt(
        client: &StorageV2Client,
        conv_id: &str,
        turn_id: &str,
        attempt_id: &str,
        task_id: &str,
        fence: u64,
        reply_content: &str,
        tag: &str,
    ) {
        let now_ms = now_unix_ms();
        let turn_meta = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": conv_id,
                    "user_id": OWNER_ID,
                    "turn_id": turn_id,
                    "include_projection": false,
                })
                .as_object(),
                None,
                None,
            )
            .expect("read started turn revision");
        let base_rev = turn_meta["projectionRevision"].as_u64().unwrap_or(0);
        let settled = client
            .command(
                "turn.event.record",
                json!({
                    "attempt_id": attempt_id,
                    "task_id": task_id,
                    "user_id": OWNER_ID,
                    "worker_claim": {"worker_id": format!("worker-{tag}"), "fencing_token": fence},
                    "terminal": true,
                    "status": "completed",
                    "event_type": "terminal_settlement",
                    "settlement": {
                        "outcome": "completed",
                        "cause": "completed",
                        "resumeOptions": [],
                    },
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": base_rev,
                        "targetRevision": base_rev + 1,
                        "operations": [{
                            "op": "set",
                            "path": [],
                            "value": {
                                "role": "assistant",
                                "content": reply_content,
                                "timestamp": now_ms,
                            },
                        }],
                    },
                })
                .as_object(),
                Some(&format!("settle:{tag}")),
                None,
            )
            .expect("record completed terminal settlement");
        assert_eq!(settled["applied"], json!(true), "settle failed: {settled}");
        crate::engine::storage_v2::complete_worker_job(
            client,
            task_id,
            &crate::engine::storage_v2::WorkerClaim {
                worker_id: format!("worker-{tag}"),
                fencing_token: fence,
            },
            "succeeded",
            task_id,
            json!({}),
            now_ms + 1,
            &format!("complete-job:{tag}"),
        )
        .expect("complete worker job");
    }

    fn complete_enqueued_worker_turn(
        client: &StorageV2Client,
        conv_id: &str,
        turn_id: &str,
        attempt_id: &str,
        reply_content: &str,
        tag: &str,
    ) {
        let (task_id, fence) = start_enqueued_worker_attempt(client, attempt_id, tag);
        finish_worker_attempt(
            client,
            conv_id,
            turn_id,
            attempt_id,
            &task_id,
            fence,
            reply_content,
            tag,
        );
    }

    fn assert_bounded_reads_no_include_messages(calls: &[(String, Value)]) {
        for (op, payload) in calls {
            if op == "conversation.get" {
                assert!(
                    payload.get("include_messages").is_none(),
                    "conversation.get must NEVER pass include_messages: {payload}"
                );
                if payload.get("derive_messages") == Some(&json!(true)) {
                    let win = payload
                        .get("message_window")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    assert!(
                        win > 0,
                        "conversation.get with derive_messages=true must set nonzero message_window: {payload}"
                    );
                }
            }
            if op == "turn.get" {
                assert_eq!(
                    payload.get("include_projection"),
                    Some(&json!(false)),
                    "reconcile turn.get must be bounded with include_projection=false: {payload}"
                );
                assert!(
                    payload
                        .get("content_preview_chars")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        > 0,
                    "reconcile turn.get must pass nonzero content_preview_chars: {payload}"
                );
            }
        }
    }

    #[test]
    fn reconcile_completed_attempt_populates_final_content_with_bounded_read() {
        let db = IsolatedDb::start("reconcile-content");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("reconcile-content-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-rc", &proj_str, "project_coordinator_l1");

        // Complete all three worker turns before any parent wake is enqueued so
        // `worker_job.claim_next` deterministically claims each worker's own job.
        create_conv(&client, "worker-rc-1", &proj_str, "task_worker_l2");
        let _earlier = complete_worker_turn(
            &client,
            "worker-rc-1",
            "first prompt",
            "stale earlier reply",
            "rc1-old",
        );
        let (turn1, att1, task1) = complete_worker_turn(
            &client,
            "worker-rc-1",
            "second prompt",
            "final reconciled deliverable 1",
            "rc1-new",
        );
        create_conv(&client, "worker-rc-2", &proj_str, "task_worker_l2");
        let (turn2, att2, task2) = complete_worker_turn(
            &client,
            "worker-rc-2",
            "prompt 2",
            "fallback bounded window reply 2",
            "rc2",
        );
        create_conv(&client, "worker-rc-3", &proj_str, "task_worker_l2");
        let (turn3, att3, task3) = complete_worker_turn(
            &client,
            "worker-rc-3",
            "prompt 3",
            "unreadable reply 3",
            "rc3",
        );

        // Case 1: Completed worker attempt populates final_answer and parent wake excerpt.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-rc-1"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-rc-1",
                "parent_conversation_id": "coord-rc",
                "worker_conversation_id": "worker-rc-1",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Reconcile content 1",
                "status": "running",
                "turn_id": turn1,
                "attempt_id": att1,
                "task_id": task1,
            }),
        );
        proxy.take_recorded_payloads();
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        let calls1 = proxy.take_recorded_payloads();
        assert_bounded_reads_no_include_messages(&calls1);
        let settled1 = find_assignment(&client, OWNER_ID, "asgn-rc-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(settled1["status"], json!("completed"));
        assert_eq!(
            settled1["final_answer"],
            json!("final reconciled deliverable 1")
        );
        let coord_turns = client
            .query(
                "turn.list",
                json!({"conversation_id": "coord-rc", "user_id": OWNER_ID, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .expect("coord turns");
        let wake_text = coord_turns
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|t| t.pointer("/projection/content").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            wake_text.contains("final reconciled deliverable 1"),
            "parent wake notice must contain worker final output: {wake_text}"
        );

        // Case 2: When `turn.get` fails, reconciliation falls back to bounded `conversation.get`
        //         (derive_messages=true, nonzero message_window, no include_messages).
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-rc-2"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-rc-2",
                "parent_conversation_id": "coord-rc",
                "worker_conversation_id": "worker-rc-2",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Reconcile content 2",
                "status": "running",
                "turn_id": turn2,
                "attempt_id": att2,
                "task_id": task2,
            }),
        );
        proxy.set_fail_op(Some("turn.get"));
        proxy.take_recorded_payloads();
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        let calls2 = proxy.take_recorded_payloads();
        assert_bounded_reads_no_include_messages(&calls2);
        assert!(
            calls2.iter().any(|(op, p)| {
                op == "conversation.get"
                    && p.get("conv_id") == Some(&json!("worker-rc-2"))
                    && p.get("derive_messages") == Some(&json!(true))
                    && p.get("message_window").and_then(Value::as_u64).unwrap_or(0) > 0
            }),
            "expected bounded conversation.get fallback when turn.get fails: {calls2:?}"
        );
        let settled2 = find_assignment(&client, OWNER_ID, "asgn-rc-2")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(settled2["status"], json!("completed"));
        assert_eq!(
            settled2["final_answer"],
            json!("fallback bounded window reply 2")
        );

        // Case 3: When both `turn.get` and message-deriving `conversation.get` fail,
        //         reconciliation reads an empty final with zero commit/diff and
        //         settles explicit failed (`worker_empty_settlement`).
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-rc-3"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-rc-3",
                "parent_conversation_id": "coord-rc",
                "worker_conversation_id": "worker-rc-3",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Reconcile content 3",
                "status": "running",
                "turn_id": turn3,
                "attempt_id": att3,
                "task_id": task3,
            }),
        );
        proxy.set_fail_op(None);
        proxy.set_fail_pred(Some(Arc::new(|op, payload| {
            op == "turn.get"
                || (op == "conversation.get"
                    && payload.get("derive_messages") == Some(&json!(true)))
        })));
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        proxy.set_fail_pred(None);
        let settled3 = find_assignment(&client, OWNER_ID, "asgn-rc-3")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(settled3["status"], json!("failed"));
        assert_eq!(settled3["error_detail"], json!("worker_empty_settlement"));
        assert_eq!(
            settled3["auto_retry_decision"],
            json!({
                "eligible": true,
                "reason": "empty_settlement_retry_requested",
                "retry_count": 1,
            })
        );
        assert_eq!(settled3["final_answer"], json!(""));
    }

    #[test]
    fn tool_get_conversation_uses_windowed_read_without_include_messages_and_preserves_total() {
        let db = IsolatedDb::start("get-conv-window");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("get-conv-window-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "conv-tail-1", &proj_str, "task_worker_l2");
        let _ = complete_worker_turn(&client, "conv-tail-1", "msg u1", "msg a1", "tail-1");
        let _ = complete_worker_turn(&client, "conv-tail-1", "msg u2", "msg a2", "tail-2");
        let _ = complete_worker_turn(&client, "conv-tail-1", "msg u3", "msg a3", "tail-3");

        proxy.take_recorded_payloads();
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-caller",
            task_id: "task-caller",
            turn_id: "turn-caller",
            call_id: "call-get-conv",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let run =
            tool_get_conversation(&cc, &json!({ "conversation_id": "conv-tail-1", "tail": 2 }));
        let calls = proxy.take_recorded_payloads();
        assert_bounded_reads_no_include_messages(&calls);
        assert!(
            calls.iter().any(|(op, p)| {
                op == "conversation.get"
                    && p.get("conv_id") == Some(&json!("conv-tail-1"))
                    && p.get("derive_messages") == Some(&json!(true))
                    && p.get("message_window") == Some(&json!(2))
                    && p.get("include_messages").is_none()
            }),
            "expected windowed conversation.get(message_window=2): {calls:?}"
        );
        let crate::engine::types::ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished tool output");
        };
        assert!(!is_error, "unexpected tool error: {output}");
        let parsed: Value = serde_json::from_str(&output).expect("valid json");
        assert_eq!(parsed["conversation_id"], json!("conv-tail-1"));
        assert_eq!(parsed["total_messages"], json!(6));
        let msgs = parsed["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["content"], json!("msg u3"));
        assert_eq!(msgs[1]["content"], json!("msg a3"));
    }

    #[test]
    fn infer_worker_work_class_maps_strong_and_deep_tiers_to_deep_reasoning() {
        assert_eq!(
            infer_worker_work_class(None, "implementer", "strong"),
            WorkClass::DeepReasoning
        );
        assert_eq!(
            infer_worker_work_class(None, "implementer", "deep"),
            WorkClass::DeepReasoning
        );
        assert_eq!(
            infer_worker_work_class(None, "implementer", "deep_reasoning"),
            WorkClass::DeepReasoning
        );
        assert_eq!(
            infer_worker_work_class(None, "implementer", "reasoning"),
            WorkClass::DeepReasoning
        );
        assert_eq!(
            infer_worker_work_class(None, "implementer", "flagship"),
            WorkClass::DeepReasoning
        );
        assert_eq!(
            infer_worker_work_class(None, "implementer", "fast"),
            WorkClass::BulkFree
        );
        assert_eq!(
            infer_worker_work_class(None, "implementer", "standard"),
            WorkClass::StandardCoding
        );
        assert_eq!(
            infer_worker_work_class(None, "reviewer", "strong"),
            WorkClass::IndependentReview
        );
        assert_eq!(
            infer_worker_work_class(Some(WorkClass::LocalPrivate), "implementer", "strong"),
            WorkClass::LocalPrivate
        );
    }

    #[test]
    fn select_native_supply_models_preserves_provider_with_untouched_sibling_credential() {
        let make_unit = |id: &str, tier: SupplyTier, model: &str| SupplyUnit {
            id: id.into(),
            label: id.into(),
            provider: id.into(),
            tier,
            runtime: Some("tofu_native".into()),
            model_id: Some(model.into()),
            family: None,
            local_only: false,
            enabled: true,
            resets_at_ms: None,
            expires_at_ms: None,
            used_percent: None,
            unit_cost_usd_per_mtok: Some(0.0),
        };
        let units = vec![
            make_unit(
                "free_api:prov_a:model-a:free",
                SupplyTier::Free,
                "model-a:free",
            ),
            make_unit(
                "free_api:prov_b:model-b:free",
                SupplyTier::PaidByo,
                "model-b:free",
            ),
        ];
        let authority = json!({
            "document": {
                "providers": [
                    { "provider_id": "prov_a", "name": "A", "enabled": true },
                    { "provider_id": "prov_b", "name": "B", "enabled": true }
                ],
                "provider_accesses": [
                    { "provider_access_id": "pa_a", "provider_id": "prov_a", "enabled": true },
                    { "provider_access_id": "pa_b", "provider_id": "prov_b", "enabled": true }
                ],
                "credentials": [
                    { "credential_id": "cred_a1", "provider_access_id": "pa_a", "kind": "api_key", "enabled": true },
                    { "credential_id": "cred_a2", "provider_access_id": "pa_a", "kind": "api_key", "enabled": true },
                    { "credential_id": "cred_b1", "provider_access_id": "pa_b", "kind": "api_key", "enabled": true }
                ]
            }
        });
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            1,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("build unused client for preloaded authority");
        let (projected_units, known) =
            super::super::super::resource_brief::collect_owner_supply_and_credentials_with_authority(
                &client,
                None,
                OWNER_ID,
                Some(&authority),
            );
        assert!(projected_units.iter().any(|u| u.id == "provider:prov_a"));
        assert!(projected_units.iter().any(|u| u.id == "provider:prov_b"));
        let mut ledger = SupplyHealthLedger::default();
        let now_ms = 1_000_000_i64;
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_a", "cred_a1", ""),
            "exhausted",
            Some(now_ms + 86_400_000),
            now_ms,
        );

        // With known_credentials, untouched cred_a2 keeps prov_a's free unit primary.
        let (primary_with_known, _) = select_native_supply_models(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            Some(&known),
            now_ms + 1_000,
        );
        assert_eq!(primary_with_known.as_deref(), Some("model-a:free"));

        // Once cred_a2 is also exhausted, planner skips prov_a and picks prov_b.
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_a", "cred_a2", ""),
            "exhausted",
            Some(now_ms + 86_400_000),
            now_ms,
        );
        let (primary_all_exhausted, _) = select_native_supply_models(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            Some(&known),
            now_ms + 1_000,
        );
        assert_eq!(primary_all_exhausted.as_deref(), Some("model-b:free"));
    }

    #[cfg(unix)]
    #[test]
    fn worktree_fallback_refuses_symlink_and_permissive_mode_and_creates_0700() {
        use super::super::{ensure_private_worktree_fallback_dir, is_managed_worker_worktree};
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

        let uid = std::fs::metadata("/proc/self")
            .map(|m| m.uid())
            .expect("read /proc/self uid");
        let expected_name = format!("tofu-worktrees-{uid}");

        let fresh_tmp = tempfile::tempdir().unwrap();
        let created = ensure_private_worktree_fallback_dir(fresh_tmp.path(), uid).unwrap();
        assert_eq!(created, fresh_tmp.path().join(&expected_name));
        let meta = std::fs::symlink_metadata(&created).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.mode() & 0o777, 0o700);

        let proj = tempfile::tempdir().unwrap();
        assert!(is_managed_worker_worktree(
            proj.path(),
            &created.join("asgn-abc")
        ));

        let sym_tmp = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        symlink(target.path(), sym_tmp.path().join(&expected_name)).unwrap();
        assert!(
            ensure_private_worktree_fallback_dir(sym_tmp.path(), uid).is_err(),
            "symlinked tofu-worktrees-<uid> must be refused"
        );

        let open_tmp = tempfile::tempdir().unwrap();
        let open_dir = open_tmp.path().join(&expected_name);
        std::fs::create_dir(&open_dir).unwrap();
        std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            ensure_private_worktree_fallback_dir(open_tmp.path(), uid).is_err(),
            "0755 tofu-worktrees-<uid> must be refused"
        );

        let file_tmp = tempfile::tempdir().unwrap();
        std::fs::write(file_tmp.path().join(&expected_name), b"file").unwrap();
        assert!(
            ensure_private_worktree_fallback_dir(file_tmp.path(), uid).is_err(),
            "regular file at tofu-worktrees-<uid> must be refused"
        );

        let other_uid = uid.checked_add(1).unwrap_or(0);
        let wrong_tmp = tempfile::tempdir().unwrap();
        let wrong_dir = wrong_tmp.path().join(format!("tofu-worktrees-{other_uid}"));
        std::fs::create_dir(&wrong_dir).unwrap();
        std::fs::set_permissions(&wrong_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            ensure_private_worktree_fallback_dir(wrong_tmp.path(), other_uid).is_err(),
            "directory owned by another UID must be refused"
        );
        assert!(!is_managed_worker_worktree(
            proj.path(),
            &wrong_dir.join("asgn-abc")
        ));
        assert!(!is_managed_worker_worktree(
            proj.path(),
            &fresh_tmp.path().join("tofu-worktrees").join("asgn-abc")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn run_git_bounded_times_out_on_hanging_stub() {
        use super::super::run_git_bounded;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("git.pid");
        let stub = dir.path().join("fake-git.sh");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho $$ > '{}'; exec sleep 5\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let stub_str = stub.to_string_lossy().into_owned();
        let work_dir = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(run_git_bounded(
                &stub_str,
                &work_dir,
                &["status"],
                Duration::from_millis(80),
            ));
        });
        let res = rx.recv_timeout(Duration::from_millis(900));
        if res.is_err() {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    let _ = Command::new("kill")
                        .args(["-9", pid])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
        let outcome = res.expect("run_git_bounded hung past timeout");
        let _ = handle.join();
        let err = outcome.expect_err("expected timeout error");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        // Chatty stub stdout is capped at PIPE_CAPTURE_MAX_BYTES and stdin is /dev/null.
        let chatty = dir.path().join("chatty-git.sh");
        std::fs::write(
            &chatty,
            "#!/bin/sh\ncat >/dev/null\ndd if=/dev/zero bs=4096 count=200 2>/dev/null | tr '\\0' 'g'\n",
        )
        .unwrap();
        std::fs::set_permissions(&chatty, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = run_git_bounded(
            &chatty.to_string_lossy(),
            dir.path(),
            &["status"],
            Duration::from_secs(5),
        )
        .expect("chatty stub completes");
        assert_eq!(
            out.stdout.len(),
            crate::engine::tools::command_background::PIPE_CAPTURE_MAX_BYTES
        );
    }

    #[test]
    fn record_delegated_worker_restart_handoff_guards_terminal_stale_self_and_bounds_command_id() {
        let db = IsolatedDb::start("handoff-guards");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;

        // 1. Terminal statuses must never regress to `running` or issue `record.put`.
        for terminal in ["completed", "failed", "cancelled"] {
            let aid = format!("asgn-term-{terminal}");
            seed_assignment(
                &client,
                &worker_assignment_key(OWNER_ID, &aid),
                json!({
                    "owner": OWNER_ID,
                    "assignment_id": aid,
                    "status": terminal,
                    "attempt_id": "att-1",
                    "task_id": "conversation-attempt:att-1",
                }),
            );
            let (_, _, ver_before) = find_assignment(&client, OWNER_ID, &aid).unwrap().unwrap();
            proxy.take_recorded();
            record_delegated_worker_restart_handoff(
                &client,
                OWNER_ID,
                &json!({"assignmentId": aid}),
                "att-1",
                "att-2",
            )
            .expect("terminal handoff must be a no-op");
            let puts: Vec<_> = proxy
                .take_recorded()
                .into_iter()
                .filter(|(op, _)| op == "record.put")
                .collect();
            assert!(
                puts.is_empty(),
                "terminal {terminal} must not emit record.put: {puts:?}"
            );
            let (_, doc, ver_after) = find_assignment(&client, OWNER_ID, &aid).unwrap().unwrap();
            assert_eq!(doc["status"], json!(terminal));
            assert_eq!(doc["attempt_id"], json!("att-1"));
            assert_eq!(ver_after, ver_before);
        }

        // 2. Self-handoff (`successor == previous`), empty successor, and stale `previous_attempt_id`.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-live"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-live",
                "status": "running",
                "attempt_id": "att-3",
                "task_id": "conversation-attempt:att-3",
            }),
        );
        let live_scope = json!({"assignmentId": "asgn-live"});
        let (_, _, live_ver) = find_assignment(&client, OWNER_ID, "asgn-live")
            .unwrap()
            .unwrap();
        for (prev, succ, label) in [
            ("att-3", "att-3", "self-handoff"),
            ("att-3", "", "empty-successor"),
            ("att-1", "att-2", "stale-previous"),
        ] {
            proxy.take_recorded();
            record_delegated_worker_restart_handoff(&client, OWNER_ID, &live_scope, prev, succ)
                .expect("guarded handoff must be a no-op");
            let puts: Vec<_> = proxy
                .take_recorded()
                .into_iter()
                .filter(|(op, _)| op == "record.put")
                .collect();
            assert!(
                puts.is_empty(),
                "{label} must not emit record.put: {puts:?}"
            );
            let (_, doc, ver) = find_assignment(&client, OWNER_ID, "asgn-live")
                .unwrap()
                .unwrap();
            assert_eq!(doc["attempt_id"], json!("att-3"), "{label}");
            assert_eq!(ver, live_ver, "{label}");
        }

        // 3. Valid handoff emits a content-addressed command_id and updates atomically; repeat is a no-op.
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(&client, OWNER_ID, &live_scope, "att-3", "att-4")
            .expect("valid handoff");
        let puts: Vec<_> = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .map(|(_, cmd)| cmd.expect("handoff record.put must carry command_id"))
            .collect();
        assert_eq!(puts.len(), 1, "expected 1 record.put, got {puts:?}");
        let cmd = &puts[0];
        assert!(cmd.len() <= limit, "cmd too long: {cmd}");
        assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
        let suffix = cmd
            .strip_prefix("worker-restart-handoff:asgn-live:att-4:")
            .unwrap_or_else(|| panic!("expected handoff prefix on cmd, got {cmd}"));
        let (identity_hex, payload_hex) = suffix
            .split_once(':')
            .unwrap_or_else(|| panic!("expected identity + payload digest, got {cmd}"));
        assert_eq!(
            identity_hex.len(),
            16,
            "expected identity digest, got {cmd}"
        );
        assert_eq!(payload_hex.len(), 16, "expected payload digest, got {cmd}");
        assert!(identity_hex
            .bytes()
            .chain(payload_hex.bytes())
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let (_, handed, handed_ver) = find_assignment(&client, OWNER_ID, "asgn-live")
            .unwrap()
            .unwrap();
        assert_eq!(handed["status"], json!("running"));
        assert_eq!(handed["attempt_id"], json!("att-4"));
        assert_eq!(handed["task_id"], json!("conversation-attempt:att-4"));
        assert_eq!(handed["restart_resumed_from"], json!("att-3"));

        proxy.take_recorded();
        record_delegated_worker_restart_handoff(&client, OWNER_ID, &live_scope, "att-3", "att-4")
            .expect("idempotent repeat handoff");
        let repeat_puts: Vec<_> = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .collect();
        assert!(
            repeat_puts.is_empty(),
            "idempotent repeat handoff must not rewrite: {repeat_puts:?}"
        );
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-live")
                .unwrap()
                .unwrap()
                .2,
            handed_ver
        );

        // 4. Empty `attempt_id` on a non-terminal `pending` row is still allowed to hand off.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-pending"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-pending",
                "status": "pending",
                "attempt_id": "",
            }),
        );
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": "asgn-pending"}),
            "att-old",
            "att-new",
        )
        .expect("pending handoff");
        let (_, pending_doc, _) = find_assignment(&client, OWNER_ID, "asgn-pending")
            .unwrap()
            .unwrap();
        assert_eq!(pending_doc["status"], json!("running"));
        assert_eq!(pending_doc["attempt_id"], json!("att-new"));

        // 5. Oversized and control-character successor IDs use the bounded `worker-restart-handoff:{owner}:{64-hex}` identity plus the payload digest.
        let long_succ = "s".repeat(240);
        for (aid, succ) in [
            ("asgn-long", long_succ.as_str()),
            ("asgn-ctrl", "att\r\n\0bad"),
        ] {
            seed_assignment(
                &client,
                &worker_assignment_key(OWNER_ID, aid),
                json!({
                    "owner": OWNER_ID,
                    "assignment_id": aid,
                    "status": "running",
                    "attempt_id": "att-1",
                }),
            );
            proxy.take_recorded();
            record_delegated_worker_restart_handoff(
                &client,
                OWNER_ID,
                &json!({"assignmentId": aid}),
                "att-1",
                succ,
            )
            .expect("bounded handoff");
            let fb_cmds: Vec<_> = proxy
                .take_recorded()
                .into_iter()
                .filter(|(op, _)| op == "record.put")
                .map(|(_, c)| c.expect("command_id"))
                .collect();
            assert_eq!(fb_cmds.len(), 1, "{aid}: {fb_cmds:?}");
            let fb = &fb_cmds[0];
            assert!(fb.len() <= limit, "{aid}: len {} > {limit}: {fb}", fb.len());
            assert!(!fb.bytes().any(|b| b.is_ascii_control()), "{aid}: {fb:?}");
            let expected_prefix = format!("worker-restart-handoff:{OWNER_ID}:");
            let hex_part = fb
                .strip_prefix(&expected_prefix)
                .unwrap_or_else(|| panic!("{aid}: expected fallback prefix, got {fb}"));
            let (identity_hex, payload_hex) = hex_part
                .split_once(':')
                .unwrap_or_else(|| panic!("{aid}: expected identity + payload digest, got {fb}"));
            assert_eq!(identity_hex.len(), 64, "{aid}: {fb}");
            assert_eq!(payload_hex.len(), 16, "{aid}: {fb}");
            assert!(identity_hex
                .bytes()
                .chain(payload_hex.bytes())
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            let (_, stored, _) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
            assert_eq!(stored["attempt_id"], json!(succ));
        }
    }

    #[test]
    fn record_delegated_worker_restart_handoff_retries_cas_conflict_and_reconciles_races() {
        let db = IsolatedDb::start("handoff-cas-retry");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let bump_client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("direct storage client");
        bump_client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let bump_client = Arc::new(bump_client);

        // 1. A concurrent unrelated write bumps the assignment version between
        //    the handoff read and its `record.put`. The first put conflicts; the
        //    CAS retry re-reads, preserves the concurrent field, and lands the
        //    successor handoff with a recomputed content-addressed receipt id.
        let aid = "asgn-handoff-race";
        let key = worker_assignment_key(OWNER_ID, aid);
        seed_assignment(
            &client,
            &key,
            json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "status": "running",
                "attempt_id": "att-old",
                "task_id": "conversation-attempt:att-old",
                "concurrent_bump": "before",
            }),
        );
        let raced_key = key.clone();
        let raced_aid = aid.to_owned();
        let bumped = Arc::new(AtomicBool::new(false));
        let bumped_pred = Arc::clone(&bumped);
        let bump = Arc::clone(&bump_client);
        proxy.set_fail_pred(Some(Arc::new(move |op, payload| {
            if op != "record.put"
                || payload.get("namespace") != Some(&json!(WORKER_ASSIGNMENT_NAMESPACE))
                || payload.get("key") != Some(&json!(raced_key))
                || bumped_pred.swap(true, Ordering::SeqCst)
            {
                return false;
            }
            let (stored_key, mut doc, ver) = find_assignment(bump.as_ref(), OWNER_ID, &raced_aid)
                .unwrap()
                .unwrap();
            doc["concurrent_bump"] = json!("preserved");
            record_put(
                bump.as_ref(),
                OWNER_ID,
                WORKER_ASSIGNMENT_NAMESPACE,
                &stored_key,
                doc,
                ver,
                "test-concurrent-bump",
            )
            .expect("concurrent writer must commit before the raced put");
            // Forward the original request: its stale expected_version now
            // receives a real `database_conflict` from storage.
            false
        })));
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid}),
            "att-old",
            "att-succ",
        )
        .expect("handoff must retry after conflict and persist the successor");
        let puts: Vec<String> = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .map(|(_, c)| c.expect("record.put command_id"))
            .collect();
        assert_eq!(puts.len(), 2, "expected conflict then retry: {puts:?}");
        assert_ne!(
            puts[0], puts[1],
            "recomputed expected_version/payload must use a fresh receipt id"
        );
        for cmd in &puts {
            assert!(
                cmd.starts_with(&format!("worker-restart-handoff:{aid}:att-succ:")),
                "unexpected handoff command_id: {cmd}"
            );
        }
        let (_, handed, _) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
        assert_eq!(handed["status"], json!("running"));
        assert_eq!(handed["attempt_id"], json!("att-succ"));
        assert_eq!(handed["task_id"], json!("conversation-attempt:att-succ"));
        assert_eq!(handed["restart_resumed_from"], json!("att-old"));
        assert_eq!(handed["concurrent_bump"], json!("preserved"));

        // 2. A concurrent terminal settlement wins the race: the retry must
        //    reconcile to the terminal row and never revert it to `running`.
        let aid_term = "asgn-handoff-terminal-race";
        let key_term = worker_assignment_key(OWNER_ID, aid_term);
        seed_assignment(
            &client,
            &key_term,
            json!({
                "owner": OWNER_ID,
                "assignment_id": aid_term,
                "status": "running",
                "attempt_id": "att-old",
                "task_id": "conversation-attempt:att-old",
            }),
        );
        let raced_term_key = key_term.clone();
        let terminal_bumped = Arc::new(AtomicBool::new(false));
        let terminal_pred = Arc::clone(&terminal_bumped);
        let bump_term = Arc::clone(&bump_client);
        proxy.set_fail_pred(Some(Arc::new(move |op, payload| {
            if op != "record.put"
                || payload.get("namespace") != Some(&json!(WORKER_ASSIGNMENT_NAMESPACE))
                || payload.get("key") != Some(&json!(raced_term_key))
                || terminal_pred.swap(true, Ordering::SeqCst)
            {
                return false;
            }
            let (stored_key, mut doc, ver) =
                find_assignment(bump_term.as_ref(), OWNER_ID, "asgn-handoff-terminal-race")
                    .unwrap()
                    .unwrap();
            doc["status"] = json!("completed");
            doc["settled_attempt_id"] = json!("att-old");
            record_put(
                bump_term.as_ref(),
                OWNER_ID,
                WORKER_ASSIGNMENT_NAMESPACE,
                &stored_key,
                doc,
                ver,
                "test-concurrent-terminal",
            )
            .expect("concurrent terminal settlement must commit");
            false
        })));
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid_term}),
            "att-old",
            "att-succ",
        )
        .expect("conflict against a concurrent terminal settlement must reconcile as no-op");
        let (_, terminal, _) = find_assignment(&client, OWNER_ID, aid_term)
            .unwrap()
            .unwrap();
        assert_eq!(terminal["status"], json!("completed"));
        assert_eq!(terminal["attempt_id"], json!("att-old"));
        assert_eq!(terminal["settled_attempt_id"], json!("att-old"));

        // 3. A concurrent writer already applied this exact successor: retry
        //    recognizes the landed handoff as idempotent (no second write).
        let aid_done = "asgn-handoff-already-applied";
        let key_done = worker_assignment_key(OWNER_ID, aid_done);
        seed_assignment(
            &client,
            &key_done,
            json!({
                "owner": OWNER_ID,
                "assignment_id": aid_done,
                "status": "running",
                "attempt_id": "att-old",
                "task_id": "conversation-attempt:att-old",
            }),
        );
        let raced_done_key = key_done.clone();
        let applied_bumped = Arc::new(AtomicBool::new(false));
        let applied_pred = Arc::clone(&applied_bumped);
        let bump_done = Arc::clone(&bump_client);
        proxy.set_fail_pred(Some(Arc::new(move |op, payload| {
            if op != "record.put"
                || payload.get("namespace") != Some(&json!(WORKER_ASSIGNMENT_NAMESPACE))
                || payload.get("key") != Some(&json!(raced_done_key))
                || applied_pred.swap(true, Ordering::SeqCst)
            {
                return false;
            }
            let (stored_key, mut doc, ver) =
                find_assignment(bump_done.as_ref(), OWNER_ID, "asgn-handoff-already-applied")
                    .unwrap()
                    .unwrap();
            doc["status"] = json!("running");
            doc["attempt_id"] = json!("att-succ");
            doc["task_id"] = json!("conversation-attempt:att-succ");
            doc["restart_resumed_from"] = json!("att-old");
            record_put(
                bump_done.as_ref(),
                OWNER_ID,
                WORKER_ASSIGNMENT_NAMESPACE,
                &stored_key,
                doc,
                ver,
                "test-concurrent-handoff",
            )
            .expect("concurrent successor handoff must commit");
            false
        })));
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid_done}),
            "att-old",
            "att-succ",
        )
        .expect("already-applied concurrent handoff must be idempotent");
        let done_puts = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .count();
        assert_eq!(
            done_puts, 1,
            "only the raced initial request may reach record.put; retry must no-op"
        );
        let (_, applied, _) = find_assignment(&client, OWNER_ID, aid_done)
            .unwrap()
            .unwrap();
        assert_eq!(applied["status"], json!("running"));
        assert_eq!(applied["attempt_id"], json!("att-succ"));
    }

    #[test]
    fn record_delegated_worker_restart_handoff_converges_existing_successor_fields() {
        let db = IsolatedDb::start("handoff-existing-succ-converge");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let aid = "asgn-handoff-converge";
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, aid),
            json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "status": "running",
                "attempt_id": "att-succ",
                "task_id": "conversation-attempt:att-old",
                "settled_attempt_id": "att-old",
                "parent_notified_status": "failed",
                "parent_notified_attempt_id": "att-old",
            }),
        );
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid}),
            "att-old",
            "att-succ",
        )
        .expect("existing successor must be converged, not skipped");
        let puts = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .count();
        assert_eq!(
            puts, 1,
            "missing task_id/restart_resumed_from must be repaired"
        );
        let (_, doc, _) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
        assert_eq!(doc["status"], json!("running"));
        assert_eq!(doc["attempt_id"], json!("att-succ"));
        assert_eq!(doc["task_id"], json!("conversation-attempt:att-succ"));
        assert_eq!(doc["restart_resumed_from"], json!("att-old"));
        assert!(doc.get("settled_attempt_id").is_none(), "{doc}");
        assert!(doc.get("parent_notified_status").is_none(), "{doc}");
        assert!(doc.get("parent_notified_attempt_id").is_none(), "{doc}");

        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid}),
            "att-old",
            "att-succ",
        )
        .expect("converged repeat handoff");
        let repeat_puts = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .count();
        assert_eq!(repeat_puts, 0, "converged handoff repeat must be a no-op");
    }

    #[test]
    fn record_delegated_worker_restart_handoff_treats_same_successor_as_idempotent_under_version_conflicts(
    ) {
        let db = IsolatedDb::start("handoff-same-successor-conflict");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let bump_client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("direct storage client");
        bump_client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let bump_client = Arc::new(bump_client);

        let aid = "asgn-handoff-same-succ-conflict";
        let key = worker_assignment_key(OWNER_ID, aid);
        seed_assignment(
            &client,
            &key,
            json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "status": "running",
                "attempt_id": "att-old",
                "task_id": "conversation-attempt:att-old",
            }),
        );
        let raced_key = key.clone();
        let raced_aid = aid.to_owned();
        let bumped = Arc::new(AtomicBool::new(false));
        let bumped_pred = Arc::clone(&bumped);
        let bump = Arc::clone(&bump_client);
        proxy.set_fail_pred(Some(Arc::new(move |op, payload| {
            if op != "record.put"
                || payload.get("namespace") != Some(&json!(WORKER_ASSIGNMENT_NAMESPACE))
                || payload.get("key") != Some(&json!(raced_key))
            {
                return false;
            }
            if !bumped_pred.swap(true, Ordering::SeqCst) {
                let (stored_key, mut doc, ver) =
                    find_assignment(bump.as_ref(), OWNER_ID, &raced_aid)
                        .unwrap()
                        .unwrap();
                doc["status"] = json!("running");
                doc["attempt_id"] = json!("att-succ");
                doc.as_object_mut().unwrap().remove("task_id");
                record_put(
                    bump.as_ref(),
                    OWNER_ID,
                    WORKER_ASSIGNMENT_NAMESPACE,
                    &stored_key,
                    doc,
                    ver,
                    "test-same-succ-landed",
                )
                .expect("concurrent same-successor handoff must commit");
            } else {
                let (stored_key, mut doc, ver) =
                    find_assignment(bump.as_ref(), OWNER_ID, &raced_aid)
                        .unwrap()
                        .unwrap();
                let n = doc.get("bump_count").and_then(Value::as_u64).unwrap_or(0) + 1;
                doc["bump_count"] = json!(n);
                record_put(
                    bump.as_ref(),
                    OWNER_ID,
                    WORKER_ASSIGNMENT_NAMESPACE,
                    &stored_key,
                    doc,
                    ver,
                    &format!("test-same-succ-bump-{n}"),
                )
                .expect("concurrent version bump must commit");
            }
            false
        })));
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid}),
            "att-old",
            "att-succ",
        )
        .expect("same-successor handoff must reconcile idempotently despite version conflicts");
        let (_, applied, _) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
        assert_eq!(applied["attempt_id"], json!("att-succ"));
        assert_eq!(applied["status"], json!("running"));
    }

    #[test]
    fn successor_settles_before_handoff_record_update() {
        let db = IsolatedDb::start("successor-before-handoff");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("successor-before-handoff-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-prehandoff",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(&client, "worker-prehandoff", &proj_str, "task_worker_l2");
        let now = now_unix_ms();
        let created = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "worker-prehandoff",
                    "user_id": OWNER_ID,
                    "command_id": "create-prehandoff-successor",
                    "lane_id": "main",
                    "output_actor": "assistant",
                    "kind": "reply",
                    "input_actor": "virtual_user",
                    "input_kind": "input",
                    "dispatch_worker": false,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "require_new_conversation": false,
                    "require_lane_idle": false,
                    "reject_if_human_queued": false,
                    "input_projection": {"role": "user", "content": "resume", "timestamp": now},
                    "conversation_defaults": {"allowCreate": true, "title": "worker", "createdAt": now, "settings": {"model": "test-model"}},
                    "config": {
                        "model": "test-model",
                        "_resumeSource": {
                            "attemptId": "att-old",
                            "taskId": "conversation-attempt:att-old",
                            "status": "interrupted",
                            "cause": "planned_restart",
                        },
                    },
                })
                .as_object(),
                Some("create-prehandoff-successor"),
                None,
            )
            .expect("create successor attempt");
        let successor_attempt = created["attempt"]["attemptId"]
            .as_str()
            .expect("successor attempt id")
            .to_owned();
        assert_ne!(successor_attempt, "att-old");

        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-prehandoff"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-prehandoff",
                "parent_conversation_id": "coord-prehandoff",
                "worker_conversation_id": "worker-prehandoff",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Pre-handoff successor",
                "status": "running",
                "attempt_id": "att-old",
                "task_id": "conversation-attempt:att-old",
            }),
        );
        let scope = json!({
            "assignmentId": "asgn-prehandoff",
            "parentConversationId": "coord-prehandoff",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Pre-handoff successor",
        });
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-prehandoff",
            Some(&successor_attempt),
            &scope,
            "completed",
            "successor finished before handoff record",
            None,
            &data_root.0,
            None,
        );
        let (_, doc, _) = find_assignment(&client, OWNER_ID, "asgn-prehandoff")
            .unwrap()
            .unwrap();
        assert_eq!(doc["status"], json!("completed"), "{doc}");
        assert_eq!(doc["settled_attempt_id"], json!(successor_attempt), "{doc}");
        assert_eq!(doc["parent_notified_status"], json!("completed"), "{doc}");
        assert_eq!(
            doc["parent_notified_attempt_id"],
            json!(successor_attempt),
            "{doc}"
        );
        let coord_text = coord_turn_text(&client, "coord-prehandoff");
        assert!(
            coord_text.contains("status=completed")
                && coord_text.contains("successor finished before handoff record"),
            "parent coordinator must be woken: {coord_text}"
        );
    }

    #[test]
    fn stale_predecessor_settlement_is_rejected_while_successor_running() {
        let db = IsolatedDb::start("stale-predecessor-running");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("stale-predecessor-running-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-stale-pred",
            &proj_str,
            "project_coordinator_l1",
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-stale-pred"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-stale-pred",
                "parent_conversation_id": "coord-stale-pred",
                "worker_conversation_id": "worker-stale-pred",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Stale predecessor",
                "status": "running",
                "attempt_id": "att-succ",
                "task_id": "conversation-attempt:att-succ",
                "settled_attempt_id": "att-old",
                "parent_notified_status": "failed",
                "parent_notified_attempt_id": "att-old",
            }),
        );
        let scope = json!({
            "assignmentId": "asgn-stale-pred",
            "parentConversationId": "coord-stale-pred",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Stale predecessor",
        });
        let (_, _, ver_before) = find_assignment(&client, OWNER_ID, "asgn-stale-pred")
            .unwrap()
            .unwrap();
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-stale-pred",
            Some("att-old"),
            &scope,
            "cancelled",
            "",
            Some("planned_restart"),
            &data_root.0,
            None,
        );
        let recorded = proxy.take_recorded();
        assert!(
            !recorded
                .iter()
                .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
            "stale predecessor settlement must not write or wake: {recorded:?}"
        );
        let (_, doc, ver_after) = find_assignment(&client, OWNER_ID, "asgn-stale-pred")
            .unwrap()
            .unwrap();
        assert_eq!(doc["status"], json!("running"), "{doc}");
        assert_eq!(doc["attempt_id"], json!("att-succ"), "{doc}");
        assert_eq!(doc["settled_attempt_id"], json!("att-old"), "{doc}");
        assert_eq!(ver_after, ver_before, "{doc}");
    }

    #[test]
    fn post_handoff_stale_predecessor_settlement_without_markers_is_rejected() {
        let db = IsolatedDb::start("post-handoff-stale-pred");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("post-handoff-stale-pred-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-post-handoff-pred",
            &proj_str,
            "project_coordinator_l1",
        );
        // A completed handoff clears `settled_attempt_id` and
        // `parent_notified_*`; only `restart_resumed_from` still names the
        // replaced attempt.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-post-handoff-pred"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-post-handoff-pred",
                "parent_conversation_id": "coord-post-handoff-pred",
                "worker_conversation_id": "worker-post-handoff-pred",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Post-handoff stale predecessor",
                "status": "running",
                "attempt_id": "att-succ",
                "task_id": "conversation-attempt:att-succ",
                "restart_resumed_from": "att-old",
            }),
        );
        let scope = json!({
            "assignmentId": "asgn-post-handoff-pred",
            "parentConversationId": "coord-post-handoff-pred",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Post-handoff stale predecessor",
        });
        let (_, _, ver_before) = find_assignment(&client, OWNER_ID, "asgn-post-handoff-pred")
            .unwrap()
            .unwrap();
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-post-handoff-pred",
            Some("att-old"),
            &scope,
            "cancelled",
            "",
            Some("planned_restart"),
            &data_root.0,
            None,
        );
        let recorded = proxy.take_recorded();
        assert!(
            !recorded
                .iter()
                .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
            "post-handoff stale predecessor settlement must not write or wake: {recorded:?}"
        );
        let (_, doc, ver_after) = find_assignment(&client, OWNER_ID, "asgn-post-handoff-pred")
            .unwrap()
            .unwrap();
        assert_eq!(doc["status"], json!("running"), "{doc}");
        assert_eq!(doc["attempt_id"], json!("att-succ"), "{doc}");
        assert_eq!(
            doc["task_id"],
            json!("conversation-attempt:att-succ"),
            "{doc}"
        );
        assert_eq!(doc["restart_resumed_from"], json!("att-old"), "{doc}");
        assert!(doc.get("settled_attempt_id").is_none(), "{doc}");
        assert!(doc.get("parent_notified_attempt_id").is_none(), "{doc}");
        assert_eq!(ver_after, ver_before, "{doc}");
    }

    #[test]
    fn post_handoff_current_successor_settlement_is_accepted() {
        let db = IsolatedDb::start("post-handoff-successor-settle");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("post-handoff-successor-settle-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-post-handoff-succ",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(
            &client,
            "worker-post-handoff-succ",
            &proj_str,
            "task_worker_l2",
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-post-handoff-succ"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-post-handoff-succ",
                "parent_conversation_id": "coord-post-handoff-succ",
                "worker_conversation_id": "worker-post-handoff-succ",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Post-handoff successor",
                "status": "running",
                "attempt_id": "att-succ",
                "task_id": "conversation-attempt:att-succ",
                "restart_resumed_from": "att-old",
            }),
        );
        let scope = json!({
            "assignmentId": "asgn-post-handoff-succ",
            "parentConversationId": "coord-post-handoff-succ",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Post-handoff successor",
        });
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-post-handoff-succ",
            Some("att-succ"),
            &scope,
            "completed",
            "successor finished after handoff",
            None,
            &data_root.0,
            None,
        );
        let (_, doc, _) = find_assignment(&client, OWNER_ID, "asgn-post-handoff-succ")
            .unwrap()
            .unwrap();
        assert_eq!(doc["status"], json!("completed"), "{doc}");
        assert_eq!(doc["settled_attempt_id"], json!("att-succ"), "{doc}");
        assert_eq!(doc["parent_notified_status"], json!("completed"), "{doc}");
        assert_eq!(
            doc["parent_notified_attempt_id"],
            json!("att-succ"),
            "{doc}"
        );
        let coord_text = coord_turn_text(&client, "coord-post-handoff-succ");
        assert!(
            coord_text.contains("status=completed")
                && coord_text.contains("successor finished after handoff"),
            "parent coordinator must be woken: {coord_text}"
        );
    }

    #[test]
    fn chained_restart_handoff_rejects_every_stale_predecessor() {
        let db = IsolatedDb::start("chained-handoff-predecessors");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("chained-handoff-predecessors-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-chained-handoff",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(
            &client,
            "worker-chained-handoff",
            &proj_str,
            "task_worker_l2",
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-chained-handoff"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-chained-handoff",
                "parent_conversation_id": "coord-chained-handoff",
                "worker_conversation_id": "worker-chained-handoff",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Chained restart handoff",
                "status": "running",
                "attempt_id": "att-1",
                "task_id": "conversation-attempt:att-1",
            }),
        );
        let scope = json!({
            "assignmentId": "asgn-chained-handoff",
            "parentConversationId": "coord-chained-handoff",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Chained restart handoff",
        });
        record_delegated_worker_restart_handoff(&client, OWNER_ID, &scope, "att-1", "att-2")
            .expect("first handoff");
        record_delegated_worker_restart_handoff(&client, OWNER_ID, &scope, "att-2", "att-3")
            .expect("second handoff");
        let (_, _, ver_before) = find_assignment(&client, OWNER_ID, "asgn-chained-handoff")
            .unwrap()
            .unwrap();
        for stale in ["att-1", "att-2"] {
            proxy.take_recorded();
            settle_delegated_worker_attempt(
                &client,
                OWNER_ID,
                "worker-chained-handoff",
                Some(stale),
                &scope,
                "cancelled",
                "",
                Some("planned_restart"),
                &data_root.0,
                None,
            );
            let recorded = proxy.take_recorded();
            assert!(
                !recorded
                    .iter()
                    .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
                "late {stale} settlement must not write or wake: {recorded:?}"
            );
            let (_, doc, ver_after) = find_assignment(&client, OWNER_ID, "asgn-chained-handoff")
                .unwrap()
                .unwrap();
            assert_eq!(doc["status"], json!("running"), "{stale}: {doc}");
            assert_eq!(doc["attempt_id"], json!("att-3"), "{stale}: {doc}");
            assert_eq!(
                doc["task_id"],
                json!("conversation-attempt:att-3"),
                "{stale}: {doc}"
            );
            assert_eq!(
                doc["restart_resumed_from"],
                json!("att-2"),
                "{stale}: {doc}"
            );
            assert!(doc.get("settled_attempt_id").is_none(), "{stale}: {doc}");
            assert!(doc.get("settled_empty").is_none(), "{stale}: {doc}");
            assert!(
                doc.get("parent_notified_status").is_none(),
                "{stale}: {doc}"
            );
            assert!(
                doc.get("parent_notified_attempt_id").is_none(),
                "{stale}: {doc}"
            );
            assert_eq!(ver_after, ver_before, "{stale}: {doc}");
        }
        let (_, handed, _) = find_assignment(&client, OWNER_ID, "asgn-chained-handoff")
            .unwrap()
            .unwrap();
        assert_eq!(handed["restart_resumed_from"], json!("att-2"), "{handed}");
        assert_eq!(
            handed["restart_predecessors"],
            json!(["att-1", "att-2"]),
            "{handed}"
        );
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-chained-handoff",
            Some("att-3"),
            &scope,
            "completed",
            "successor three finished",
            None,
            &data_root.0,
            None,
        );
        let (_, settled, _) = find_assignment(&client, OWNER_ID, "asgn-chained-handoff")
            .unwrap()
            .unwrap();
        assert_eq!(settled["status"], json!("completed"), "{settled}");
        assert_eq!(settled["settled_attempt_id"], json!("att-3"), "{settled}");
        assert_eq!(
            settled["parent_notified_status"],
            json!("completed"),
            "{settled}"
        );
        assert_eq!(
            settled["parent_notified_attempt_id"],
            json!("att-3"),
            "{settled}"
        );
        let coord_text = coord_turn_text(&client, "coord-chained-handoff");
        assert!(
            coord_text.contains("status=completed")
                && coord_text.contains("successor three finished"),
            "parent coordinator must be woken: {coord_text}"
        );
    }

    #[test]
    fn record_delegated_worker_restart_handoff_preserves_legacy_restart_resumed_from_predecessor() {
        let db = IsolatedDb::start("handoff-legacy-predecessor");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let aid = "asgn-handoff-legacy";
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, aid),
            json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "status": "running",
                "attempt_id": "att-2",
                "task_id": "conversation-attempt:att-2",
                "restart_resumed_from": "att-1",
            }),
        );
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid}),
            "att-2",
            "att-3",
        )
        .expect("legacy predecessor record handoff");
        let (_, handed, _) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
        assert_eq!(handed["attempt_id"], json!("att-3"), "{handed}");
        assert_eq!(
            handed["task_id"],
            json!("conversation-attempt:att-3"),
            "{handed}"
        );
        assert_eq!(handed["restart_resumed_from"], json!("att-2"), "{handed}");
        assert_eq!(
            handed["restart_predecessors"],
            json!(["att-1", "att-2"]),
            "{handed}"
        );
        proxy.take_recorded();
        record_delegated_worker_restart_handoff(
            &client,
            OWNER_ID,
            &json!({"assignmentId": aid}),
            "att-2",
            "att-3",
        )
        .expect("converged repeat handoff");
        let puts = proxy
            .take_recorded()
            .into_iter()
            .filter(|(op, _)| op == "record.put")
            .count();
        assert_eq!(puts, 0, "converged legacy handoff repeat must be a no-op");
    }

    #[test]
    fn pending_empty_attempt_fast_initial_settlement_is_accepted() {
        let db = IsolatedDb::start("pending-empty-initial-settle");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("pending-empty-initial-settle-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-pending-init",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(&client, "worker-pending-init", &proj_str, "task_worker_l2");
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-pending-init"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-pending-init",
                "parent_conversation_id": "coord-pending-init",
                "worker_conversation_id": "worker-pending-init",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Pending fast initial settlement",
                "status": "pending",
                "attempt_id": "",
                "turn_id": "",
                "task_id": "",
            }),
        );
        let scope = json!({
            "assignmentId": "asgn-pending-init",
            "parentConversationId": "coord-pending-init",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Pending fast initial settlement",
        });
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-pending-init",
            Some("att-initial"),
            &scope,
            "completed",
            "initial attempt finished before dispatch update",
            None,
            &data_root.0,
            None,
        );
        let recorded = proxy.take_recorded();
        assert!(
            recorded
                .iter()
                .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
            "pending empty-attempt settlement must persist and wake: {recorded:?}"
        );
        let (_, doc, _) = find_assignment(&client, OWNER_ID, "asgn-pending-init")
            .unwrap()
            .unwrap();
        assert_eq!(doc["status"], json!("completed"), "{doc}");
        assert_eq!(doc["settled_attempt_id"], json!("att-initial"), "{doc}");
        assert_eq!(doc["parent_notified_status"], json!("completed"), "{doc}");
        assert_eq!(
            doc["parent_notified_attempt_id"],
            json!("att-initial"),
            "{doc}"
        );
        let coord_text = coord_turn_text(&client, "coord-pending-init");
        assert!(
            coord_text.contains("status=completed")
                && coord_text.contains("initial attempt finished before dispatch update"),
            "parent coordinator must be woken: {coord_text}"
        );
    }

    #[test]
    fn coordinator_cancelled_terminal_row_rejects_unrecorded_successor_settlement() {
        let db = IsolatedDb::start("terminal-rejects-unrecorded-succ");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("terminal-rejects-unrecorded-succ-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-term-succ",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(&client, "worker-term-succ", &proj_str, "task_worker_l2");
        let now = now_unix_ms();
        let created = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "worker-term-succ",
                    "user_id": OWNER_ID,
                    "command_id": "create-terminal-successor",
                    "lane_id": "main",
                    "output_actor": "assistant",
                    "kind": "reply",
                    "input_actor": "virtual_user",
                    "input_kind": "input",
                    "dispatch_worker": false,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "require_new_conversation": false,
                    "require_lane_idle": false,
                    "reject_if_human_queued": false,
                    "input_projection": {"role": "user", "content": "resume", "timestamp": now},
                    "conversation_defaults": {"allowCreate": true, "title": "worker", "createdAt": now, "settings": {"model": "test-model"}},
                    "config": {
                        "model": "test-model",
                        "_resumeSource": {
                            "attemptId": "att-old",
                            "taskId": "conversation-attempt:att-old",
                            "status": "interrupted",
                            "cause": "planned_restart",
                        },
                    },
                })
                .as_object(),
                Some("create-terminal-successor"),
                None,
            )
            .expect("create successor attempt");
        let successor_attempt = created["attempt"]["attemptId"]
            .as_str()
            .expect("successor attempt id")
            .to_owned();

        for terminal in ["cancelled", "failed", "completed"] {
            let aid = format!("asgn-term-reject-{terminal}");
            let conv = format!("worker-term-reject-{terminal}");
            create_conv(&client, &conv, &proj_str, "task_worker_l2");
            seed_assignment(
                &client,
                &worker_assignment_key(OWNER_ID, &aid),
                json!({
                    "owner": OWNER_ID,
                    "assignment_id": aid,
                    "parent_conversation_id": "coord-term-succ",
                    "worker_conversation_id": conv,
                    "project_path": proj_str,
                    "workspace": proj_str,
                    "title": "Terminal rejects unrecorded successor",
                    "status": terminal,
                    "attempt_id": "att-old",
                    "task_id": "conversation-attempt:att-old",
                }),
            );
            let scope = json!({
                "assignmentId": aid,
                "parentConversationId": "coord-term-succ",
                "projectPath": proj_str,
                "workspace": proj_str,
                "title": "Terminal rejects unrecorded successor",
            });
            let (_, _, ver_before) = find_assignment(&client, OWNER_ID, &aid).unwrap().unwrap();
            proxy.take_recorded();
            settle_delegated_worker_attempt(
                &client,
                OWNER_ID,
                &conv,
                Some(&successor_attempt),
                &scope,
                "completed",
                "unrecorded successor finished",
                None,
                &data_root.0,
                None,
            );
            let recorded = proxy.take_recorded();
            assert!(
                !recorded
                    .iter()
                    .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
                "{terminal}: unrecorded successor must not overwrite terminal row or wake: {recorded:?}"
            );
            let (_, doc, ver_after) = find_assignment(&client, OWNER_ID, &aid).unwrap().unwrap();
            assert_eq!(doc["status"], json!(terminal), "{terminal}: {doc}");
            assert_eq!(doc["attempt_id"], json!("att-old"), "{terminal}: {doc}");
            assert!(doc.get("settled_attempt_id").is_none(), "{terminal}: {doc}");
            assert!(
                doc.get("parent_notified_status").is_none(),
                "{terminal}: {doc}"
            );
            assert_eq!(ver_after, ver_before, "{terminal}: {doc}");
        }
        assert!(
            coord_turn_text(&client, "coord-term-succ").is_empty(),
            "terminal rows must not wake the parent coordinator"
        );
    }

    #[test]
    fn settle_delegated_worker_attempt_keeps_one_terminal_outcome_per_attempt() {
        let db = IsolatedDb::start("settle-terminal-finality");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("settle-terminal-finality-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        for coord in [
            "coord-final-a",
            "coord-final-b",
            "coord-final-c",
            "coord-final-d",
        ] {
            create_conv(&client, coord, &proj_str, "project_coordinator_l1");
        }
        let scope = |aid: &str, coord: &str| {
            json!({
                "assignmentId": aid,
                "parentConversationId": coord,
                "projectPath": proj_str,
                "workspace": proj_str,
                "title": aid,
            })
        };
        let seed = |aid: &str, coord: &str, worker: &str, doc: Value| {
            let mut row = json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "parent_conversation_id": coord,
                "worker_conversation_id": worker,
                "project_path": proj_str,
                "workspace": proj_str,
                "title": aid,
            });
            for (key, value) in doc.as_object().unwrap() {
                row[key] = value.clone();
            }
            seed_assignment(&client, &worker_assignment_key(OWNER_ID, aid), row);
        };

        // 1. An observed `failed` settlement for `att-final-1` is terminal: a late
        //    `cancelled`/`orphaned_no_live_worker` race for the same attempt must
        //    not flip the status, replace the error or emit a second parent wake.
        seed(
            "asgn-final-failed",
            "coord-final-a",
            "worker-final-a",
            json!({
                "status": "failed",
                "attempt_id": "att-final-1",
                "settled_attempt_id": "att-final-1",
                "error_detail": "external_runtime_admission_required",
                "parent_notified_status": "failed",
                "parent_notified_attempt_id": "att-final-1",
            }),
        );
        let (_, _, failed_ver) = find_assignment(&client, OWNER_ID, "asgn-final-failed")
            .unwrap()
            .unwrap();
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-final-a",
            Some("att-final-1"),
            &scope("asgn-final-failed", "coord-final-a"),
            "cancelled",
            "",
            Some("orphaned_no_live_worker"),
            &data_root.0,
            None,
        );
        let recorded = proxy.take_recorded();
        assert!(
            !recorded
                .iter()
                .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
            "a conflicting terminal settlement for a settled attempt must not write or wake: {recorded:?}"
        );
        let (_, failed_doc, failed_ver_after) =
            find_assignment(&client, OWNER_ID, "asgn-final-failed")
                .unwrap()
                .unwrap();
        assert_eq!(failed_doc["status"], json!("failed"), "{failed_doc}");
        assert_eq!(
            failed_doc["error_detail"],
            json!("external_runtime_admission_required"),
            "{failed_doc}"
        );
        assert_eq!(
            failed_doc["settled_attempt_id"],
            json!("att-final-1"),
            "{failed_doc}"
        );
        assert_eq!(
            failed_doc["parent_notified_status"],
            json!("failed"),
            "{failed_doc}"
        );
        assert_eq!(
            failed_doc["parent_notified_attempt_id"],
            json!("att-final-1"),
            "{failed_doc}"
        );
        assert_eq!(failed_ver_after, failed_ver, "record must not be rewritten");
        assert!(
            coord_turn_text(&client, "coord-final-a").is_empty(),
            "blocked settlement must not wake the parent coordinator"
        );

        // 2. The reverse race: an observed `cancelled` settlement is not flipped to
        //    `failed` by a late failure for the same attempt.
        seed(
            "asgn-final-cancelled",
            "coord-final-b",
            "worker-final-b",
            json!({
                "status": "cancelled",
                "attempt_id": "att-final-2",
                "settled_attempt_id": "att-final-2",
                "parent_notified_status": "cancelled",
                "parent_notified_attempt_id": "att-final-2",
            }),
        );
        let (_, _, cancelled_ver) = find_assignment(&client, OWNER_ID, "asgn-final-cancelled")
            .unwrap()
            .unwrap();
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-final-b",
            Some("att-final-2"),
            &scope("asgn-final-cancelled", "coord-final-b"),
            "failed",
            "",
            Some("quota_exhausted"),
            &data_root.0,
            None,
        );
        let recorded = proxy.take_recorded();
        assert!(
            !recorded
                .iter()
                .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
            "a late failure must not overwrite a settled cancellation: {recorded:?}"
        );
        let (_, cancelled_doc, cancelled_ver_after) =
            find_assignment(&client, OWNER_ID, "asgn-final-cancelled")
                .unwrap()
                .unwrap();
        assert_eq!(
            cancelled_doc["status"],
            json!("cancelled"),
            "{cancelled_doc}"
        );
        assert_eq!(
            cancelled_doc["settled_attempt_id"],
            json!("att-final-2"),
            "{cancelled_doc}"
        );
        assert!(
            cancelled_doc.get("error_detail").is_none(),
            "{cancelled_doc}"
        );
        assert_eq!(
            cancelled_ver_after, cancelled_ver,
            "record must not be rewritten"
        );
        assert!(coord_turn_text(&client, "coord-final-b").is_empty());

        // 3. An observed completion is not flipped to failed/cancelled either.
        seed(
            "asgn-final-completed",
            "coord-final-c",
            "worker-final-c",
            json!({
                "status": "completed",
                "attempt_id": "att-final-3",
                "settled_attempt_id": "att-final-3",
                "final_answer": "delivered",
                "parent_notified_status": "completed",
                "parent_notified_attempt_id": "att-final-3",
            }),
        );
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-final-c",
            Some("att-final-3"),
            &scope("asgn-final-completed", "coord-final-c"),
            "cancelled",
            "",
            Some("planned_restart"),
            &data_root.0,
            None,
        );
        let recorded = proxy.take_recorded();
        assert!(
            !recorded
                .iter()
                .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
            "a late cancellation must not overwrite a settled completion: {recorded:?}"
        );
        let (_, completed_doc, _) = find_assignment(&client, OWNER_ID, "asgn-final-completed")
            .unwrap()
            .unwrap();
        assert_eq!(
            completed_doc["status"],
            json!("completed"),
            "{completed_doc}"
        );
        assert_eq!(
            completed_doc["final_answer"],
            json!("delivered"),
            "{completed_doc}"
        );
        assert!(coord_turn_text(&client, "coord-final-c").is_empty());

        // 4. An orphan reconciliation fallback (`orphaned_no_live_worker`) is an
        //    inference, not an observed outcome: a late observed completion for the
        //    same attempt supersedes it, clears the stale error code and notifies
        //    the parent once with the real delivery.
        seed(
            "asgn-final-orphan",
            "coord-final-d",
            "worker-final-d",
            json!({
                "status": "failed",
                "attempt_id": "att-final-4",
                "settled_attempt_id": "att-final-4",
                "error_detail": "orphaned_no_live_worker",
                "parent_notified_status": "failed",
                "parent_notified_attempt_id": "att-final-4",
            }),
        );
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-final-d",
            Some("att-final-4"),
            &scope("asgn-final-orphan", "coord-final-d"),
            "completed",
            "real deliverable",
            None,
            &data_root.0,
            None,
        );
        let (_, orphan_doc, _) = find_assignment(&client, OWNER_ID, "asgn-final-orphan")
            .unwrap()
            .unwrap();
        assert_eq!(orphan_doc["status"], json!("completed"), "{orphan_doc}");
        assert!(
            orphan_doc.get("error_detail").is_none(),
            "an observed completion must clear the orphan-inferred error: {orphan_doc}"
        );
        assert_eq!(
            orphan_doc["final_answer"],
            json!("real deliverable"),
            "{orphan_doc}"
        );
        assert_eq!(
            orphan_doc["parent_notified_status"],
            json!("completed"),
            "{orphan_doc}"
        );
        let orphan_wake = coord_turn_text(&client, "coord-final-d");
        assert!(
            orphan_wake.contains("status=completed") && orphan_wake.contains("real deliverable"),
            "observed completion must notify the parent once: {orphan_wake}"
        );
    }

    #[test]
    fn settle_delegated_worker_attempt_blocks_stale_attempt_on_terminal_and_allows_rework() {
        let db = IsolatedDb::start("settle-stale-guard");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("settle-stale-guard-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-stale", &proj_str, "project_coordinator_l1");

        let make_scope = |aid: &str| {
            json!({
                "assignmentId": aid,
                "parentConversationId": "coord-stale",
                "projectPath": proj_str,
                "workspace": proj_str,
                "title": aid,
            })
        };

        // 1. Already-terminal & notified `completed` and `failed` rows settled by `att-succ`
        //    must reject a stale `att-old` settlement without clearing `parent_notified_*` or waking.
        for (aid, status, err_detail) in [
            ("asgn-done-succ", "completed", None),
            ("asgn-fail-succ", "failed", Some("provider_timeout")),
        ] {
            let mut row = json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "parent_conversation_id": "coord-stale",
                "worker_conversation_id": format!("worker-{aid}"),
                "project_path": proj_str,
                "workspace": proj_str,
                "title": aid,
                "status": status,
                "attempt_id": "att-succ",
                "settled_attempt_id": "att-succ",
                "parent_notified_status": status,
                "parent_notified_attempt_id": "att-succ",
                "final_answer": "successor result",
            });
            if let Some(err) = err_detail {
                row["error_detail"] = json!(err);
            }
            seed_assignment(&client, &worker_assignment_key(OWNER_ID, aid), row);
            let (_, _, ver_before) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
            proxy.take_recorded();

            settle_delegated_worker_attempt(
                &client,
                OWNER_ID,
                &format!("worker-{aid}"),
                Some("att-old"),
                &make_scope(aid),
                "cancelled",
                "",
                Some("planned_restart"),
                &data_root.0,
                None,
            );

            let recorded = proxy.take_recorded();
            assert!(
                !recorded
                    .iter()
                    .any(|(op, _)| op == "record.put" || op == "turn.create_pair"),
                "{aid}: stale settle must not write or wake: {recorded:?}"
            );
            let (_, doc, ver_after) = find_assignment(&client, OWNER_ID, aid).unwrap().unwrap();
            assert_eq!(doc["status"], json!(status), "{aid}: {doc}");
            assert_eq!(doc["settled_attempt_id"], json!("att-succ"), "{aid}: {doc}");
            assert_eq!(doc["parent_notified_status"], json!(status), "{aid}: {doc}");
            assert_eq!(
                doc["parent_notified_attempt_id"],
                json!("att-succ"),
                "{aid}: {doc}"
            );
            assert_eq!(
                doc["final_answer"],
                json!("successor result"),
                "{aid}: {doc}"
            );
            assert_eq!(ver_after, ver_before, "{aid}");
        }

        // 2. Coordinator-cancelled terminal row (`settled_attempt_id` absent, `attempt_id = att-succ`)
        //    must reject a stale `att-old` settlement.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-cancel-succ"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-cancel-succ",
                "parent_conversation_id": "coord-stale",
                "worker_conversation_id": "worker-cancel-succ",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "cancelled",
                "attempt_id": "att-succ",
            }),
        );
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-cancel-succ",
            Some("att-old"),
            &make_scope("asgn-cancel-succ"),
            "failed",
            "",
            Some("stale"),
            &data_root.0,
            None,
        );
        assert!(!proxy
            .take_recorded()
            .iter()
            .any(|(op, _)| op == "record.put" || op == "turn.create_pair"));
        assert_eq!(
            find_assignment(&client, OWNER_ID, "asgn-cancel-succ")
                .unwrap()
                .unwrap()
                .1["status"],
            json!("cancelled")
        );

        // 3. Successor settled BEFORE handoff updated `attempt_id` (`attempt_id = att-old`,
        //    `settled_attempt_id = att-succ`, wake still unacknowledged): stale `att-old` is
        //    blocked, while `att-succ` can still retry its pending parent wake.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-race-succ"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-race-succ",
                "parent_conversation_id": "coord-stale",
                "worker_conversation_id": "worker-race-succ",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "failed",
                "attempt_id": "att-old",
                "settled_attempt_id": "att-succ",
                "error_detail": "succ_err",
            }),
        );
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-race-succ",
            Some("att-old"),
            &make_scope("asgn-race-succ"),
            "cancelled",
            "",
            Some("planned_restart"),
            &data_root.0,
            None,
        );
        assert!(!proxy
            .take_recorded()
            .iter()
            .any(|(op, _)| op == "record.put" || op == "turn.create_pair"));

        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-race-succ",
            Some("att-succ"),
            &make_scope("asgn-race-succ"),
            "failed",
            "",
            Some("succ_err"),
            &data_root.0,
            None,
        );
        let (_, race_doc, _) = find_assignment(&client, OWNER_ID, "asgn-race-succ")
            .unwrap()
            .unwrap();
        assert_eq!(race_doc["status"], json!("failed"));
        assert_eq!(race_doc["settled_attempt_id"], json!("att-succ"));
        assert_eq!(race_doc["parent_notified_status"], json!("failed"));
        assert_eq!(race_doc["parent_notified_attempt_id"], json!("att-succ"));

        // 4. Rework (`status = "running"` with fresh `attempt_id`) settles normally.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-rework"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-rework",
                "parent_conversation_id": "coord-stale",
                "worker_conversation_id": "worker-rework",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "running",
                "attempt_id": "att-rework-2",
            }),
        );
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-rework",
            Some("att-rework-2"),
            &make_scope("asgn-rework"),
            "completed",
            "rework done",
            None,
            &data_root.0,
            None,
        );
        let (_, rework_doc, _) = find_assignment(&client, OWNER_ID, "asgn-rework")
            .unwrap()
            .unwrap();
        assert_eq!(rework_doc["status"], json!("completed"));
        assert_eq!(rework_doc["settled_attempt_id"], json!("att-rework-2"));
        assert_eq!(rework_doc["parent_notified_status"], json!("completed"));

        // 5. Legacy row with no `attempt_id` and `worker_attempt_id == None` settles normally.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-legacy-none"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-legacy-none",
                "parent_conversation_id": "coord-stale",
                "worker_conversation_id": "worker-legacy-none",
                "project_path": proj_str,
                "workspace": proj_str,
                "status": "running",
                "attempt_id": "",
            }),
        );
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-legacy-none",
            None,
            &make_scope("asgn-legacy-none"),
            "failed",
            "",
            Some("orphaned_no_live_worker"),
            &data_root.0,
            None,
        );
        let (_, legacy_doc, _) = find_assignment(&client, OWNER_ID, "asgn-legacy-none")
            .unwrap()
            .unwrap();
        assert_eq!(legacy_doc["status"], json!("failed"));
        assert_eq!(legacy_doc["settled_attempt_id"], json!("initial"));
    }

    #[test]
    fn record_delegated_worker_restart_handoff_command_id_matches_receipt_contract() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, limit);

        let a = worker_restart_handoff_command_id(7, "asgn-1", "att-2");
        let a_repeat = worker_restart_handoff_command_id(7, "asgn-1", "att-2");
        assert_eq!(
            a, a_repeat,
            "command_id must be deterministic without timestamps"
        );
        assert!(a.starts_with("worker-restart-handoff:asgn-1:att-2:"));
        assert_ne!(
            a,
            worker_restart_handoff_command_id(8, "asgn-1", "att-2"),
            "distinct owners must not collide"
        );
        assert_ne!(
            worker_restart_handoff_command_id(7, "a:b", "c"),
            worker_restart_handoff_command_id(7, "a", "b:c"),
            "delimiter-shifted components must not collide"
        );

        // Exact 200-byte vs 201-byte UTF-8 boundary.
        let overhead = "worker-restart-handoff:a::".len() + 16;
        let exact_succ = "x".repeat(limit - overhead);
        let at_limit = worker_restart_handoff_command_id(7, "a", &exact_succ);
        assert_eq!(at_limit.len(), limit);
        assert!(at_limit.starts_with(&format!("worker-restart-handoff:a:{exact_succ}:")));
        let over_succ = "x".repeat(limit - overhead + 1);
        let over_limit = worker_restart_handoff_command_id(7, "a", &over_succ);
        assert!(over_limit.len() <= limit);
        let over_hex = over_limit
            .strip_prefix("worker-restart-handoff:7:")
            .unwrap_or_else(|| panic!("expected fallback at 201 bytes, got {over_limit}"));
        assert_eq!(over_hex.len(), 64);

        // Multibyte UTF-8 (>200 bytes even with <200 chars), ASCII control bytes, and u64::MAX.
        let utf8_id = "测".repeat(80);
        for bad in [
            utf8_id.as_str(),
            "id\0nul",
            "id\rcr",
            "id\nlf",
            "id\ttab",
            "id\x7fdel",
        ] {
            for (aid, succ) in [(bad, "att-1"), ("asgn-1", bad)] {
                let fb = worker_restart_handoff_command_id(u64::MAX, aid, succ);
                assert!(fb.len() <= limit, "{bad:?}: {fb}");
                assert!(!fb.bytes().any(|b| b.is_ascii_control()), "{bad:?}: {fb:?}");
                let prefix = format!("worker-restart-handoff:{}:", u64::MAX);
                let hex_part = fb
                    .strip_prefix(&prefix)
                    .unwrap_or_else(|| panic!("{bad:?}: expected fallback, got {fb}"));
                assert_eq!(hex_part.len(), 64);
                assert!(hex_part
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            }
        }
    }

    #[test]
    fn supervisor_restart_status_line_stops_at_header_cap_and_handles_split_utf8() {
        use super::super::read_supervisor_restart_status_line;
        use std::io::Read;
        use tofu_core_utils::network_auth::sync_http::MAX_HEADER_BYTES;

        struct CountingReader {
            data: Vec<u8>,
            pos: usize,
            read_bytes: usize,
        }

        impl CountingReader {
            fn new(data: Vec<u8>) -> Self {
                Self {
                    data,
                    pos: 0,
                    read_bytes: 0,
                }
            }
        }

        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let rem = &self.data[self.pos..];
                let n = rem.len().min(buf.len());
                buf[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                self.read_bytes += n;
                Ok(n)
            }
        }

        // Normal short response.
        let mut short =
            CountingReader::new(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec());
        assert_eq!(
            read_supervisor_restart_status_line(&mut short),
            "HTTP/1.1 200 OK"
        );

        // Oversized response stops at MAX_HEADER_BYTES while preserving status line.
        let mut oversized_data = b"HTTP/1.1 202 Accepted\r\n\r\n".to_vec();
        oversized_data.resize(MAX_HEADER_BYTES * 4, b'x');
        let mut oversized = CountingReader::new(oversized_data);
        assert_eq!(
            read_supervisor_restart_status_line(&mut oversized),
            "HTTP/1.1 202 Accepted"
        );
        assert_eq!(oversized.read_bytes, MAX_HEADER_BYTES);

        // Multi-byte UTF-8 character straddling MAX_HEADER_BYTES does not drop the status line.
        let mut split_utf8_data = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        split_utf8_data.resize(MAX_HEADER_BYTES - 1, b'a');
        split_utf8_data.extend_from_slice("中".as_bytes());
        split_utf8_data.extend_from_slice(b"tail");
        let mut split_utf8 = CountingReader::new(split_utf8_data);
        assert_eq!(
            read_supervisor_restart_status_line(&mut split_utf8),
            "HTTP/1.1 200 OK"
        );
        assert_eq!(split_utf8.read_bytes, MAX_HEADER_BYTES);

        // Trailing truncated UTF-8 within cap also preserves the status line.
        let mut truncated_utf8_data = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        truncated_utf8_data.push(0xE4);
        let mut truncated_utf8 = CountingReader::new(truncated_utf8_data);
        assert_eq!(
            read_supervisor_restart_status_line(&mut truncated_utf8),
            "HTTP/1.1 200 OK"
        );
    }

    #[test]
    fn empty_worker_settlement_marks_assignment_and_guides_coordinator() {
        let db = IsolatedDb::start("empty-settle");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("empty-settle-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        for coord in ["coord-empty-a", "coord-empty-b", "coord-empty-c"] {
            create_conv(&client, coord, &proj_str, "project_coordinator_l1");
        }
        for (aid, coord, worker, attempt, title) in [
            (
                "asgn-empty-a",
                "coord-empty-a",
                "worker-empty-a",
                "att-ea",
                "Empty A",
            ),
            (
                "asgn-full-b",
                "coord-empty-b",
                "worker-full-b",
                "att-fb",
                "Full B",
            ),
            (
                "asgn-empty-c",
                "coord-empty-c",
                "worker-empty-c",
                "att-ec",
                "Empty C",
            ),
        ] {
            let mut doc = json!({
                "owner": OWNER_ID,
                "assignment_id": aid,
                "parent_conversation_id": coord,
                "worker_conversation_id": worker,
                "project_path": proj_str,
                "workspace": proj_str,
                "title": title,
                "status": "running",
                "attempt_id": attempt,
            });
            if aid == "asgn-empty-c" {
                doc["auto_retry_decision"] = json!({
                    "eligible": true,
                    "reason": "empty_settlement_retry_requested",
                    "retry_count": 1,
                });
            }
            seed_assignment(&client, &worker_assignment_key(OWNER_ID, aid), doc);
        }
        let scope_a = json!({
            "assignmentId": "asgn-empty-a",
            "parentConversationId": "coord-empty-a",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Empty A",
        });
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-empty-a",
            Some("att-ea"),
            &scope_a,
            "done",
            "  \n\t ",
            None,
            &data_root.0,
            None,
        );
        let doc_a = find_assignment(&client, OWNER_ID, "asgn-empty-a")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(
            doc_a["status"],
            json!("failed"),
            "empty completion with zero commit/diff must settle as explicit failed: {doc_a}"
        );
        assert_eq!(doc_a["settled_attempt_id"], json!("att-ea"));
        assert_eq!(
            doc_a["settled_empty"],
            json!(true),
            "empty completion must carry explicit settled_empty marker: {doc_a}"
        );
        assert_eq!(
            doc_a["error_detail"],
            json!("worker_empty_settlement"),
            "empty completion must carry explicit error code: {doc_a}"
        );
        assert_eq!(
            doc_a["auto_retry_decision"],
            json!({
                "eligible": true,
                "reason": "empty_settlement_retry_requested",
                "retry_count": 1,
            }),
            "first empty settlement must request automatic retry: {doc_a}"
        );
        assert_eq!(doc_a["auto_retry_requested"], json!(true), "{doc_a}");
        assert_eq!(doc_a["parent_notified"], json!(false), "{doc_a}");
        assert!(doc_a.get("parent_notified_status").is_none(), "{doc_a}");
        let wake_a = coord_turn_text(&client, "coord-empty-a");
        assert!(
            wake_a.is_empty(),
            "first empty settlement must not notify parent: {wake_a}"
        );

        // Idempotency fence: replaying the same settlement emits no duplicate
        // wake and keeps the recorded marker.
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-empty-a",
            Some("att-ea"),
            &scope_a,
            "done",
            "  \n\t ",
            None,
            &data_root.0,
            None,
        );
        assert!(
            proxy
                .take_recorded()
                .iter()
                .all(|(op, _)| op != "turn.create_pair"),
            "duplicate settlement must not wake parent again"
        );
        let doc_a2 = find_assignment(&client, OWNER_ID, "asgn-empty-a")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc_a2["settled_empty"], json!(true));

        // Non-empty completion: unchanged status, no marker, no empty guidance.
        let scope_b = json!({
            "assignmentId": "asgn-full-b",
            "parentConversationId": "coord-empty-b",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Full B",
        });
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-full-b",
            Some("att-fb"),
            &scope_b,
            "completed",
            "delivered the fix",
            None,
            &data_root.0,
            None,
        );
        let doc_b = find_assignment(&client, OWNER_ID, "asgn-full-b")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc_b["status"], json!("completed"));
        assert!(doc_b.get("settled_empty").is_none(), "{doc_b}");
        assert_eq!(
            doc_b["auto_retry_decision"],
            json!({
                "eligible": false,
                "reason": "valid_completion",
                "retry_count": 0,
            }),
            "{doc_b}"
        );
        let wake_b = coord_turn_text(&client, "coord-empty-b");
        assert!(wake_b.contains("delivered the fix"), "{wake_b}");
        assert!(
            !wake_b.contains("ended with an empty result"),
            "non-empty settlement must not carry empty guidance: {wake_b}"
        );

        // Crash/retry sweep path: the durable marker reproduces the guidance.
        let scope_c = json!({
            "assignmentId": "asgn-empty-c",
            "parentConversationId": "coord-empty-c",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Empty C",
        });
        proxy.set_fail_op(Some("turn.create_pair"));
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-empty-c",
            Some("att-ec"),
            &scope_c,
            "completed",
            "",
            None,
            &data_root.0,
            None,
        );
        let doc_c = find_assignment(&client, OWNER_ID, "asgn-empty-c")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc_c["status"], json!("failed"));
        assert_eq!(doc_c["settled_empty"], json!(true));
        assert_eq!(doc_c["error_detail"], json!("worker_empty_settlement"));
        assert_eq!(
            doc_c["auto_retry_decision"],
            json!({
                "eligible": false,
                "reason": "retry_attempt_also_empty",
                "retry_count": 1,
            }),
            "{doc_c}"
        );
        assert_eq!(doc_c["auto_retry_requested"], json!(false));
        assert!(doc_c.get("parent_notified_status").is_none(), "{doc_c}");
        proxy.set_fail_op(None);
        assert_eq!(
            reconcile_orphaned_delegated_workers(&client, OWNER_ID, &data_root.0, None),
            1
        );
        let wake_c = coord_turn_text(&client, "coord-empty-c");
        assert!(
            wake_c.contains("ended with an empty result"),
            "sweep wake must carry durable empty guidance: {wake_c}"
        );
    }

    #[test]
    fn empty_completed_settlement_fails_without_final_or_commit_and_keeps_real_delivery_completed()
    {
        let db = IsolatedDb::start("empty-zero-diff");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("empty-zero-diff-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        let git_cli = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&proj)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let base_sha = git_cli(&["rev-parse", "HEAD"]);

        for (aid, coord, worker, attempt) in [
            (
                "asgn-zero-empty",
                "coord-zero",
                "worker-zero-empty",
                "att-zero",
            ),
            (
                "asgn-zero-commit",
                "coord-zero-commit",
                "worker-zero-commit",
                "att-commit",
            ),
            (
                "asgn-empty-final",
                "coord-zero-final",
                "worker-empty-final",
                "att-final",
            ),
        ] {
            create_conv(&client, coord, &proj_str, "project_coordinator_l1");
            seed_assignment(
                &client,
                &worker_assignment_key(OWNER_ID, aid),
                json!({
                    "owner": OWNER_ID,
                    "assignment_id": aid,
                    "parent_conversation_id": coord,
                    "worker_conversation_id": worker,
                    "project_path": proj_str,
                    "workspace": proj_str,
                    "base_commit": base_sha,
                    "title": aid,
                    "status": "running",
                    "attempt_id": attempt,
                }),
            );
        }
        let scope_for = |aid: &str, coord: &str| {
            json!({
                "assignmentId": aid,
                "parentConversationId": coord,
                "projectPath": proj_str,
                "workspace": proj_str,
                "baseCommit": base_sha,
                "title": aid,
            })
        };

        // 1. Completed + empty final + zero commit/diff (HEAD == base, empty
        //    diff stat) settles explicitly `failed`, never silent `completed`.
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-zero-empty",
            Some("att-zero"),
            &scope_for("asgn-zero-empty", "coord-zero"),
            "completed",
            "  \n\t ",
            None,
            &data_root.0,
            None,
        );
        let doc_zero = find_assignment(&client, OWNER_ID, "asgn-zero-empty")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc_zero["status"], json!("failed"), "{doc_zero}");
        assert_eq!(
            doc_zero["error_detail"],
            json!("worker_empty_settlement"),
            "{doc_zero}"
        );
        assert_eq!(doc_zero["settled_empty"], json!(true), "{doc_zero}");
        assert_eq!(
            doc_zero["auto_retry_decision"],
            json!({
                "eligible": true,
                "reason": "empty_settlement_retry_requested",
                "retry_count": 1,
            }),
            "{doc_zero}"
        );
        assert_eq!(doc_zero["auto_retry_requested"], json!(true), "{doc_zero}");
        assert_eq!(doc_zero["parent_notified"], json!(false), "{doc_zero}");
        assert_eq!(doc_zero["head_commit"], json!(base_sha), "{doc_zero}");
        assert!(
            doc_zero["final_answer"]
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty(),
            "empty final must stay blank: {doc_zero}"
        );
        let wake_zero = coord_turn_text(&client, "coord-zero");
        assert!(
            wake_zero.is_empty(),
            "first empty settlement must stay silent while retry is requested: {wake_zero}"
        );

        // 2. Empty final WITH a new commit beyond base stays `completed`.
        std::fs::write(proj.join("worker-change.txt"), "real change\n").unwrap();
        git_cli(&["add", "worker-change.txt"]);
        git_cli(&["commit", "-m", "worker change"]);
        let head_after_commit = git_cli(&["rev-parse", "HEAD"]);
        assert_ne!(head_after_commit, base_sha);
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-zero-commit",
            Some("att-commit"),
            &scope_for("asgn-zero-commit", "coord-zero-commit"),
            "completed",
            "",
            None,
            &data_root.0,
            None,
        );
        let doc_commit = find_assignment(&client, OWNER_ID, "asgn-zero-commit")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc_commit["status"], json!("completed"), "{doc_commit}");
        assert!(doc_commit.get("settled_empty").is_none(), "{doc_commit}");
        assert!(doc_commit.get("error_detail").is_none(), "{doc_commit}");
        assert_eq!(
            doc_commit["auto_retry_decision"],
            json!({
                "eligible": false,
                "reason": "valid_completion",
                "retry_count": 0,
            }),
            "{doc_commit}"
        );
        assert_eq!(doc_commit["head_commit"], json!(head_after_commit));
        let wake_commit = coord_turn_text(&client, "coord-zero-commit");
        assert!(wake_commit.contains("status=completed"), "{wake_commit}");

        // 3. Non-empty final with zero diff also stays `completed`.
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-empty-final",
            Some("att-final"),
            &scope_for("asgn-empty-final", "coord-zero-final"),
            "completed",
            "delivered the fix",
            None,
            &data_root.0,
            None,
        );
        let doc_final = find_assignment(&client, OWNER_ID, "asgn-empty-final")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc_final["status"], json!("completed"), "{doc_final}");
        assert!(doc_final.get("settled_empty").is_none(), "{doc_final}");
        assert!(doc_final.get("error_detail").is_none(), "{doc_final}");
        assert_eq!(
            doc_final["auto_retry_decision"],
            json!({
                "eligible": false,
                "reason": "valid_completion",
                "retry_count": 0,
            }),
            "{doc_final}"
        );
        let wake_final = coord_turn_text(&client, "coord-zero-final");
        assert!(wake_final.contains("status=completed"), "{wake_final}");
        assert!(wake_final.contains("delivered the fix"), "{wake_final}");
    }

    #[test]
    fn empty_settlement_auto_retry_decision_is_silent_first_and_notifies_once_second() {
        let db = IsolatedDb::start("empty-retry-decision");
        let proxy = FaultProxy::start(db.port);
        let client = proxy.client();
        let data_root = ScratchDir::new("empty-retry-decision-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        for coord in ["coord-rd-empty", "coord-rd-valid"] {
            create_conv(&client, coord, &proj_str, "project_coordinator_l1");
        }
        create_conv(&client, "worker-rd-empty", &proj_str, "task_worker_l2");
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-rd-empty"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-rd-empty",
                "parent_conversation_id": "coord-rd-empty",
                "worker_conversation_id": "worker-rd-empty",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Auto retry decision",
                "status": "running",
                "attempt_id": "att-rd-1",
            }),
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-rd-valid"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-rd-valid",
                "parent_conversation_id": "coord-rd-valid",
                "worker_conversation_id": "worker-rd-valid",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Valid completion",
                "status": "running",
                "attempt_id": "att-rv-1",
            }),
        );
        let scope_empty = json!({
            "assignmentId": "asgn-rd-empty",
            "parentConversationId": "coord-rd-empty",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Auto retry decision",
        });

        // First empty settlement: eligible=true, retry requested, NO parent notice.
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-rd-empty",
            Some("att-rd-1"),
            &scope_empty,
            "completed",
            "",
            None,
            &data_root.0,
            None,
        );
        let first = find_assignment(&client, OWNER_ID, "asgn-rd-empty")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(first["status"], json!("failed"), "{first}");
        assert_eq!(first["error_detail"], json!("worker_empty_settlement"));
        assert_eq!(first["settled_empty"], json!(true));
        assert_eq!(
            first["auto_retry_decision"],
            json!({
                "eligible": true,
                "reason": "empty_settlement_retry_requested",
                "retry_count": 1,
            }),
            "{first}"
        );
        assert_eq!(first["auto_retry_requested"], json!(true), "{first}");
        assert_eq!(first["parent_notified"], json!(false), "{first}");
        assert!(first.get("parent_notified_status").is_none(), "{first}");
        assert!(
            coord_turn_text(&client, "coord-rd-empty").is_empty(),
            "first empty settlement must not notify parent"
        );
        // Simulate the retried Worker attempt being launched under a new attempt id.
        let (key, mut doc, ver) = find_assignment(&client, OWNER_ID, "asgn-rd-empty")
            .unwrap()
            .unwrap();
        doc["status"] = json!("running");
        doc["attempt_id"] = json!("att-rd-2");
        if let Some(obj) = doc.as_object_mut() {
            obj.remove("settled_attempt_id");
            obj.remove("settled_empty");
        }
        record_put(
            &client,
            OWNER_ID,
            WORKER_ASSIGNMENT_NAMESPACE,
            &key,
            doc,
            ver,
            "test-advance-empty-retry-attempt",
        )
        .expect("advance retry attempt");

        // Second empty settlement: eligible=false, keeps explicit failure, notifies once.
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-rd-empty",
            Some("att-rd-2"),
            &scope_empty,
            "completed",
            "",
            None,
            &data_root.0,
            None,
        );
        let second = find_assignment(&client, OWNER_ID, "asgn-rd-empty")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(second["status"], json!("failed"), "{second}");
        assert_eq!(second["error_detail"], json!("worker_empty_settlement"));
        assert_eq!(second["settled_empty"], json!(true));
        assert_eq!(
            second["auto_retry_decision"],
            json!({
                "eligible": false,
                "reason": "retry_attempt_also_empty",
                "retry_count": 1,
            }),
            "{second}"
        );
        assert_eq!(second["auto_retry_requested"], json!(false), "{second}");
        assert_eq!(second["parent_notified"], json!(true), "{second}");
        assert_eq!(second["parent_notified_status"], json!("failed"));
        assert_eq!(second["parent_notified_attempt_id"], json!("att-rd-2"));
        let wake = coord_turn_text(&client, "coord-rd-empty");
        assert_eq!(
            wake.matches("[Worker Settlement Notice").count(),
            1,
            "second empty settlement must notify exactly once: {wake}"
        );
        assert!(wake.contains("status=failed"), "{wake}");
        // No worker redispatch turn/queue row was created by either settlement.
        let worker_turns = client
            .query(
                "turn.list",
                json!({"conversation_id": "worker-rd-empty", "user_id": OWNER_ID}).as_object(),
                None,
                None,
            )
            .expect("worker turns");
        assert!(
            worker_turns.as_array().is_none_or(|rows| rows.is_empty()),
            "empty settlement decision must not redispatch worker yet: {worker_turns}"
        );

        // Replaying the second attempt emits no further parent notice.
        proxy.take_recorded();
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-rd-empty",
            Some("att-rd-2"),
            &scope_empty,
            "completed",
            "",
            None,
            &data_root.0,
            None,
        );
        assert!(
            proxy
                .take_recorded()
                .iter()
                .all(|(op, _)| op != "turn.create_pair"),
            "replayed second empty settlement must not notify again"
        );

        // Valid completion: completed, eligible=false, never retried.
        let scope_valid = json!({
            "assignmentId": "asgn-rd-valid",
            "parentConversationId": "coord-rd-valid",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Valid completion",
        });
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-rd-valid",
            Some("att-rv-1"),
            &scope_valid,
            "completed",
            "delivered",
            None,
            &data_root.0,
            None,
        );
        let valid = find_assignment(&client, OWNER_ID, "asgn-rd-valid")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(valid["status"], json!("completed"), "{valid}");
        assert_eq!(
            valid["auto_retry_decision"],
            json!({
                "eligible": false,
                "reason": "valid_completion",
                "retry_count": 0,
            }),
            "{valid}"
        );
        assert_eq!(valid["auto_retry_requested"], json!(false), "{valid}");
        assert!(valid.get("settled_empty").is_none(), "{valid}");
        let valid_wake = coord_turn_text(&client, "coord-rd-valid");
        assert!(valid_wake.contains("status=completed"), "{valid_wake}");
    }

    #[test]
    fn dispatch_project_assignment_redispatches_after_completion_without_reused_command_id() {
        let db = IsolatedDb::start("redispatch");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("redispatch-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-redispatch",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(&client, "worker-redispatch", &proj_str, "task_worker_l2");
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-redispatch-1"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-redispatch-1",
                "parent_conversation_id": "coord-redispatch",
                "worker_conversation_id": "worker-redispatch",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Redispatch regression",
                "status": "pending",
                "attempt_id": "",
                "turn_id": "",
            }),
        );
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-redispatch",
            task_id: "task-coord-redispatch",
            turn_id: "turn-coord-redispatch",
            call_id: "call-redispatch",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let scope = json!({
            "assignmentId": "asgn-redispatch-1",
            "parentConversationId": "coord-redispatch",
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Redispatch regression",
        });

        let first = tool_json_output(
            tool_dispatch_project_assignment(
                &cc,
                &json!({"assignment_id": "asgn-redispatch-1", "instruction": "first instruction"}),
            ),
            "first dispatch",
        );
        assert_eq!(first["ok"], json!(true), "{first}");
        assert_eq!(first["delivery"], json!("turn"), "{first}");
        let a1 = first["attempt_id"].as_str().expect("attempt a1").to_owned();
        let doc1 = find_assignment(&client, OWNER_ID, "asgn-redispatch-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc1["status"], json!("running"));
        assert_eq!(doc1["attempt_id"], json!(a1));
        let turn1 = doc1["turn_id"].as_str().expect("turn1").to_owned();
        complete_enqueued_worker_turn(
            &client,
            "worker-redispatch",
            &turn1,
            &a1,
            "first deliverable",
            "rd1",
        );
        // Settle the completed attempt; keep the Coordinator wake from enqueuing
        // an unrelated worker job that `claim_next` would pick up first.
        proxy.set_fail_op(Some("turn.create_pair"));
        settle_delegated_worker_attempt(
            &client,
            OWNER_ID,
            "worker-redispatch",
            Some(&a1),
            &scope,
            "completed",
            "first deliverable",
            None,
            &data_root.0,
            None,
        );
        proxy.set_fail_op(None);
        let settled = find_assignment(&client, OWNER_ID, "asgn-redispatch-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(settled["status"], json!("completed"));
        assert_eq!(settled["settled_attempt_id"], json!(a1));

        // Re-dispatch after completion with a new instruction: fresh command id,
        // new attempt, no reused-command-id refusal.
        let second = tool_json_output(
            tool_dispatch_project_assignment(
                &cc,
                &json!({"assignment_id": "asgn-redispatch-1", "instruction": "second instruction: finish remaining work"}),
            ),
            "second dispatch",
        );
        assert_eq!(second["ok"], json!(true), "{second}");
        assert_eq!(second["delivery"], json!("turn"), "{second}");
        let a2 = second["attempt_id"]
            .as_str()
            .expect("attempt a2")
            .to_owned();
        assert_ne!(a2, a1);
        let doc2 = find_assignment(&client, OWNER_ID, "asgn-redispatch-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc2["status"], json!("running"));
        assert_eq!(doc2["attempt_id"], json!(a2));
        assert!(doc2.get("settled_attempt_id").is_none(), "{doc2}");
        assert!(doc2.get("settled_empty").is_none(), "{doc2}");
        let turn2 = doc2["turn_id"].as_str().expect("turn2").to_owned();
        // The new attempt actually runs: claim/start under the new attempt id.
        let (task2, fence2) = start_enqueued_worker_attempt(&client, &a2, "rd2");

        // Steering a live attempt still steers that attempt instead of enqueueing a new turn.
        let steered = tool_json_output(
            tool_dispatch_project_assignment(
                &cc,
                &json!({"assignment_id": "asgn-redispatch-1", "instruction": "steer: focus on the failing test"}),
            ),
            "steer dispatch",
        );
        assert_eq!(steered["ok"], json!(true), "{steered}");
        assert_eq!(steered["delivery"], json!("steered"), "{steered}");
        assert_eq!(steered["attempt_id"], json!(a2), "{steered}");
        let doc3 = find_assignment(&client, OWNER_ID, "asgn-redispatch-1")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc3["status"], json!("running"));
        assert_eq!(doc3["attempt_id"], json!(a2));
        finish_worker_attempt(
            &client,
            "worker-redispatch",
            &turn2,
            &a2,
            &task2,
            fence2,
            "second deliverable",
            "rd2",
        );
    }
    #[test]
    fn completion_gate_refuses_unverified_rows_and_review_accept_without_evidence() {
        let db = IsolatedDb::start("completion-gate");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("completion-gate-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        let coord = "coord-completion-gate";
        create_conv(&client, coord, &proj_str, "project_coordinator_l1");
        create_conv(
            &client,
            "worker-completion-gate",
            &proj_str,
            "task_worker_l2",
        );
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: coord,
            task_id: "task-completion-gate",
            turn_id: "turn-completion-gate",
            call_id: "call-completion-gate",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };

        // Board: one open row and one completed row without evidence.
        let quoted = serde_json::to_string(&proj_str).unwrap();
        let head_key = format!(
            "{}:{}",
            OWNER_ID,
            super::super::sha256_hex(quoted.as_bytes())
        );
        let ns = tofu_contracts::coordinator_board::namespace();
        let first = record_put(
            &client,
            OWNER_ID,
            ns,
            &head_key,
            json!({
                "scope": {
                    "owner": OWNER_ID,
                    "projectPath": proj_str,
                    "coordinatorId": coord,
                    "bindingRevision": 1
                },
                "board": {
                    "summary": "Completion gate test",
                    "tasks": [
                        {"title": "Open row", "status": "in_progress", "progress": "working"},
                        {"title": "Completed without proof", "status": "completed"}
                    ]
                }
            }),
            None,
            "seed-completion-gate-board",
        )
        .expect("seed board");
        let crate::engine::types::ToolRun::Finished { output, is_error } =
            super::super::tool_finish_project_request(
                &cc,
                &json!({"outcome": "complete", "summary": "done"}),
            )
        else {
            panic!("expected finished tool output");
        };
        assert!(
            is_error,
            "unverified board finish must be refused: {output}"
        );
        let refusal: Value = serde_json::from_str(&output).expect("refusal json");
        assert_eq!(
            refusal["error"],
            json!("completion_evidence_missing"),
            "{refusal}"
        );
        assert!(
            refusal["detail"]
                .as_str()
                .unwrap_or("")
                .contains("Open row")
                && refusal["detail"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Completed without proof"),
            "typed refusal must name the offending rows: {refusal}"
        );
        assert_eq!(refusal["incomplete_tasks"][0]["title"], json!("Open row"));
        assert_eq!(
            refusal["missing_evidence"][0]["title"],
            json!("Completed without proof")
        );

        // An explicit owner override finishes, and records the bypassed gaps for review.
        let crate::engine::types::ToolRun::Finished { output, is_error } =
            super::super::tool_finish_project_request(
                &cc,
                &json!({
                    "outcome": "complete",
                    "summary": "done with explicit override",
                    "override_reason": "owner accepted remaining documentation risk in writing"
                }),
            )
        else {
            panic!("expected finished tool output");
        };
        assert!(
            !is_error,
            "explicit override must record instead of refusing: {output}"
        );
        let overridden: Value = serde_json::from_str(&output).expect("override finish json");
        assert_eq!(overridden["ok"], json!(true), "{overridden}");
        assert_eq!(
            overridden["record"]["override"]["reason"],
            json!("owner accepted remaining documentation risk in writing"),
            "{overridden}"
        );
        assert_eq!(
            overridden["record"]["override"]["incomplete_tasks"][0]["title"],
            json!("Open row"),
            "{overridden}"
        );

        // Valid evidence on every completed row passes with no override.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let version = first["version"].as_u64();
        record_put(
            &client,
            OWNER_ID,
            ns,
            &head_key,
            json!({
                "scope": {
                    "owner": OWNER_ID,
                    "projectPath": proj_str,
                    "coordinatorId": coord,
                    "bindingRevision": 1
                },
                "board": {
                    "summary": "Completion gate test",
                    "tasks": [
                        {"title": "Open row", "status": "completed", "evidence": "src/lib.rs + cargo test --lib passed"},
                        {"title": "Completed without proof", "status": "completed", "reason": "verified-free: documentation-only report"}
                    ]
                }
            }),
            version,
            "seed-completion-gate-board-valid",
        )
        .expect("update board with valid evidence");
        let crate::engine::types::ToolRun::Finished { output, is_error } =
            super::super::tool_finish_project_request(
                &cc,
                &json!({"outcome": "complete", "summary": "done"}),
            )
        else {
            panic!("expected finished tool output");
        };
        assert!(!is_error, "valid evidence must pass finish: {output}");
        let ok: Value = serde_json::from_str(&output).expect("finish json");
        assert_eq!(ok["ok"], json!(true), "{ok}");
        assert_eq!(ok["record"]["override"], Value::Null, "{ok}");

        // Review accept without diff/evidence/no-change is refused.
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-no-evidence"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-no-evidence",
                "parent_conversation_id": coord,
                "worker_conversation_id": "worker-completion-gate",
                "project_path": proj_str,
                "workspace": "",
                "branch": "worker/asgn-no-evidence",
                "base_commit": "0000000000000000000000000000000000000000",
                "title": "No evidence",
                "status": "completed"
            }),
        );
        let crate::engine::types::ToolRun::Finished { output, is_error } =
            super::super::tool_review_project_work(
                &cc,
                &json!({"assignment_id": "asgn-no-evidence", "action": "accept"}),
            )
        else {
            panic!("expected finished tool output");
        };
        assert!(
            is_error,
            "accept without evidence must be refused: {output}"
        );
        let refusal: Value = serde_json::from_str(&output).expect("review refusal json");
        assert_eq!(
            refusal["error"],
            json!("accept_evidence_missing"),
            "{refusal}"
        );

        // Recorded no-change reason passes and is stored for review.
        let crate::engine::types::ToolRun::Finished { output, is_error } =
            super::super::tool_review_project_work(
                &cc,
                &json!({
                    "assignment_id": "asgn-no-evidence",
                    "action": "accept",
                    "no_change_reason": "read-only audit; no source changes required"
                }),
            )
        else {
            panic!("expected finished tool output");
        };
        assert!(!is_error, "recorded no-change must pass accept: {output}");
        let accepted: Value = serde_json::from_str(&output).expect("review accept json");
        assert_eq!(
            accepted["review_evidence"]["kind"],
            json!("no_change"),
            "{accepted}"
        );
        let doc = find_assignment(&client, OWNER_ID, "asgn-no-evidence")
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(doc["review_status"], json!("accepted"), "{doc}");
        assert_eq!(doc["review_evidence"]["kind"], json!("no_change"), "{doc}");
        assert_eq!(
            doc["review_no_change_reason"],
            json!("read-only audit; no source changes required"),
            "{doc}"
        );
    }

    #[test]
    fn coordinator_board_revival_wakes_once_then_emits_stalled_signal_without_rewake() {
        use crate::engine::tools::coordination_runtime::{
            maybe_revive_coordinator_board, CoordinatorBoardRevivalOutcome, BOARD_REVIVAL_NAMESPACE,
        };
        let db = IsolatedDb::start("board-revival");
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("storage client");
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let data_root = ScratchDir::new("board-revival-data");
        let proj = data_root.0.join("repo");
        std::fs::create_dir_all(&proj).expect("mkdir project");
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-revive", &proj_str, "project_coordinator_l1");
        let binding = record_put(
            &client,
            OWNER_ID,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(OWNER_ID, &proj_str),
            json!({
                "owner": OWNER_ID,
                "user_id": OWNER_ID,
                "projectPath": proj_str,
                "conversationId": "coord-revive",
                "lifecycleState": "active",
                "availability": "available",
            }),
            None,
            "bind-revival",
        )
        .expect("bind coordinator");
        let binding_rev = binding["version"].as_u64().expect("binding version");
        let head_key = tofu_turn_lifecycle::progress::head_key(OWNER_ID as i64, &proj_str);
        record_put(
            &client,
            OWNER_ID,
            tofu_contracts::coordinator_board::namespace(),
            &head_key,
            json!({
                "scope": {
                    "owner": OWNER_ID,
                    "projectPath": proj_str,
                    "coordinatorId": "coord-revive",
                    "bindingRevision": binding_rev,
                },
                "board": {
                    "revision": 1,
                    "updatedAt": 1000,
                    "summary": "One ready task",
                    "tasks": [{
                        "title": "Run the verification suite",
                        "status": "pending",
                        "blocker": {"kind": "next_action", "action": "run tests"},
                    }],
                },
                "taskKeys": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                "historyDelta": [],
            }),
            None,
            "seed-revival-board",
        )
        .expect("seed board");

        // 1. Actionable board + no live Worker/Turn -> exactly one typed continuation.
        let first = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-revive",
            Some(&proj_str),
            Some(&data_root.0),
        );
        match first {
            CoordinatorBoardRevivalOutcome::Enqueued {
                board_revision,
                actionable,
                ..
            } => {
                assert_eq!(board_revision, 1);
                assert_eq!(actionable, 1);
            }
            other => panic!("expected one revival wake, got {other:?}"),
        }
        let turns_after_wake = client
            .query(
                "turn.list",
                json!({"conversation_id": "coord-revive", "user_id": OWNER_ID, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .expect("turn.list after wake");
        let turns = turns_after_wake.as_array().expect("turn array");
        let reply = turns
            .iter()
            .rev()
            .find(|t| t["kind"] == json!("reply"))
            .expect("revival turn");
        let turn_id = reply["turnId"].as_str().expect("turn id").to_owned();
        let attempt_id = reply["currentAttemptId"]
            .as_str()
            .expect("attempt id")
            .to_owned();
        let revival_record = record_get(
            &client,
            OWNER_ID,
            BOARD_REVIVAL_NAMESPACE,
            &format!("{OWNER_ID}:coord-revive:1"),
        )
        .expect("revival record");
        assert_eq!(
            revival_record["value"]["outcome"],
            json!("revival_enqueued")
        );
        assert_eq!(revival_record["value"]["boardRevision"], json!(1));

        // 2. Complete that Coordinator turn without changing the board (same revision
        // 1). The next terminal settlement must NOT enqueue a second continuation;
        // it records the typed stalled-board signal instead.
        complete_enqueued_worker_turn(
            &client,
            "coord-revive",
            &turn_id,
            &attempt_id,
            "no board change",
            "rev-wake",
        );
        let second = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-revive",
            Some(&proj_str),
            Some(&data_root.0),
        );
        assert_eq!(
            second,
            CoordinatorBoardRevivalOutcome::StalledSignal {
                board_revision: 1,
                actionable: 1,
                signal_key: format!("{OWNER_ID}:coord-revive:1"),
            }
        );
        let turns_after_signal = client
            .query(
                "turn.list",
                json!({"conversation_id": "coord-revive", "user_id": OWNER_ID, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .expect("turn.list after signal");
        assert_eq!(
            turns_after_signal.as_array().map(Vec::len),
            Some(turns.len()),
            "unchanged board revision must not enqueue a duplicate wake"
        );
        let stalled_record = record_get(
            &client,
            OWNER_ID,
            BOARD_REVIVAL_NAMESPACE,
            &format!("{OWNER_ID}:coord-revive:1"),
        )
        .expect("stalled record");
        assert_eq!(stalled_record["value"]["outcome"], json!("stalled_board"));
        assert_eq!(stalled_record["value"]["status"], json!("stalled"));

        // 3. A clean/unchanged non-actionable board never wakes.
        record_put(
            &client,
            OWNER_ID,
            tofu_contracts::coordinator_board::namespace(),
            &head_key,
            json!({
                "scope": {
                    "owner": OWNER_ID,
                    "projectPath": proj_str,
                    "coordinatorId": "coord-revive",
                    "bindingRevision": binding_rev,
                },
                "board": {
                    "revision": 2,
                    "updatedAt": 2000,
                    "summary": "Clean",
                    "tasks": [{
                        "title": "Run the verification suite",
                        "status": "completed",
                    }],
                },
                "taskKeys": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                "historyDelta": [],
            }),
            None,
            "clean-revival-board",
        )
        .expect("seed clean board");
        let clean = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-revive",
            Some(&proj_str),
            Some(&data_root.0),
        );
        assert_eq!(clean, CoordinatorBoardRevivalOutcome::NoAction);
    }

    #[test]
    fn coordinator_board_revival_dedupes_unchanged_facts_across_revision_bumps() {
        use crate::engine::tools::coordination_runtime::{
            maybe_revive_coordinator_board, CoordinatorBoardRevivalOutcome, BOARD_REVIVAL_NAMESPACE,
        };
        let db = IsolatedDb::start("board-revival-facts");
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("storage client");
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let data_root = ScratchDir::new("board-revival-facts-data");
        let proj = data_root.0.join("repo");
        std::fs::create_dir_all(&proj).expect("mkdir project");
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(&client, "coord-facts", &proj_str, "project_coordinator_l1");
        let binding = record_put(
            &client,
            OWNER_ID,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(OWNER_ID, &proj_str),
            json!({
                "owner": OWNER_ID,
                "user_id": OWNER_ID,
                "projectPath": proj_str,
                "conversationId": "coord-facts",
                "lifecycleState": "active",
                "availability": "available",
            }),
            None,
            "bind-facts-revival",
        )
        .expect("bind coordinator");
        let binding_rev = binding["version"].as_u64().expect("binding version");
        let head_key = tofu_turn_lifecycle::progress::head_key(OWNER_ID as i64, &proj_str);
        let put_board = |revision: u64, updated_at: u64, summary: &str, action: &str, tag: &str| {
            record_put(
                &client,
                OWNER_ID,
                tofu_contracts::coordinator_board::namespace(),
                &head_key,
                json!({
                    "scope": {
                        "owner": OWNER_ID,
                        "projectPath": proj_str,
                        "coordinatorId": "coord-facts",
                        "bindingRevision": binding_rev,
                    },
                    "board": {
                        "revision": revision,
                        "updatedAt": updated_at,
                        "summary": summary,
                        "tasks": [{
                            "title": "Run the verification suite",
                            "status": "pending",
                            "progress": summary,
                            "blocker": {"kind": "next_action", "action": action},
                        }],
                    },
                    "taskKeys": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                    "historyDelta": [],
                }),
                None,
                tag,
            )
            .expect("put board");
        };
        put_board(10, 1000, "Probe 10", "run tests", "seed-facts-board-10");
        let turn_count = || {
            client
                .query(
                    "turn.list",
                    json!({"conversation_id": "coord-facts", "user_id": OWNER_ID, "include_projection": false})
                        .as_object(),
                    None,
                    None,
                )
                .expect("turn.list")
                .as_array()
                .map(Vec::len)
                .unwrap_or(0)
        };
        let latest_reply = || {
            let turns = client
                .query(
                    "turn.list",
                    json!({"conversation_id": "coord-facts", "user_id": OWNER_ID, "include_projection": false})
                        .as_object(),
                    None,
                    None,
                )
                .expect("turn.list");
            turns
                .as_array()
                .and_then(|arr| {
                    arr.iter()
                        .rev()
                        .find(|t| t["kind"] == json!("reply"))
                        .cloned()
                })
                .expect("revival reply turn")
        };

        // 1. First actionable sighting wakes once.
        let first = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-facts",
            Some(&proj_str),
            Some(&data_root.0),
        );
        assert_eq!(
            first,
            CoordinatorBoardRevivalOutcome::Enqueued {
                board_revision: 10,
                actionable: 1,
                command_id: match &first {
                    CoordinatorBoardRevivalOutcome::Enqueued { command_id, .. } =>
                        command_id.clone(),
                    _ => unreachable!(),
                },
            }
        );
        let reply = latest_reply();
        complete_enqueued_worker_turn(
            &client,
            "coord-facts",
            reply["turnId"].as_str().expect("turn id"),
            reply["currentAttemptId"].as_str().expect("attempt id"),
            "read-only probe: no change",
            "facts-wake-10",
        );
        let turns_after_first = turn_count();

        // 2. A probe that only rewrites prose bumps the board revision but not
        // the actionable facts: no second wake, even when called repeatedly.
        put_board(
            11,
            2000,
            "Probe 11: still unmet",
            "run tests",
            "probe-facts-11",
        );
        let second = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-facts",
            Some(&proj_str),
            Some(&data_root.0),
        );
        assert!(
            matches!(
                second,
                CoordinatorBoardRevivalOutcome::StalledSignal {
                    board_revision: 11,
                    ..
                }
            ),
            "unchanged facts must emit a stalled signal, got {second:?}"
        );
        let stalled = record_get(
            &client,
            OWNER_ID,
            BOARD_REVIVAL_NAMESPACE,
            &format!("{OWNER_ID}:coord-facts:11"),
        )
        .expect("stalled revision record");
        assert_eq!(stalled["value"]["outcome"], json!("stalled_board"));
        for _ in 0..2 {
            let repeat = maybe_revive_coordinator_board(
                &client,
                OWNER_ID,
                "coord-facts",
                Some(&proj_str),
                Some(&data_root.0),
            );
            assert!(
                !matches!(repeat, CoordinatorBoardRevivalOutcome::Enqueued { .. }),
                "unchanged facts must never re-enqueue, got {repeat:?}"
            );
        }
        assert_eq!(
            turn_count(),
            turns_after_first,
            "unchanged facts must not enqueue another turn"
        );

        // 3. A genuinely changed actionable fact (new concrete next action)
        // wakes exactly once again.
        put_board(
            12,
            3000,
            "Probe 12: concrete action",
            "run the full workspace verification suite",
            "probe-facts-12",
        );
        let changed = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-facts",
            Some(&proj_str),
            Some(&data_root.0),
        );
        assert!(
            matches!(
                changed,
                CoordinatorBoardRevivalOutcome::Enqueued {
                    board_revision: 12,
                    actionable: 1,
                    ..
                }
            ),
            "changed facts must wake once, got {changed:?}"
        );
        let reply = latest_reply();
        complete_enqueued_worker_turn(
            &client,
            "coord-facts",
            reply["turnId"].as_str().expect("turn id"),
            reply["currentAttemptId"].as_str().expect("attempt id"),
            "acted on the new action",
            "facts-wake-12",
        );
        let after_changed = turn_count();
        let repeat = maybe_revive_coordinator_board(
            &client,
            OWNER_ID,
            "coord-facts",
            Some(&proj_str),
            Some(&data_root.0),
        );
        assert!(
            !matches!(repeat, CoordinatorBoardRevivalOutcome::Enqueued { .. }),
            "settling again with identical facts must not re-enqueue, got {repeat:?}"
        );
        assert_eq!(turn_count(), after_changed);
    }

    fn seed_local_vllm_routing_authority(client: &StorageV2Client) {
        let payload = json!({
            "owner_user_id": OWNER_ID,
            "tenant_id": "",
            "expected_revision": 0,
            "updated_at": 11.0,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 1,
                "creators": [{"creator_id": "alibaba", "name": "Alibaba"}],
                "models": [{
                    "creator_id": "alibaba",
                    "model_id": "qwen2.5-7b-instruct",
                    "display_name": "Qwen2.5 7B Instruct",
                    "capabilities": ["text"],
                    "context_window": 32768,
                    "quality_rank": 50.0
                }],
                "providers": [
                    {"provider_id": "auto_vllm_8000", "name": "vLLM (auto)", "scope": "owner"}
                ],
                "provider_accesses": [
                    {"provider_access_id": "pa-vllm", "provider_id": "auto_vllm_8000", "enabled": true, "quota_policy": {}}
                ],
                "connections": [
                    {"connection_id": "c-vllm", "provider_access_id": "pa-vllm", "base_url": "http://127.0.0.1:8000/v1", "protocol": "local", "enabled": true, "priority": 1, "extra_headers": {}}
                ],
                "credentials": [],
                "offerings": [{
                    "offering_id": "off-vllm-qwen",
                    "provider_access_id": "pa-vllm",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "alibaba", "model_id": "qwen2.5-7b-instruct"},
                    "capabilities": ["text"],
                    "context_window": 32768,
                    "enabled": true,
                    "stale": false,
                    "priority": 1
                }],
                "deployments": [],
                "revocation_history": []
            }
        });
        client
            .command(
                "model_routing.commit",
                payload.as_object(),
                Some("seed-local-vllm-routing"),
                None,
            )
            .expect("commit local vLLM routing authority");
    }

    struct DelegateRouteFixture {
        output: Value,
        doc: Value,
        client: Arc<StorageV2Client>,
        _db: IsolatedDb,
        _data_root: ScratchDir,
    }

    fn delegate_with_work_class_fixture(
        args_extra: Value,
        personal_host: bool,
        conversation_settings: Option<Value>,
        opencode_catalog: Option<Value>,
    ) -> DelegateRouteFixture {
        let db = IsolatedDb::start("delegate-route");
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                db.port,
                SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .expect("storage client"),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let data_root = ScratchDir::new("delegate-route-data");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
        std::fs::write(
            data_root.0.join("config/auth.json"),
            json!({"mode": if personal_host { "open" } else { "multi_user" }}).to_string(),
        )
        .expect("auth mode");
        if let Some(catalog) = opencode_catalog {
            let cache_dir = data_root.0.join("runtime-catalog-cache");
            std::fs::create_dir_all(&cache_dir).expect("runtime catalog cache dir");
            std::fs::write(
                cache_dir.join(format!("opencode_u{OWNER_ID}.json")),
                catalog.to_string(),
            )
            .expect("opencode catalog cache");
        }
        seed_local_vllm_routing_authority(&client);
        let mut settings = json!({
            "model": "test-model",
            "projectPath": proj_str,
            "sessionRole": "project_coordinator_l1",
        });
        if let Some(Value::Object(extra)) = conversation_settings {
            for (k, v) in extra {
                settings[k] = v;
            }
        }
        create_conv_with_settings(&client, "coord-delegate-route", settings);
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-delegate-route",
            task_id: "task-delegate-route",
            turn_id: "turn-delegate-route",
            call_id: "call-delegate-route",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let mut args = json!({
            "objective": "route decision behavior test",
            "project_path": proj_str,
            "use_worktree": false,
        });
        if let Value::Object(extra) = args_extra {
            for (k, v) in extra {
                args[k] = v;
            }
        }
        let run = super::super::tool_delegate_project_work(
            &cc,
            &args,
            &crate::engine::cancel::CancelToken::new(),
        );
        let crate::engine::types::ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished tool output");
        };
        assert!(!is_error, "delegate failed: {output}");
        let parsed: Value = serde_json::from_str(&output).expect("valid json output");
        let assignment_id = parsed["assignment_id"].as_str().expect("assignment id");
        let (_, doc, _) = find_assignment(&client, OWNER_ID, assignment_id)
            .expect("find assignment")
            .expect("assignment persisted");
        DelegateRouteFixture {
            output: parsed,
            doc,
            client,
            _db: db,
            _data_root: data_root,
        }
    }

    fn delegate_with_work_class(args_extra: Value, personal_host: bool) -> (Value, Value) {
        let fixture = delegate_with_work_class_fixture(args_extra, personal_host, None, None);
        (fixture.output, fixture.doc)
    }

    #[test]
    fn delegate_local_private_selects_local_hosted_vllm_model_from_supply_plan() {
        let (output, doc) = delegate_with_work_class(
            json!({"work_class": "local_private", "resource_hints": ["vk: 1"]}),
            true,
        );
        assert_eq!(output["model"], json!("qwen2.5-7b-instruct"));
        assert_eq!(
            output["supply_resolution"],
            json!("supply_plan_tiered_cost_optimal")
        );
        let decision = &output["route_decision"];
        assert_eq!(decision["work_class"], json!("local_private"));
        assert_eq!(decision["chosen_model"], json!("qwen2.5-7b-instruct"));
        assert_eq!(decision["chosen"]["tier"], json!("local_hosted"));
        assert_eq!(decision["chosen"]["provider"], json!("vLLM (auto)"));
        assert_eq!(decision["chosen"]["runtime"], json!("tofu_native"));
        assert_eq!(decision["resource_hints"], json!(["vk: 1"]));
        assert_eq!(
            doc["route_decision"]["chosen_model"],
            json!("qwen2.5-7b-instruct")
        );
    }

    #[test]
    fn delegate_deep_reasoning_keeps_native_owner_route() {
        let (output, doc) = delegate_with_work_class(json!({"work_class": "deep_reasoning"}), true);
        assert_eq!(output["model"], json!("test-model"));
        assert_eq!(output["supply_resolution"], json!("native_owner_route"));
        let decision = &output["route_decision"];
        assert_eq!(decision["work_class"], json!("deep_reasoning"));
        assert_eq!(decision["chosen_model"], json!("test-model"));
        assert_eq!(
            decision["chosen"]["supply_resolution"],
            json!("native_owner_route")
        );
        assert_eq!(decision["skipped"], json!([]));
        assert_eq!(doc["model"], json!("test-model"));
        assert_eq!(
            doc["route_decision"]["chosen"]["supply_resolution"],
            json!("native_owner_route")
        );
    }

    #[test]
    fn delegate_explicit_native_worker_model_is_not_demoted_by_charter_auto_cli() {
        let fixture = delegate_with_work_class_fixture(
            json!({"work_class": "standard_coding"}),
            true,
            Some(json!({
                "model": "deepseek-v4.1-flash-1214",
                "workerModel": "deepseek-v4.1-flash-1214",
            })),
            Some(json!({"models": [{"id": "opencode/minimax-free", "free": true}]})),
        );
        let output = &fixture.output;
        assert_eq!(
            output["model"],
            json!("deepseek-v4.1-flash-1214"),
            "explicit R5 native worker model must remain primary: {output}"
        );
        assert_eq!(
            output["supply_resolution"],
            json!("native_owner_route"),
            "automatic charter CLI must not take over an explicit native model: {output}"
        );
        assert_eq!(
            output["route_decision"]["chosen_model"],
            json!("deepseek-v4.1-flash-1214"),
            "{output}"
        );
        assert_eq!(
            output["route_decision"]["chosen"]["runtime"],
            json!("tofu_native"),
            "{output}"
        );
        assert!(
            output.get("runtime").is_none(),
            "must not select an external CLI runtime: {output}"
        );
        assert!(
            output.get("native_fallback_model").is_none(),
            "explicit native model must not be emitted only as CLI fallback: {output}"
        );
        assert_eq!(
            fixture.doc["model"],
            json!("deepseek-v4.1-flash-1214"),
            "{}",
            fixture.doc
        );
        assert!(fixture.doc["external_runtime"].is_null(), "{}", fixture.doc);
        assert_eq!(fixture.doc["runtime"], json!("tofu"), "{}", fixture.doc);
        let attempt_config = latest_attempt_config(
            &fixture.client,
            output["worker_conversation_id"]
                .as_str()
                .expect("worker conv id"),
        );
        assert_eq!(
            attempt_config["model"],
            json!("deepseek-v4.1-flash-1214"),
            "{attempt_config}"
        );
        assert!(
            attempt_config.get("externalRuntime").is_none(),
            "{attempt_config}"
        );
    }

    #[test]
    fn explicit_native_override_only_applies_to_charter_auto_external_cli_routes() {
        use super::super::{
            explicit_native_model_overriding_auto_cli, explicit_native_route_admission,
            is_charter_auto_external_cli_resolution,
        };
        let auto_route = json!({"chosen": {"supply_resolution": "opencode_free_charter_auto"}});
        let ag_auto_route =
            json!({"chosen": {"supply_resolution": "antigravity_cli_charter_auto"}});
        let explicit_route = json!({"chosen": {"supply_resolution": "opencode_free_pool"}});
        let native_route = json!({"chosen": {"supply_resolution": "native_owner_route"}});
        let deepseek = "deepseek-v4.1-flash-1214";
        assert_eq!(
            explicit_native_model_overriding_auto_cli(Some(&auto_route), Some(deepseek)),
            Some(deepseek.to_owned())
        );
        assert_eq!(
            explicit_native_model_overriding_auto_cli(Some(&ag_auto_route), Some(deepseek)),
            Some(deepseek.to_owned())
        );
        assert_eq!(
            explicit_native_model_overriding_auto_cli(Some(&explicit_route), Some(deepseek)),
            None,
            "explicit runtime selections must be preserved"
        );
        assert_eq!(
            explicit_native_model_overriding_auto_cli(Some(&native_route), Some(deepseek)),
            None
        );
        assert_eq!(
            explicit_native_model_overriding_auto_cli(Some(&auto_route), Some("default")),
            None
        );
        assert_eq!(
            explicit_native_model_overriding_auto_cli(
                Some(&auto_route),
                Some("opencode/minimax-free")
            ),
            None
        );
        assert_eq!(
            explicit_native_model_overriding_auto_cli(Some(&auto_route), None),
            None
        );
        assert!(is_charter_auto_external_cli_resolution(
            "opencode_free_charter_auto"
        ));
        assert!(!is_charter_auto_external_cli_resolution(
            "opencode_free_pool"
        ));
        assert_eq!(
            explicit_native_route_admission(
                Some(&json!({"runtime": "opencode_acp", "subscription": "opencode"})),
                deepseek
            ),
            json!({
                "runtime": "opencode_acp",
                "subscription": "opencode",
                "kind": "external_runtime",
                "reason": "explicit_native_model_overrides_auto_cli",
                "continued_model": deepseek,
            })
        );
    }

    #[test]
    fn delegate_standard_coding_skips_unadmitted_opencode_and_records_admission_required() {
        let (output, doc) = delegate_with_work_class(
            json!({"work_class": "standard_coding", "resource_hints": ["paired_node"]}),
            false,
        );
        let decision = &output["route_decision"];
        assert_eq!(decision["work_class"], json!("standard_coding"));
        assert_eq!(decision["chosen_model"], json!("test-model"));
        assert_ne!(decision["chosen"]["runtime"], json!("opencode_acp"));
        assert_eq!(
            decision["chosen"]["supply_resolution"],
            json!("native_owner_route")
        );
        let skipped = decision["skipped"].as_array().expect("skipped array");
        assert!(
            skipped.iter().any(|entry| entry["reason"]
                == json!("external_runtime_admission_required")
                && entry["runtime"] == json!("opencode_acp")),
            "expected opencode admission skip: {skipped:?}"
        );
        assert!(
            output.get("runtime").is_none(),
            "unadmitted opencode must not be selected: {output}"
        );
        assert_eq!(
            doc["route_decision"]["skipped"][0]["reason"],
            json!("external_runtime_admission_required")
        );
    }

    #[test]
    fn delegate_bulk_free_skips_unadmitted_opencode_and_fails_over_to_native_route() {
        let (output, _) = delegate_with_work_class(json!({"work_class": "bulk_free"}), false);
        let decision = &output["route_decision"];
        assert_eq!(decision["work_class"], json!("bulk_free"));
        assert_ne!(decision["chosen"]["runtime"], json!("opencode_acp"));
        assert_eq!(decision["chosen"]["runtime"], json!("tofu_native"));
        assert_eq!(decision["chosen_model"], json!("qwen2.5-7b-instruct"));
        assert_eq!(decision["chosen"]["tier"], json!("local_hosted"));
        assert_eq!(output["model"], json!("qwen2.5-7b-instruct"));
        assert_eq!(
            output["supply_resolution"],
            json!("supply_plan_tiered_cost_optimal")
        );
        let skipped = decision["skipped"].as_array().expect("skipped array");
        assert!(skipped
            .iter()
            .any(|entry| entry["reason"] == json!("external_runtime_admission_required")));
    }

    #[test]
    fn delegate_external_runtime_admission_precheck_matches_antigravity_gate() {
        let tmp = ScratchDir::new("admission-precheck");
        std::fs::create_dir_all(tmp.0.join("config")).expect("config dir");
        std::fs::write(
            tmp.0.join("config/auth.json"),
            json!({"mode": "open"}).to_string(),
        )
        .expect("auth");
        assert_eq!(
            super::super::delegate_external_runtime_admitted(Some(&tmp.0), 1),
            cfg!(unix)
        );
        assert!(!super::super::delegate_external_runtime_admitted(
            Some(&tmp.0),
            2
        ));
        std::fs::write(
            tmp.0.join("config/auth.json"),
            json!({"mode": "multi_user"}).to_string(),
        )
        .expect("auth");
        assert!(!super::super::delegate_external_runtime_admitted(
            Some(&tmp.0),
            1
        ));
    }

    #[test]
    fn followup_dispatch_converts_unadmitted_external_runtime_to_native_before_attempt() {
        let db = IsolatedDb::start("followup-admit-native");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("followup-admit-native-data");
        std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
        std::fs::write(
            data_root.0.join("config/auth.json"),
            json!({"mode": "multi_user"}).to_string(),
        )
        .expect("auth");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv(
            &client,
            "coord-followup",
            &proj_str,
            "project_coordinator_l1",
        );
        create_conv(&client, "worker-followup", &proj_str, "task_worker_l2");
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-followup-native"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-followup-native",
                "parent_conversation_id": "coord-followup",
                "worker_conversation_id": "worker-followup",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Follow-up route admission",
                "status": "pending",
                "attempt_id": "",
                "turn_id": "",
                "model": "opencode/big-pickle",
                "native_fallback_model": "test-model",
                "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
            }),
        );
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-followup",
            task_id: "task-coord-followup",
            turn_id: "turn-coord-followup",
            call_id: "call-followup",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let output = tool_json_output(
            tool_dispatch_project_assignment(
                &cc,
                &json!({
                    "assignment_id": "asgn-followup-native",
                    "instruction": "continue the remaining work",
                }),
            ),
            "followup native route",
        );
        assert_eq!(output["ok"], json!(true), "{output}");
        assert_eq!(
            output["route_admission"]["reason"],
            json!("external_runtime_admission_required"),
            "{output}"
        );
        assert_eq!(
            output["route_admission"]["continued_model"],
            json!("test-model"),
            "{output}"
        );
        let attempt_config = latest_attempt_config(&client, "worker-followup");
        assert!(
            attempt_config.get("externalRuntime").is_none(),
            "unadmitted external runtime must not reach the Attempt: {attempt_config}"
        );
        assert_eq!(
            attempt_config["model"],
            json!("test-model"),
            "{attempt_config}"
        );
        assert_eq!(
            attempt_config["sessionRole"],
            json!("task_worker_l2"),
            "{attempt_config}"
        );
        let doc = find_assignment(&client, OWNER_ID, "asgn-followup-native")
            .expect("find assignment")
            .expect("assignment persisted")
            .1;
        assert_eq!(doc["status"], json!("running"), "{doc}");
        assert_eq!(
            doc["dispatch_route_admission"]["reason"],
            json!("external_runtime_admission_required"),
            "{doc}"
        );
    }

    #[test]
    fn followup_dispatch_keeps_explicit_native_model_for_charter_auto_cli_route() {
        let db = IsolatedDb::start("followup-auto-cli-explicit-native");
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                db.port,
                SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .expect("storage client"),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let data_root = ScratchDir::new("followup-auto-cli-native-data");
        std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
        std::fs::write(
            data_root.0.join("config/auth.json"),
            json!({"mode": "open"}).to_string(),
        )
        .expect("auth");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv_with_settings(
            &client,
            "coord-followup-auto-cli",
            json!({
                "model": "deepseek-v4.1-flash-1214",
                "workerModel": "deepseek-v4.1-flash-1214",
                "projectPath": proj_str,
                "sessionRole": "project_coordinator_l1",
            }),
        );
        create_conv_with_settings(
            &client,
            "worker-followup-auto-cli",
            json!({
                "model": "opencode/minimax-free",
                "projectPath": proj_str,
                "sessionRole": "task_worker_l2",
            }),
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-followup-auto-cli"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-followup-auto-cli",
                "parent_conversation_id": "coord-followup-auto-cli",
                "worker_conversation_id": "worker-followup-auto-cli",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Follow-up explicit native route",
                "status": "pending",
                "attempt_id": "",
                "turn_id": "",
                "model": "opencode/minimax-free",
                "native_fallback_model": "deepseek-v4.1-flash-1214",
                "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
                "route_decision": {
                    "chosen": {
                        "model": "opencode/minimax-free",
                        "runtime": "opencode_acp",
                        "supply_resolution": "opencode_free_charter_auto",
                    }
                },
            }),
        );
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-followup-auto-cli",
            task_id: "task-coord-followup-auto-cli",
            turn_id: "turn-coord-followup-auto-cli",
            call_id: "call-followup-auto-cli",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let output = tool_json_output(
            tool_dispatch_project_assignment(
                &cc,
                &json!({
                    "assignment_id": "asgn-followup-auto-cli",
                    "instruction": "continue the remaining work",
                }),
            ),
            "followup explicit native route",
        );
        assert_eq!(output["ok"], json!(true), "{output}");
        let attempt_config = latest_attempt_config(&client, "worker-followup-auto-cli");
        assert_eq!(
            attempt_config["model"],
            json!("deepseek-v4.1-flash-1214"),
            "continuation must keep the explicit native model: {attempt_config}"
        );
        assert!(
            attempt_config.get("externalRuntime").is_none(),
            "automatic charter CLI must not override the explicit native model: {attempt_config}"
        );
        let doc = find_assignment(&client, OWNER_ID, "asgn-followup-auto-cli")
            .expect("find assignment")
            .expect("assignment persisted")
            .1;
        assert_eq!(doc["status"], json!("running"), "{doc}");
        assert_eq!(
            doc["dispatch_route_admission"]["reason"],
            json!("explicit_native_model_overrides_auto_cli"),
            "{doc}"
        );
    }

    #[test]
    fn followup_dispatch_preserves_explicit_external_runtime_route() {
        let db = IsolatedDb::start("followup-explicit-cli-route");
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                db.port,
                SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .expect("storage client"),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let data_root = ScratchDir::new("followup-explicit-cli-route-data");
        std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
        std::fs::write(
            data_root.0.join("config/auth.json"),
            json!({"mode": "open"}).to_string(),
        )
        .expect("auth");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv_with_settings(
            &client,
            "coord-followup-explicit-cli",
            json!({
                "model": "deepseek-v4.1-flash-1214",
                "workerModel": "deepseek-v4.1-flash-1214",
                "projectPath": proj_str,
                "sessionRole": "project_coordinator_l1",
            }),
        );
        create_conv_with_settings(
            &client,
            "worker-followup-explicit-cli",
            json!({
                "model": "opencode/minimax-free",
                "projectPath": proj_str,
                "sessionRole": "task_worker_l2",
            }),
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-followup-explicit-cli"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-followup-explicit-cli",
                "parent_conversation_id": "coord-followup-explicit-cli",
                "worker_conversation_id": "worker-followup-explicit-cli",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Follow-up explicit CLI route",
                "status": "pending",
                "attempt_id": "",
                "turn_id": "",
                "model": "opencode/minimax-free",
                "native_fallback_model": "deepseek-v4.1-flash-1214",
                "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
                "route_decision": {
                    "chosen": {
                        "model": "opencode/minimax-free",
                        "runtime": "opencode_acp",
                        "supply_resolution": "opencode_free_pool",
                    }
                },
            }),
        );
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-followup-explicit-cli",
            task_id: "task-coord-followup-explicit-cli",
            turn_id: "turn-coord-followup-explicit-cli",
            call_id: "call-followup-explicit-cli",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let output = tool_json_output(
            tool_dispatch_project_assignment(
                &cc,
                &json!({
                    "assignment_id": "asgn-followup-explicit-cli",
                    "instruction": "continue on the explicitly selected runtime",
                }),
            ),
            "followup explicit CLI route",
        );
        assert_eq!(output["ok"], json!(true), "{output}");
        let attempt_config = latest_attempt_config(&client, "worker-followup-explicit-cli");
        assert_eq!(
            attempt_config["model"],
            json!("opencode/minimax-free"),
            "{attempt_config}"
        );
        assert_eq!(
            attempt_config["externalRuntime"],
            json!({"runtime": "opencode_acp", "subscription": "opencode"}),
            "explicitly selected external runtime must not be switched silently: {attempt_config}"
        );
    }

    #[test]
    fn followup_dispatch_refuses_unadmitted_external_runtime_without_native_route() {
        let db = IsolatedDb::start("followup-refuse-no-native");
        let proxy = FaultProxy::start(db.port);
        let client = Arc::new(proxy.client());
        let data_root = ScratchDir::new("followup-refuse-no-native-data");
        std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
        std::fs::write(
            data_root.0.join("config/auth.json"),
            json!({"mode": "multi_user"}).to_string(),
        )
        .expect("auth");
        let proj = data_root.0.join("repo");
        init_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        create_conv_with_settings(
            &client,
            "coord-followup-none",
            json!({"projectPath": proj_str, "sessionRole": "project_coordinator_l1"}),
        );
        create_conv_with_settings(
            &client,
            "worker-followup-none",
            json!({"projectPath": proj_str, "sessionRole": "task_worker_l2"}),
        );
        seed_assignment(
            &client,
            &worker_assignment_key(OWNER_ID, "asgn-followup-none"),
            json!({
                "owner": OWNER_ID,
                "assignment_id": "asgn-followup-none",
                "parent_conversation_id": "coord-followup-none",
                "worker_conversation_id": "worker-followup-none",
                "project_path": proj_str,
                "workspace": proj_str,
                "title": "Follow-up no native route",
                "status": "pending",
                "attempt_id": "",
                "turn_id": "",
                "model": "opencode/big-pickle",
                "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
            }),
        );
        let st_ctx = StorageToolContext {
            client: &client,
            owner_user_id: OWNER_ID,
            conversation_id: "coord-followup-none",
            task_id: "task-coord-followup-none",
            turn_id: "turn-coord-followup-none",
            call_id: "call-followup-none",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc = CoordinationContext {
            storage: &st_ctx,
            workspace: &proj,
            data_root: Some(&data_root.0),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let crate::engine::types::ToolRun::Finished { output, is_error } =
            tool_dispatch_project_assignment(
                &cc,
                &json!({
                    "assignment_id": "asgn-followup-none",
                    "instruction": "continue without any route",
                }),
            )
        else {
            panic!("expected Finished tool output");
        };
        assert!(is_error, "expected explicit refusal, got: {output}");
        assert!(
            output.contains("external_runtime_admission_required"),
            "{output}"
        );
        let doc = find_assignment(&client, OWNER_ID, "asgn-followup-none")
            .expect("find assignment")
            .expect("assignment persisted")
            .1;
        assert_eq!(doc["status"], json!("pending"), "{doc}");
        assert_eq!(doc["attempt_id"], json!(""), "{doc}");
        let turns = client
            .query(
                "turn.list",
                json!({
                    "conversation_id": "worker-followup-none",
                    "user_id": OWNER_ID,
                    "include_projection": false,
                })
                .as_object(),
                None,
                None,
            )
            .expect("turn.list");
        assert!(
            !turns
                .as_array()
                .expect("turns array")
                .iter()
                .any(|turn| turn["kind"] == json!("reply")),
            "refused dispatch must not create a reply attempt: {turns}"
        );
    }
}

#[cfg(test)]
mod owner_workspace_roots_tests {
    use super::super::*;

    #[test]
    fn owner_project_workspace_roots_union_presets_and_bindings_and_exclude_homes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let project = root.join("project");
        let nested = root.join("nested-project");
        let other_owner = root.join("other-owner");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&other_owner).unwrap();
        let data_root = root.join("data");
        let config = data_root.join("config");
        std::fs::create_dir_all(&config).unwrap();
        let router_home = data_root.join("router").join("7");
        let watchdog_home = router_home.join(".tofu-watchdog");
        std::fs::create_dir_all(&router_home).unwrap();
        std::fs::create_dir_all(&watchdog_home).unwrap();
        let folders = json!([
            {"ownerUserId": 7, "projectPaths": [
                project.to_string_lossy(), router_home.to_string_lossy()
            ]},
            {"ownerUserId": 8, "projectPaths": [other_owner.to_string_lossy()]},
            {"ownerUserId": 7, "projectPath": nested.to_string_lossy()}
        ]);
        std::fs::write(config.join("folders.json"), folders.to_string()).unwrap();
        let router_norm = router_home_path(&data_root, 7);
        let watchdog_norm = watchdog_home_path(&data_root, 7);
        let bindings = vec![
            watchdog_home.to_string_lossy().into_owned(),
            "/".to_owned(),
            project.to_string_lossy().into_owned(),
        ];
        let roots = owner_project_workspace_roots_from(
            &data_root,
            7,
            &router_norm,
            &watchdog_norm,
            &bindings,
        );
        let canon = |path: &Path| path.canonicalize().unwrap();
        assert!(roots.contains(&canon(&project)), "{roots:?}");
        assert!(roots.contains(&canon(&nested)), "{roots:?}");
        assert!(!roots.contains(&canon(&router_home)), "{roots:?}");
        assert!(!roots.contains(&canon(&watchdog_home)), "{roots:?}");
        assert!(!roots.contains(&canon(&other_owner)), "{roots:?}");
        assert_eq!(roots.len(), 2, "{roots:?}");
    }
}

#[cfg(test)]
mod track_c_overhaul_tests {
    use super::super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};

    static TC_SEQ: AtomicU64 = AtomicU64::new(1);
    const TC_SECRET: &[u8] = b"track-c-overhaul-unit-secret-0123456789";

    struct TcDb {
        root: PathBuf,
        lease: Option<std::io::PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner: u64,
    }

    impl TcDb {
        fn start(label: &str, owner: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = TC_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("tofu-track-c-{label}-{}-{seq}", std::process::id()));
            let db_dir = root.join("db");
            std::fs::create_dir_all(&root).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner, Some(1), &mut TC_SECRET.to_vec()).unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner,
            }
        }

        fn client(&self) -> Arc<StorageV2Client> {
            use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    TC_SECRET,
                    self.owner,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for TcDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        git_output(dir, args)
            .unwrap_or_else(|e| panic!("git {args:?} in {} failed: {e}", dir.display()))
    }

    fn init_git_repo(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        git_in(dir, &["init", "-b", "main"]);
        git_in(dir, &["config", "user.name", "Track C Test"]);
        git_in(dir, &["config", "user.email", "track-c@tofu.local"]);
        git_in(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("README.md"), "base\n").unwrap();
        git_in(dir, &["add", "."]);
        git_in(dir, &["commit", "-m", "base"]);
        git_in(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn two_tier_landing_falls_back_to_integration_ref_on_dirty_canonical_and_next_worker_branches_off_it(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let data_root = tmp.path().join("data");
        std::fs::create_dir_all(&data_root).unwrap();
        let base_sha = init_git_repo(&repo);

        // Worker 1 edits README.md and adds w1.txt in an isolated worktree.
        let (ws1, branch1, _) = prepare_worker_workspace_from_ref(
            &repo,
            Some(&data_root),
            "asgn-w1",
            true,
            false,
            None,
        )
        .unwrap();
        let b1 = branch1.unwrap();
        std::fs::write(ws1.join("README.md"), "worker 1 readme\n").unwrap();
        std::fs::write(ws1.join("w1.txt"), "hello from w1\n").unwrap();
        git_in(&ws1, &["add", "."]);
        git_in(&ws1, &["commit", "-m", "w1 commit"]);

        // Canonical checkout has a dirty overlapping edit on README.md!
        std::fs::write(repo.join("README.md"), "human dirty edit\n").unwrap();

        let outcome = land_worker_branch(&repo, &b1, "asgn-w1", "worker-asgn-w1", 7)
            .expect("dirty canonical checkout must fall back cleanly to integration ref");
        assert!(outcome.landed, "{outcome:?}");
        assert_eq!(outcome.landed_tier, "integration_ref");
        assert_eq!(
            outcome.integration_ref.as_deref(),
            Some("refs/heads/tofu/integration/main")
        );
        assert!(!outcome.canonical_synced);
        assert_eq!(
            outcome.canonical_overlap_paths,
            vec!["README.md".to_owned()]
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "human dirty edit\n",
            "canonical dirty file must remain untouched"
        );
        assert_eq!(git_in(&repo, &["rev-parse", "HEAD"]), base_sha);

        // Next worker with base_ref=None automatically branches off the ahead integration tip!
        let (ws2, _, base2) = prepare_worker_workspace_from_ref(
            &repo,
            Some(&data_root),
            "asgn-w2",
            true,
            false,
            None,
        )
        .unwrap();
        assert_eq!(base2, outcome.landed_sha);
        assert_eq!(
            std::fs::read_to_string(ws2.join("w1.txt")).unwrap(),
            "hello from w1\n",
            "wave 2 worker must see wave 1's integration-landed changes"
        );
    }

    #[test]
    fn managed_worktree_base_dir_moves_outside_repo_when_data_root_is_inside_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("my-repo");
        let _ = init_git_repo(&repo);
        let inside_data = repo.join("data");
        std::fs::create_dir_all(&inside_data).unwrap();
        let outside_data = tmp.path().join("external-data");
        std::fs::create_dir_all(&outside_data).unwrap();

        let base_inside = managed_worktree_base_dir(&repo, Some(&inside_data)).unwrap();
        let canon_repo = std::fs::canonicalize(&repo).unwrap();
        assert!(
            !base_inside.starts_with(&canon_repo),
            "worktree base must move outside repo root when data_root is inside repo: {}",
            base_inside.display()
        );
        assert!(
            base_inside.to_string_lossy().contains(".tofu-worktrees"),
            "{}",
            base_inside.display()
        );
        let wt_candidate = base_inside.join("asgn-ext-1");
        assert!(is_managed_worker_worktree(&repo, &wt_candidate));

        let base_outside = managed_worktree_base_dir(&repo, Some(&outside_data)).unwrap();
        assert_eq!(base_outside, outside_data.join("worktrees"));
    }

    #[test]
    fn auto_checkpoint_commits_verified_edits_and_skips_lockfiles_and_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let data_root = tmp.path().join("data");
        std::fs::create_dir_all(&data_root).unwrap();
        let base_sha = init_git_repo(&repo);
        std::fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
        git_in(&repo, &["add", ".gitignore"]);
        git_in(&repo, &["commit", "-m", "add gitignore"]);

        let (ws, _, _) = prepare_worker_workspace_from_ref(
            &repo,
            Some(&data_root),
            "asgn-autocp",
            true,
            false,
            None,
        )
        .unwrap();
        std::fs::write(ws.join("feature.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        std::fs::write(ws.join("ignored.log"), "skip me\n").unwrap();
        std::fs::write(ws.join("state.lock"), "locked\n").unwrap();
        std::fs::create_dir_all(ws.join("scratch")).unwrap();
        std::fs::write(ws.join("scratch/notes.txt"), "scratch\n").unwrap();

        let cp = auto_checkpoint_worker_worktree(&repo, &ws, "asgn-autocp")
            .expect("must auto-checkpoint feature.rs");
        assert_ne!(cp, base_sha);
        let msg = git_in(&ws, &["log", "-1", "--format=%s"]);
        assert_eq!(
            msg,
            "chore(worker): auto-checkpoint verified edits for asgn-autocp"
        );
        let committed_files = git_in(&ws, &["show", "--name-only", "--format=", &cp]);
        assert!(committed_files.contains("feature.rs"), "{committed_files}");
        assert!(!committed_files.contains("state.lock"), "{committed_files}");
        assert!(!committed_files.contains("scratch"), "{committed_files}");
        assert!(
            !committed_files.contains("ignored.log"),
            "{committed_files}"
        );
    }

    #[test]
    fn multi_prereq_chaining_merges_disjoint_commits_and_flags_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let base = init_git_repo(&repo);
        let repo_str = normalize_project_path(&repo.to_string_lossy());

        git_in(&repo, &["checkout", "-b", "worker/p1", &base]);
        std::fs::write(repo.join("a.txt"), "A\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "p1"]);
        let p1 = git_in(&repo, &["rev-parse", "HEAD"]);

        git_in(&repo, &["checkout", "-b", "worker/p2", &base]);
        std::fs::write(repo.join("b.txt"), "B\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "p2"]);
        let p2 = git_in(&repo, &["rev-parse", "HEAD"]);

        git_in(&repo, &["checkout", "-b", "worker/c1", &base]);
        std::fs::write(repo.join("README.md"), "c1\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "c1"]);
        let c1 = git_in(&repo, &["rev-parse", "HEAD"]);

        git_in(&repo, &["checkout", "-b", "worker/c2", &base]);
        std::fs::write(repo.join("README.md"), "c2\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "c2"]);
        let c2 = git_in(&repo, &["rev-parse", "HEAD"]);

        git_in(&repo, &["checkout", "main"]);

        let disjoint_docs = vec![
            json!({"project_path": repo_str, "base_commit": base, "head_commit": p1}),
            json!({"project_path": repo_str, "base_commit": base, "head_commit": p2}),
        ];
        let combined = resolve_prereq_base_ref(&repo, &repo_str, &disjoint_docs)
            .expect("disjoint prereqs must merge")
            .expect("must return synthesized commit");
        assert_eq!(git_in(&repo, &["show", &format!("{combined}:a.txt")]), "A");
        assert_eq!(git_in(&repo, &["show", &format!("{combined}:b.txt")]), "B");

        let conflict_docs = vec![
            json!({"project_path": repo_str, "base_commit": base, "head_commit": c1}),
            json!({"project_path": repo_str, "base_commit": base, "head_commit": c2}),
        ];
        let err = resolve_prereq_base_ref(&repo, &repo_str, &conflict_docs)
            .expect_err("conflicting prereqs must fail with dependency_merge_conflict");
        assert!(err.contains("dependency_merge_conflict"), "{err}");
        assert!(err.contains("README.md"), "{err}");
    }

    #[test]
    fn track_c2_review_loop_autoadvance_board_sync_scoped_finish_stalled_attention_and_single_decision_wake(
    ) {
        let db = TcDb::start("c2-full", 7);
        let client = db.client();
        let data_root = db.root.join("data");
        std::fs::create_dir_all(&data_root).unwrap();
        let proj = db.root.join("proj-c2");
        let _ = init_git_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        let router_home = router_home_path(&data_root, 7);
        std::fs::create_dir_all(&router_home).unwrap();

        for (cid, path, role) in [
            ("conv-router-c2", router_home.as_str(), "global_router_l0"),
            ("conv-coord-c2", proj_str.as_str(), "project_coordinator_l1"),
        ] {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id": cid,
                        "user_id": 7,
                        "title": cid,
                        "created_at": 1_700_000_000_000u64,
                        "settings": {"model": "test-model", "projectPath": path, "sessionRole": role},
                    })
                    .as_object(),
                    Some(&format!("create-{cid}")),
                    None,
                )
                .unwrap();
        }
        record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, &router_home),
            json!({"owner": 7, "projectPath": router_home, "conversationId": "conv-router-c2"}),
            None,
            "bind-router-c2",
        )
        .unwrap();
        let coord_binding = record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, &proj_str),
            json!({"owner": 7, "projectPath": proj_str, "conversationId": "conv-coord-c2", "availability": "available"}),
            None,
            "bind-coord-c2",
        )
        .unwrap();
        let binding_rev = coord_binding["version"].as_u64().unwrap();

        // Seed task board with one pending task.
        let board_ns = tofu_contracts::coordinator_board::namespace();
        let board_key = tofu_turn_lifecycle::progress::head_key(7, &proj_str);
        record_put(
            &client,
            7,
            board_ns,
            &board_key,
            json!({
                "scope": {
                    "owner": 7,
                    "projectPath": proj_str,
                    "coordinatorId": "conv-coord-c2",
                    "bindingRevision": binding_rev,
                },
                "taskKeys": ["tk-feature-1"],
                "board": {
                    "revision": 1,
                    "updatedAt": 1_700_000_001_000u64,
                    "summary": "Track C2 board",
                    "tasks": [{
                        "title": "Build feature 1",
                        "status": "pending",
                        "blocker": {"kind": "next_action", "action": "dispatch worker"}
                    }]
                }
            }),
            None,
            "seed-board-c2",
        )
        .unwrap();

        // 1. Delegate with board_task_keys + review_spec -> syncs board row to in_progress + active_dispatch
        //    AND persists `_delegatedWorkerScope` into worker conversation settings!
        let st_coord = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-coord-c2",
            task_id: "t-coord",
            turn_id: "turn-coord",
            call_id: "call-del-1",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_coord = CoordinationContext {
            storage: &st_coord,
            workspace: &proj,
            data_root: Some(&data_root),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj_str),
            channel_outbox_wake: None,
        };
        let cancel_token = CancelToken::new();
        let ToolRun::Finished {
            output: del_out,
            is_error: false,
        } = tool_delegate_project_work(
            &cc_coord,
            &json!({
                "title": "Build feature 1",
                "objective": "Add feature_1.txt",
                "board_task_keys": ["tk-feature-1"],
                "review": {
                    "subject": "Check feature_1.txt",
                    "reviewers": [{"role": "correctness"}]
                }
            }),
            &cancel_token,
        )
        else {
            panic!("delegate_project_work must succeed");
        };
        let del_val: Value = serde_json::from_str(&del_out).unwrap();
        let asgn_id = del_val["assignment_id"].as_str().unwrap().to_owned();
        let worker_conv_id = del_val["worker_conversation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let loop_id = del_val["review_loop_id"].as_str().unwrap().to_owned();
        let worker_ws = del_val["workspace"].as_str().unwrap().to_owned();

        // Verify `_delegatedWorkerScope` is persisted into worker conversation settings!
        let wdoc = read_conversation_doc(&client, 7, &worker_conv_id, false).unwrap();
        let wsettings = wdoc
            .get("settings")
            .or_else(|| wdoc.pointer("/metadata/settings"))
            .unwrap();
        assert!(
            wsettings
                .get(DELEGATED_WORKER_SCOPE_KEY)
                .is_some_and(Value::is_object),
            "worker settings must persist _delegatedWorkerScope: {wsettings}"
        );

        // Verify Task Board auto-synced to `in_progress` + `active_dispatch`!
        let board_after_del = record_get(&client, 7, board_ns, &board_key).unwrap();
        assert_eq!(
            board_after_del["value"]["board"]["tasks"][0]["status"],
            json!("in_progress")
        );
        assert_eq!(
            board_after_del["value"]["board"]["tasks"][0]["blocker"]["assignmentId"],
            json!(asgn_id)
        );

        // 2. Worker writes a file and settles -> auto-checkpoints, clears dead active_dispatch on board,
        //    AND automatically advances the review loop from authoring -> reviewing (spawning reviewer)!
        std::fs::write(Path::new(&worker_ws).join("feature_1.txt"), "done\n").unwrap();
        let scope = wsettings.get(DELEGATED_WORKER_SCOPE_KEY).unwrap().clone();
        settle_delegated_worker_attempt(
            &client,
            7,
            &worker_conv_id,
            del_val["attempt_id"].as_str(),
            &scope,
            "completed",
            "Implemented feature_1.txt",
            None,
            &data_root,
            None,
        );
        let board_after_settle = record_get(&client, 7, board_ns, &board_key).unwrap();
        assert_eq!(
            board_after_settle["value"]["board"]["tasks"][0]["blocker"]["kind"],
            json!("next_action"),
            "settlement must clear dead active_dispatch blocker on linked board row: {board_after_settle}"
        );
        let loop_key = review_loop_key(7, &proj_str, &loop_id);
        let loop_after_settle = record_get(&client, 7, REVIEW_LOOP_NAMESPACE, &loop_key).unwrap();
        let rounds = loop_after_settle["value"]["rounds"].as_array().unwrap();
        assert_eq!(
            rounds.len(),
            1,
            "settlement must auto-advance review loop into round 1 reviewing without manual poll: {loop_after_settle}"
        );
        assert_eq!(rounds[0]["reviewers"].as_array().unwrap().len(), 1);

        // 3. Review accept+land auto-completes the board row with valid single-line evidence!
        let ToolRun::Finished {
            output: acc_out,
            is_error: false,
        } = tool_review_project_work(
            &cc_coord,
            &json!({
                "assignment_id": asgn_id,
                "action": "accept",
                "land": true,
            }),
        )
        else {
            panic!("review_project_work(accept, land=true) must succeed after auto-checkpoint");
        };
        let acc_val: Value = serde_json::from_str(&acc_out).unwrap();
        assert_eq!(acc_val["landed"], json!(true), "{acc_val}");
        let board_after_accept = record_get(&client, 7, board_ns, &board_key).unwrap();
        assert_eq!(
            board_after_accept["value"]["board"]["tasks"][0]["status"],
            json!("completed"),
            "{board_after_accept}"
        );
        assert!(
            board_after_accept["value"]["board"]["tasks"][0]["evidence"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{board_after_accept}"
        );

        // 4. Seed a legacy historical accepted assignment (with acceptance_criteria, NO acceptance_results):
        //    `finish_project_request(outcome="complete")` MUST succeed without being bricked by legacy rows!
        record_put(
            &client,
            7,
            WORKER_ASSIGNMENT_NAMESPACE,
            &worker_assignment_key(7, "asgn-legacy-2026-12-01"),
            json!({
                "owner": 7,
                "assignment_id": "asgn-legacy-2026-12-01",
                "parent_conversation_id": "conv-coord-c2",
                "project_path": proj_str,
                "title": "Legacy closed work",
                "acceptance_criteria": "Legacy check",
                "status": "completed",
                "review_status": "accepted",
                "updated_at_ms": 1_700_000_000_000u64,
            }),
            None,
            "seed-legacy-asgn",
        )
        .unwrap();
        let ToolRun::Finished {
            output: fin_out,
            is_error: false,
        } = tool_finish_project_request(
            &cc_coord,
            &json!({"outcome": "complete", "summary": "All current board tasks verified"}),
        )
        else {
            panic!("legacy closed assignment without acceptance_results must not brick finish_project_request");
        };
        assert!(fin_out.contains("\"ok\":true"), "{fin_out}");

        // 5. `request_user_decision`: topicKey dedup + integer createdAtMs + single wake (NO double-wake
        //    when Global Router already holds an active `WaitingForUser` conversation_watch)!
        let watch_ns = tofu_contracts::conversation_supervision::WATCH_NAMESPACE;
        record_put(
            &client,
            7,
            watch_ns,
            "7:watch-router-all",
            json!({
                "watchId": "watch-router-all",
                "owner": 7,
                "subscriberConvId": "conv-router-c2",
                "targets": ["*"],
                "events": ["waiting_for_user"],
                "active": true,
            }),
            None,
            "seed-router-watch-c2",
        )
        .unwrap();
        let router_turns_before = client
            .query(
                "turn.list",
                json!({"conversation_id": "conv-router-c2", "user_id": 7, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .unwrap()
            .as_array()
            .map_or(0, Vec::len);
        // Blocking human gate on ProjectCoordinatorL1 must still refuse before entry.
        let blocking_refused = tool_request_user_decision(
            &cc_coord,
            &json!({
                "question": "Block forever?",
                "blocking": true,
            }),
        );
        assert!(
            matches!(blocking_refused, ToolRun::RefusedBeforeEntry { .. }),
            "L1 blocking decision must still be refused: {blocking_refused:?}"
        );

        let ToolRun::Finished {
            output: q1_out,
            is_error: false,
        } = tool_request_user_decision(
            &cc_coord,
            &json!({
                "question": "Ship to staging?",
                "topic_key": "deploy-staging",
                "options": ["Yes", "No"]
            }),
        )
        else {
            panic!("request_user_decision must succeed");
        };
        let q1: Value = serde_json::from_str(&q1_out).unwrap();
        assert_eq!(q1["deduped"], json!(false), "{q1}");
        assert_eq!(q1["topic_key"], json!("deploy-staging"));
        assert_eq!(q1["relay_channel"], json!("conversation_watch"), "{q1}");
        assert!(q1["decision"]["createdAtMs"].as_u64().unwrap_or(0) > 0);
        let router_turns_after = client
            .query(
                "turn.list",
                json!({"conversation_id": "conv-router-c2", "user_id": 7, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .unwrap()
            .as_array()
            .map_or(0, Vec::len);
        // Track B + Track C unified invariant: Global Router WaitingForUser watch
        // routes into `lead.inbox.v1` + a single coalesced `lead-inbox-wake:*`
        // queue item (0 direct turn.create_pair pairs, never double-waking via
        // both direct relay and watch).
        assert_eq!(
            router_turns_after - router_turns_before,
            0,
            "Global Router with WaitingForUser watch must use Lead Inbox instead of direct turn.create_pair double-wake"
        );
        let router_inbox =
            super::super::super::lead_inbox::list_unread_lead_inbox(&client, 7, "conv-router-c2")
                .unwrap();
        assert_eq!(
            router_inbox.len(),
            1,
            "Global Router Lead Inbox must hold exactly ONE unread watch item: {router_inbox:?}"
        );
        let router_queue = client
            .query(
                "queue.list",
                json!({"conv_id": "conv-router-c2", "user_id": 7}).as_object(),
                None,
                None,
            )
            .unwrap();
        let router_queue_rows = router_queue
            .as_array()
            .or_else(|| router_queue.get("items").and_then(Value::as_array))
            .map_or(0, Vec::len);
        assert_eq!(
            router_queue_rows, 1,
            "Global Router must have exactly ONE coalesced lead-inbox-wake queue item: {router_queue}"
        );

        // Repeat call with same topic_key dedups cleanly!
        let ToolRun::Finished {
            output: q2_out,
            is_error: false,
        } = tool_request_user_decision(
            &cc_coord,
            &json!({
                "question": "Ship to staging?",
                "topic_key": "deploy-staging",
            }),
        )
        else {
            panic!("deduped request_user_decision must succeed");
        };
        let q2: Value = serde_json::from_str(&q2_out).unwrap();
        assert_eq!(q2["deduped"], json!(true), "{q2}");
        assert_eq!(q2["question_id"], q1["question_id"]);

        // 6. Stalled board in `maybe_revive_coordinator_board` emits durable `router.owner.attention.v1`!
        let stalled_proj = db.root.join("proj-stalled-c2");
        std::fs::create_dir_all(&stalled_proj).unwrap();
        let stalled_proj_str = normalize_project_path(&stalled_proj.to_string_lossy());
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "conv-stalled-c2",
                    "user_id": 7,
                    "title": "conv-stalled-c2",
                    "created_at": 1_700_000_000_000u64,
                    "settings": {"model": "test-model", "projectPath": stalled_proj_str, "sessionRole": "project_coordinator_l1"},
                })
                .as_object(),
                Some("create-conv-stalled-c2"),
                None,
            )
            .unwrap();
        let stalled_binding = record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, &stalled_proj_str),
            json!({"owner": 7, "projectPath": stalled_proj_str, "conversationId": "conv-stalled-c2", "availability": "available"}),
            None,
            "bind-stalled-c2",
        )
        .unwrap();
        let stalled_binding_rev = stalled_binding["version"].as_u64().unwrap();
        let stalled_board_key = tofu_turn_lifecycle::progress::head_key(7, &stalled_proj_str);
        record_put(
            &client,
            7,
            board_ns,
            &stalled_board_key,
            json!({
                "scope": {
                    "owner": 7,
                    "projectPath": stalled_proj_str,
                    "coordinatorId": "conv-stalled-c2",
                    "bindingRevision": stalled_binding_rev,
                },
                "taskKeys": ["tk-stuck"],
                "board": {
                    "revision": 99,
                    "updatedAt": 1_700_000_099_000u64,
                    "summary": "Stuck board",
                    "tasks": [{
                        "title": "Stuck ready task",
                        "status": "pending",
                        "blocker": {"kind": "next_action", "action": "run stuck step"}
                    }]
                }
            }),
            None,
            "seed-stuck-revival-board",
        )
        .unwrap();
        // Mark revival already enqueued for revision 99 so next call hits stalled path!
        record_put(
            &client,
            7,
            BOARD_REVIVAL_NAMESPACE,
            "7:conv-stalled-c2:99",
            json!({"outcome": "revival_enqueued", "boardRevision": 99}),
            None,
            "seed-revival-prev",
        )
        .unwrap();
        let outcome = maybe_revive_coordinator_board(
            &client,
            7,
            "conv-stalled-c2",
            Some(&stalled_proj_str),
            Some(&data_root),
        );
        assert!(
            matches!(
                outcome,
                CoordinatorBoardRevivalOutcome::StalledSignal { .. }
            ),
            "expected StalledSignal, got {outcome:?}"
        );
        let attn_rows = record_list_all(
            &client,
            7,
            tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE,
            Some("7:board-stalled-"),
        )
        .unwrap();
        assert_eq!(
            attn_rows.len(),
            1,
            "stalled coordinator board must emit durable router.owner.attention.v1 record: {attn_rows:?}"
        );
        assert_eq!(
            attn_rows[0]["value"]["kind"],
            json!("coordinator_board_stalled")
        );
    }
}
