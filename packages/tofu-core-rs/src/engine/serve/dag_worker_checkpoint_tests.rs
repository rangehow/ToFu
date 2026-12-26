use super::{persist_dag_worker_checkpoint, DagWorkerCheckpointError};
use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const OWNER: u64 = 7;
const CONVERSATION_ID: &str = "conv-dag-checkpoint";
const TURN_ID: &str = "turn-dag-checkpoint";
const ATTEMPT_ID: &str = "att-dag-checkpoint";

struct Checkout {
    root: PathBuf,
    repo: PathBuf,
    base: String,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_checkout(tag: &str) -> Checkout {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "tofu-dag-checkpoint-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("create repo dirs");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "test@example.test"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "# repo\n").expect("write readme");
    std::fs::write(repo.join("src/a.txt"), "base\n").expect("write scoped file");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("src/a.txt"), "changed\n").expect("modify scoped file");
    Checkout { root, repo, base }
}

fn attempt_config(checkout: &Checkout) -> Map<String, Value> {
    json!({
        "workspace": checkout.repo.to_string_lossy(),
        "dagWorktreeBase": checkout.base,
        "writeScopes": ["src"],
        "dagNodeId": "node-1",
        "dagRevision": 5,
    })
    .as_object()
    .cloned()
    .expect("attempt config object")
}

fn turn_doc(projection_revision: u64) -> Value {
    json!({
        "turnId": TURN_ID,
        "conversationId": CONVERSATION_ID,
        "status": "completed",
        "projectionRevision": projection_revision,
        "projection": {
            "content": "done",
            "toolRounds": [],
        },
    })
}

#[test]
fn dag_worker_checkpoint_record_get_failure_returns_error() {
    let checkout = init_checkout("record-get-fail");
    let mock = MockStorage::start("dg-record-get-fail", |req, _idx| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(turn_doc(3)),
            "turn.projection.update" => MockReply::Ok(json!({})),
            "record.get" => MockReply::Err("database_forbidden", "record.get refused"),
            "record.put" => MockReply::Ok(json!({"version": 1})),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let result = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    );
    assert!(
        matches!(result, Err(DagWorkerCheckpointError::ReceiptRead(_))),
        "record.get failure must return ReceiptRead, got {result:?}"
    );
}

#[test]
fn dag_worker_checkpoint_record_put_failure_returns_error() {
    let checkout = init_checkout("record-put-fail");
    let mock = MockStorage::start("dg-record-put-fail", |req, _idx| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(turn_doc(3)),
            "turn.projection.update" => MockReply::Ok(json!({})),
            "record.get" => MockReply::Ok(json!({"version": 2})),
            "record.put" => MockReply::Err("database_forbidden", "record.put refused"),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let result = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    );
    assert!(
        matches!(result, Err(DagWorkerCheckpointError::ReceiptPersist(_))),
        "record.put failure must return ReceiptPersist, got {result:?}"
    );
}

#[test]
fn dag_worker_checkpoint_projection_update_failure_returns_error() {
    let checkout = init_checkout("projection-fail");
    let mock = MockStorage::start("dg-projection-fail", |req, _idx| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(turn_doc(3)),
            "turn.projection.update" => {
                MockReply::Err("database_forbidden", "turn.projection.update refused")
            }
            "record.get" => MockReply::Ok(json!({"version": 0})),
            "record.put" => MockReply::Ok(json!({"version": 1})),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let result = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    );
    assert!(
        matches!(result, Err(DagWorkerCheckpointError::ProjectionPersist(_))),
        "turn.projection.update failure must return ProjectionPersist, got {result:?}"
    );
    assert!(
        mock.calls("record.put").is_empty(),
        "receipt must not be claimed after projection persistence failed"
    );
}

#[test]
fn dag_worker_checkpoint_success_persists_projection_and_receipt() {
    let checkout = init_checkout("success");
    let mock = MockStorage::start("dg-success", |req, _idx| match req.operation.as_str() {
        "turn.get" => MockReply::Ok(turn_doc(7)),
        "turn.projection.update" => {
            MockReply::Ok(json!({"turn": turn_doc(8), "conversationRevision": 1}))
        }
        "record.get" => MockReply::Ok(json!({"version": 4, "value": {"checkpointSha": "old"}})),
        "record.put" => MockReply::Ok(json!({"version": 5})),
        other => panic!("unexpected storage operation: {other}"),
    });
    let checkpoint_sha = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    )
    .expect("checkpoint persistence succeeds");
    assert_eq!(checkpoint_sha.len(), 40);
    assert!(checkpoint_sha.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(checkpoint_sha, checkout.base);

    let updates = mock.calls("turn.projection.update");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].payload["expected_projection_revision"], json!(7));
    assert_eq!(
        updates[0].payload["projection"]["checkpointSha"],
        json!(checkpoint_sha)
    );
    assert_eq!(updates[0].payload["projection"]["content"], json!("done"));
    assert_eq!(updates[0].payload["preserve_activity"], Value::Bool(true));

    let puts = mock.calls("record.put");
    assert_eq!(puts.len(), 1);
    assert_eq!(
        puts[0].payload["namespace"],
        json!("dag.worker_checkpoint.v1")
    );
    assert_eq!(
        puts[0].payload["key"],
        json!(format!("u{OWNER}:{CONVERSATION_ID}"))
    );
    assert_eq!(puts[0].payload["expected_version"], json!(4));
    assert_eq!(
        puts[0].payload["value"]["checkpointSha"],
        json!(checkpoint_sha)
    );
    assert_eq!(puts[0].payload["value"]["turnId"], json!(TURN_ID));
    assert_eq!(puts[0].payload["value"]["attemptId"], json!(ATTEMPT_ID));
    assert_eq!(puts[0].payload["value"]["nodeId"], json!("node-1"));
    assert_eq!(puts[0].payload["value"]["dagRevision"], json!(5));
    assert_eq!(puts[0].payload["value"]["baseSha"], json!(checkout.base));
    assert_eq!(
        puts[0].payload["value"]["workspace"],
        json!(checkout.repo.to_string_lossy())
    );
    let command_id = puts[0].command_id.as_deref().expect("receipt command id");
    assert!(command_id.starts_with(&format!("dag-checkpoint-rec:{ATTEMPT_ID}:")));
}

#[test]
fn dag_worker_checkpoint_refreshes_receipt_version_on_conflict() {
    let checkout = init_checkout("receipt-conflict");
    let mock = MockStorage::start("dg-receipt-conflict", |req, idx| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(turn_doc(3)),
            "turn.projection.update" => MockReply::Ok(json!({})),
            "record.get" if idx == 0 => MockReply::Ok(json!({"version": 1})),
            "record.get" => MockReply::Ok(json!({"version": 6})),
            "record.put" if idx == 0 => {
                MockReply::Err("database_conflict", "record version changed")
            }
            "record.put" => MockReply::Ok(json!({"version": 7})),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let checkpoint_sha = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    )
    .expect("conflict refresh converges");
    let gets = mock.calls("record.get");
    assert_eq!(gets.len(), 2, "conflict must refresh the version");
    let puts = mock.calls("record.put");
    assert_eq!(puts.len(), 2, "conflict must retry the receipt write");
    assert_eq!(puts[0].payload["expected_version"], json!(1));
    assert_eq!(puts[1].payload["expected_version"], json!(6));
    assert_eq!(
        puts[1].payload["value"]["checkpointSha"],
        json!(checkpoint_sha)
    );
    assert_ne!(puts[0].command_id, puts[1].command_id);
}

#[test]
fn dag_worker_checkpoint_refreshes_projection_revision_on_stale_conflict() {
    let checkout = init_checkout("projection-conflict");
    let mock = MockStorage::start("dg-projection-conflict", |req, idx| {
        match req.operation.as_str() {
            "turn.get" if idx == 0 => MockReply::Ok(turn_doc(3)),
            "turn.get" => MockReply::Ok(turn_doc(5)),
            "turn.projection.update" if idx == 0 => {
                MockReply::Err("turn_projection_stale", "turn projection changed")
            }
            "turn.projection.update" => MockReply::Ok(json!({})),
            "record.get" => MockReply::Ok(json!({"version": 0})),
            "record.put" => MockReply::Ok(json!({"version": 1})),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let checkpoint_sha = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    )
    .expect("projection conflict refresh converges");
    let reads = mock.calls("turn.get");
    assert_eq!(reads.len(), 2, "stale revision must refresh the turn");
    let updates = mock.calls("turn.projection.update");
    assert_eq!(updates.len(), 2, "stale revision must retry the projection");
    assert_eq!(updates[0].payload["expected_projection_revision"], json!(3));
    assert_eq!(updates[1].payload["expected_projection_revision"], json!(5));
    assert_eq!(
        updates[1].payload["projection"]["checkpointSha"],
        json!(checkpoint_sha)
    );
    assert_ne!(updates[0].command_id, updates[1].command_id);
}

#[test]
fn dag_worker_checkpoint_turn_read_failure_returns_error() {
    let checkout = init_checkout("turn-get-fail");
    let mock = MockStorage::start("dg-turn-get-fail", |req, _idx| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Err("database_forbidden", "turn.get refused"),
            "turn.projection.update" => MockReply::Ok(json!({})),
            "record.get" => MockReply::Ok(json!({"version": 0})),
            "record.put" => MockReply::Ok(json!({"version": 1})),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let result = persist_dag_worker_checkpoint(
        mock.ctx(),
        CONVERSATION_ID,
        TURN_ID,
        ATTEMPT_ID,
        &attempt_config(&checkout),
    );
    assert!(
        matches!(result, Err(DagWorkerCheckpointError::ProjectionRead(_))),
        "turn.get failure must return ProjectionRead, got {result:?}"
    );
    assert!(mock.calls("turn.projection.update").is_empty());
    assert!(mock.calls("record.put").is_empty());
}
