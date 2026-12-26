use std::io::{BufRead, BufReader, PipeWriter, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde_json::{json, Map, Value};
use tofu_contracts::storage_protocol::{read_frame, write_frame, Message, Response};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

use super::super::*;
use crate::engine::tools::storage_tools::StorageToolContext;
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

const W3A_TENANT_ID: u64 = 1;
const W3A_SECRET: &[u8] = b"w3a-coord-runtime-test-secret-0123456789";
static W3A_SEQ: AtomicU64 = AtomicU64::new(1);

struct W3aDb {
    root: PathBuf,
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner: u64,
}

impl W3aDb {
    fn start(label: &str, owner: u64) -> Self {
        let seq = W3A_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "tofu-w3a-coord-{label}-{}-{seq}",
            std::process::id()
        ));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&root).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let cfg = DaemonConfig::new(
            &db_dir,
            owner,
            Some(W3A_TENANT_ID),
            &mut W3A_SECRET.to_vec(),
        )
        .unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            let _ = serve_supervised(cfg, reader, &mut writer);
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let info: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            lease: Some(lease),
            worker: Some(worker),
            port: info["port"].as_u64().unwrap() as u16,
            owner,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        self.client_on_port(self.port)
    }

    fn client_on_port(&self, port: u16) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                W3A_SECRET,
                self.owner,
                Some(W3A_TENANT_ID),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for W3aDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Proxies storage.v2 frames and injects a single `database_conflict` on the
/// first `record.put` targeting `conflict_namespace` to verify CAS retries.
struct ConflictOnceProxy {
    port: u16,
    stop: Arc<AtomicBool>,
    injected: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ConflictOnceProxy {
    fn start(backend_port: u16, conflict_namespace: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let injected = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let injected_bg = Arc::clone(&injected);
        let accept_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let Ok((mut downstream, _)) = listener.accept() else {
                    break;
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let injected_conn = Arc::clone(&injected_bg);
                thread::spawn(move || {
                    let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", backend_port)) else {
                        return;
                    };
                    let _ = downstream.set_nodelay(true);
                    let _ = upstream.set_nodelay(true);
                    while let Ok(msg) = read_frame(&mut downstream) {
                        if let Message::Request(ref req) = msg {
                            let payload_val = serde_json::from_slice::<Value>(&req.payload)
                                .unwrap_or(Value::Null);
                            let matches = req.operation == "record.put"
                                && payload_val.get("namespace").and_then(Value::as_str)
                                    == Some(conflict_namespace);
                            if matches && !injected_conn.swap(true, Ordering::AcqRel) {
                                let err_resp = Message::Response(Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: Vec::new(),
                                    status: 409,
                                    error_code: Some("database_conflict".into()),
                                    error_message: Some("injected one-shot CAS conflict".into()),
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
                        if write_frame(&mut upstream, &msg).is_err() || upstream.flush().is_err() {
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
            injected,
            accept_thread: Some(accept_thread),
        }
    }
}

impl Drop for ConflictOnceProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git_ok(dir, &["init"]);
    git_ok(dir, &["config", "user.email", "w3a@example.test"]);
    git_ok(dir, &["config", "user.name", "W3A Test"]);
    std::fs::write(dir.join("README.md"), "# w3a\n").unwrap();
    git_ok(dir, &["add", "README.md"]);
    git_ok(dir, &["commit", "-m", "initial"]);
    git_ok(dir, &["rev-parse", "HEAD"])
}

#[test]
fn owner_lifecycle_delegation_and_restart_approval_fail_closed() {
    let owner = 41u64;
    let db = W3aDb::start("owner-lc", owner);
    let client = db.client();
    let storage = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: "router-41",
        task_id: "t-41",
        turn_id: "turn-41",
        call_id: "c-41",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &storage,
        workspace: &db.root,
        data_root: Some(&db.root),
        role: SessionRole::GlobalRouterL0,
        registry: None,
        human_gates: None,
        bound_project_path: None,
        channel_outbox_wake: None,
    };
    let approvals = db.root.join("lifecycle_approvals.json");

    // 1. Missing file fails closed.
    assert!(super::check_owner_standing_delegation(&cc, "restart").is_err());

    // 2. Missing `delegations` fails closed.
    std::fs::write(&approvals, json!({"records": []}).to_string()).unwrap();
    assert!(super::check_owner_standing_delegation(&cc, "restart").is_err());

    // 3. Missing owner entry fails closed.
    std::fs::write(
        &approvals,
        json!({"delegations": {"999": {"state": "granted", "scopes": ["restart"]}}}).to_string(),
    )
    .unwrap();
    assert!(super::check_owner_standing_delegation(&cc, "restart").is_err());

    // 4. Missing `scopes` fails closed even when `state == "granted"`.
    std::fs::write(
        &approvals,
        json!({"delegations": {owner.to_string(): {"state": "granted"}}}).to_string(),
    )
    .unwrap();
    assert!(super::check_owner_standing_delegation(&cc, "restart").is_err());

    // 5. Explicit matching scope succeeds.
    std::fs::write(
        &approvals,
        json!({"delegations": {owner.to_string(): {"state": "granted", "scopes": ["restart"]}}})
            .to_string(),
    )
    .unwrap();
    assert!(super::check_owner_standing_delegation(&cc, "restart").is_ok());

    // 6. Restart approval MUST match `owner_user_id` explicitly (no cross-owner or ownerless reuse).
    std::fs::write(
        &approvals,
        json!({
            "records": [
                {"id": "appr-no-owner", "action": "restart", "status": "approved"},
                {"id": "appr-other", "action": "restart", "status": "approved", "owner_user_id": 99},
                {"id": "appr-match", "action": "restart", "status": "approved", "owner_user_id": owner},
                {"id": "appr-via-subj", "action": "restart", "status": "approved", "decided_via": {"subject": format!("user:{owner}")}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        super::verify_restart_lifecycle_approval(&db.root, owner, Some("appr-no-owner")).is_err()
    );
    assert!(super::verify_restart_lifecycle_approval(&db.root, owner, Some("appr-other")).is_err());
    assert_eq!(
        super::verify_restart_lifecycle_approval(&db.root, owner, Some("appr-match")).unwrap(),
        "appr-match"
    );
    assert_eq!(
        super::verify_restart_lifecycle_approval(&db.root, owner, Some("appr-via-subj")).unwrap(),
        "appr-via-subj"
    );
}

#[test]
fn worker_settlement_retries_cas_protects_successor_wip_and_cleans_merged_completed_worktree() {
    let owner = 42u64;
    let db = W3aDb::start("settle", owner);
    let proxy = ConflictOnceProxy::start(db.port, WORKER_ASSIGNMENT_NAMESPACE);
    let client = db.client_on_port(proxy.port);
    let direct_client = db.client();
    let repo = db.root.join("repo");
    let data_root = db.root.join("data");
    std::fs::create_dir_all(&data_root).unwrap();
    let base_sha = init_git_repo(&repo);
    let repo_str = normalize_project_path(&repo.to_string_lossy());

    // A. CAS retry on `database_conflict` succeeds instead of abandoning settlement.
    let cas_aid = "asgn-w3a-cas";
    record_put(
        &direct_client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &worker_assignment_key(owner, cas_aid),
        json!({
            "assignment_id": cas_aid,
            "owner": owner,
            "parent_conversation_id": "coord-42",
            "worker_conversation_id": "worker-cas-1",
            "project_path": repo_str,
            "workspace": repo_str,
            "status": "running",
            "attempt_id": "att-cas-1",
            "read_only": true,
        }),
        Some(0),
        "seed-cas-asgn",
    )
    .unwrap();
    settle_delegated_worker_attempt(
        &client,
        owner,
        "worker-cas-1",
        Some("att-cas-1"),
        &json!({
            "owner": owner,
            "assignmentId": cas_aid,
            "parentConversationId": "coord-42",
            "projectPath": repo_str,
            "workspace": repo_str,
            "readOnly": true,
            "title": "CAS retry test",
        }),
        "completed",
        "All checks passed.",
        None,
        &data_root,
        None,
    );
    assert!(
        proxy.injected.load(Ordering::Acquire),
        "proxy must have injected a real database_conflict"
    );
    let (_, cas_doc, _) = find_assignment(&direct_client, owner, cas_aid)
        .unwrap()
        .unwrap();
    assert_eq!(cas_doc["status"], json!("completed"));
    assert_eq!(cas_doc["settled_attempt_id"], json!("att-cas-1"));

    // B. Stale predecessor settlement NEVER auto-checkpoints live successor's WIP edits.
    let stale_aid = "asgn-w3a-stale";
    let (stale_ws, stale_branch, stale_base) =
        prepare_worker_workspace_from_ref(&repo, Some(&data_root), stale_aid, true, false, None)
            .unwrap();
    let stale_ws_str = stale_ws.to_string_lossy().into_owned();
    let stale_branch_str = stale_branch.unwrap();
    std::fs::write(stale_ws.join("successor_wip.txt"), "unfinished work\n").unwrap();
    record_put(
        &direct_client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &worker_assignment_key(owner, stale_aid),
        json!({
            "assignment_id": stale_aid,
            "owner": owner,
            "parent_conversation_id": "coord-42",
            "worker_conversation_id": "worker-stale",
            "project_path": repo_str,
            "workspace": stale_ws_str,
            "branch": stale_branch_str,
            "base_commit": stale_base,
            "status": "running",
            "attempt_id": "att-live-2",
            "restart_predecessors": ["att-stale-1"],
        }),
        Some(0),
        "seed-stale-asgn",
    )
    .unwrap();
    settle_delegated_worker_attempt(
        &direct_client,
        owner,
        "worker-stale",
        Some("att-stale-1"),
        &json!({
            "owner": owner,
            "assignmentId": stale_aid,
            "parentConversationId": "coord-42",
            "projectPath": repo_str,
            "workspace": stale_ws_str,
            "branch": stale_branch_str,
            "baseCommit": stale_base,
            "title": "Stale predecessor",
        }),
        "completed",
        "Late stale settlement",
        None,
        &data_root,
        None,
    );
    assert_eq!(
        git_ok(&stale_ws, &["rev-parse", "HEAD"]),
        base_sha,
        "stale predecessor must NOT auto-checkpoint successor's WIP"
    );
    assert!(
        !git_ok(&stale_ws, &["status", "--porcelain"]).is_empty(),
        "successor_wip.txt must remain uncommitted"
    );

    // C. `"completed"` settlement cleans up a merged managed worktree while retaining unmerged ones.
    let merged_aid = "asgn-w3a-merged";
    let (merged_ws, merged_branch, merged_base) =
        prepare_worker_workspace_from_ref(&repo, Some(&data_root), merged_aid, true, false, None)
            .unwrap();
    let merged_branch_str = merged_branch.unwrap();
    std::fs::write(merged_ws.join("merged_ok.txt"), "done\n").unwrap();
    git_ok(&merged_ws, &["add", "merged_ok.txt"]);
    git_ok(&merged_ws, &["commit", "-m", "worker commit"]);
    git_ok(&repo, &["merge", "--ff-only", &merged_branch_str]);
    record_put(
        &direct_client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &worker_assignment_key(owner, merged_aid),
        json!({
            "assignment_id": merged_aid,
            "owner": owner,
            "parent_conversation_id": "coord-42",
            "worker_conversation_id": "worker-merged",
            "project_path": repo_str,
            "workspace": merged_ws.to_string_lossy(),
            "branch": merged_branch_str,
            "base_commit": merged_base,
            "status": "running",
            "attempt_id": "att-merged-1",
        }),
        Some(0),
        "seed-merged-asgn",
    )
    .unwrap();
    settle_delegated_worker_attempt(
        &direct_client,
        owner,
        "worker-merged",
        Some("att-merged-1"),
        &json!({
            "owner": owner,
            "assignmentId": merged_aid,
            "parentConversationId": "coord-42",
            "projectPath": repo_str,
            "workspace": merged_ws.to_string_lossy(),
            "branch": merged_branch_str,
            "baseCommit": merged_base,
            "title": "Merged worker",
        }),
        "completed",
        "Merged cleanly",
        None,
        &data_root,
        None,
    );
    assert!(
        !merged_ws.exists(),
        "merged managed worktree must be cleaned up on completed settlement"
    );
}

#[test]
fn cancel_project_work_settles_inactive_and_git_worktrees_fail_closed() {
    let owner = 43u64;
    let db = W3aDb::start("cancel-wt", owner);
    let client = db.client();
    let repo = db.root.join("repo");
    let data_root = db.root.join("data");
    std::fs::create_dir_all(&data_root).unwrap();
    let _base_sha = init_git_repo(&repo);
    let repo_str = normalize_project_path(&repo.to_string_lossy());

    // 1. `tool_cancel_project_work` leaves cancelled assignment settled (NOT stuck active).
    let aid = "asgn-w3a-cancel";
    record_put(
        &client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &worker_assignment_key(owner, aid),
        json!({
            "assignment_id": aid,
            "owner": owner,
            "parent_conversation_id": "coord-43",
            "worker_conversation_id": "worker-43",
            "project_path": repo_str,
            "workspace": repo_str,
            "status": "running",
            "attempt_id": "att-cancel-1",
        }),
        Some(0),
        "seed-cancel-asgn",
    )
    .unwrap();
    let storage = StorageToolContext {
        client: &client,
        owner_user_id: owner,
        conversation_id: "coord-43",
        task_id: "t-43",
        turn_id: "turn-43",
        call_id: "c-43",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &storage,
        workspace: &repo,
        data_root: Some(&data_root),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: Some(&repo_str),
        channel_outbox_wake: None,
    };
    let ToolRun::Finished {
        output,
        is_error: false,
    } = tool_cancel_project_work(&cc, &json!({"assignment_id": aid, "reason": "superseded"}))
    else {
        panic!("cancel_project_work must succeed");
    };
    assert!(output.contains("\"status\":\"cancelled\""), "{output}");
    let (_, doc, _) = find_assignment(&client, owner, aid).unwrap().unwrap();
    assert_eq!(doc["status"], json!("cancelled"));
    assert_eq!(doc["settled_attempt_id"], json!("att-cancel-1"));
    assert!(
        !tofu_contracts::worker_assignment::assignment_record_is_active(&doc),
        "cancelled assignment with no live turn must not remain active: {doc}"
    );

    // 2. Explicit unresolvable `base_ref` fails closed (never falls back to HEAD).
    let err = prepare_worker_workspace_from_ref(
        &repo,
        Some(&data_root),
        "asgn-bad-ref",
        true,
        false,
        Some("refs/heads/nonexistent-w3a-branch"),
    )
    .unwrap_err();
    assert!(
        err.contains("nonexistent-w3a-branch"),
        "expected explicit base_ref failure, got: {err}"
    );

    // 3. Existing unvalidated `worktree_dir` fails closed instead of blind reuse.
    let rogue_dir = data_root.join("worktrees").join("asgn-rogue-dir");
    std::fs::create_dir_all(&rogue_dir).unwrap();
    std::fs::write(rogue_dir.join("decoy.txt"), "not a git worktree\n").unwrap();
    let reuse_err = prepare_worker_workspace_from_ref(
        &repo,
        Some(&data_root),
        "asgn-rogue-dir",
        true,
        false,
        None,
    )
    .unwrap_err();
    assert!(
        reuse_err.contains("Refusing to reuse invalid existing worktree"),
        "expected existing-dir validation error, got: {reuse_err}"
    );
}

#[test]
fn project_mailbox_segment_seal_idempotency_sealed_drain_and_reviewer_facts_fail_closed() {
    let owner = 44u64;
    let db = W3aDb::start("mailbox-facts", owner);
    let client = db.client();
    let proj = db.root.join("proj-mb");
    std::fs::create_dir_all(&proj).unwrap();
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    let conv_id = "coord-mb-44";
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let per_segment = tofu_turn_lifecycle::project_mailbox_write::limit("messagesPerSegment");
    let mailbox =
        tofu_turn_lifecycle::project_domain::mailbox_binding_key(owner as i64, &proj_str, conv_id);

    // Seed `per_segment + 1` arrival tickets AND pre-write `segment:0` with the first `per_segment`
    // messages to simulate a crashed prior seal (forcing `database_conflict` on `segment:0` create).
    let total = per_segment + 1;
    let mut seg0_messages = Vec::new();
    for ticket in 1..=total {
        let msg = json!({
            "id": format!("msg-{ticket:04}"),
            "ticket": ticket,
            "state": "submitted",
            "revision": 1,
            "text": format!("burst message #{ticket}"),
            "from": {"conversationId": "sender-1", "projectPath": proj_str, "role": "project_coordinator_l1"},
            "to": {"conversationId": conv_id, "projectPath": proj_str},
            "createdAtMs": 1_750_000_000_000u64 + ticket as u64,
        });
        if ticket <= per_segment {
            seg0_messages.push(msg.clone());
        }
        record_put(
            &client,
            owner,
            ns,
            &format!("{mailbox}:arrival:{ticket}"),
            msg,
            Some(0),
            &format!("seed-arr-{ticket}"),
        )
        .unwrap();
        record_put(
            &client,
            owner,
            ns,
            &format!("{mailbox}:tickets"),
            json!({"count": ticket}),
            Some((ticket - 1) as u64),
            &format!("seed-tkt-{ticket}"),
        )
        .unwrap();
    }
    record_put(
        &client,
        owner,
        ns,
        &format!("{mailbox}:segment:0"),
        json!({"index": 0, "messages": seg0_messages}),
        Some(0),
        "seed-preexisting-seg0",
    )
    .unwrap();

    // `absorb_mailbox_arrivals` must reconcile the pre-existing `segment:0` idempotently.
    let (_mb, head, _ver) = absorb_mailbox_arrivals(&client, owner, &proj_str, conv_id)
        .expect("idempotent segment seal must recover from database_conflict");
    assert_eq!(head["sealed"], json!(1));
    assert_eq!(head["open"].as_array().unwrap().len(), 1);

    // `drain_pending_project_mailbox` must drain unread `"submitted"` messages across BOTH
    // sealed `segment:0` and `head["open"]` without losing burst messages!
    let mut drained_total = 0usize;
    for _ in 0..32 {
        let batch = drain_pending_project_mailbox(&client, owner, &proj_str, conv_id);
        if batch.is_empty() {
            break;
        }
        drained_total += batch.len();
    }
    assert_eq!(
        drained_total, total,
        "all sealed + open submitted messages must be drained"
    );
    let head_after = record_get(&client, owner, ns, &mailbox).unwrap()["value"].clone();
    assert_eq!(head_after["drainedSealed"], json!(1));

    // `verify_reviewer_facts_in_storage`: fail closed when missing, require `.all(...)`, reject derived.
    let rev_conv = "rev-conv-44";
    assert!(
        verify_reviewer_facts_in_storage(&client, owner, rev_conv, &[("wf_a".into(), 1)]).is_err(),
        "missing working facts record must fail closed"
    );
    let tenant = client.tenant_id().map(|id| id.to_string());
    let scoped = tofu_contracts::working_facts_records::ScopedRecord::new(
        owner,
        tenant.as_deref(),
        rev_conv,
        sha256_hex,
    );
    let mut doc = Map::new();
    doc.insert(
        "facts".into(),
        json!({
            "wf_a": {"revision": 1, "kind": "observation"},
            "wf_derived": {"revision": 1, "kind": "derived"}
        }),
    );
    let prepared = scoped.prepare_write(doc, 0, sha256_hex).unwrap();
    client
        .command(
            "record.put",
            Some(&prepared.request),
            Some(&prepared.command_id),
            None,
        )
        .unwrap();
    assert!(
        verify_reviewer_facts_in_storage(
            &client,
            owner,
            rev_conv,
            &[("wf_a".into(), 1), ("wf_missing".into(), 1)],
        )
        .is_err(),
        "partial fact match must fail (.all, not .any)"
    );
    assert!(
        verify_reviewer_facts_in_storage(&client, owner, rev_conv, &[("wf_derived".into(), 1)])
            .is_err(),
        "derived fact must not certify REVIEW_FACT"
    );
    assert!(
        verify_reviewer_facts_in_storage(&client, owner, rev_conv, &[("wf_a".into(), 1)]).is_ok()
    );
}
