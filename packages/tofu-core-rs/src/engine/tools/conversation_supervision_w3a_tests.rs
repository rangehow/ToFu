use std::io::{BufRead, BufReader, PipeWriter};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde_json::{json, Map, Value};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

use super::*;
use crate::engine::storage_v2::{retire_attempt_interrupted, StorageIdentity};

const CS_W3A_SECRET: &[u8] = b"w3a-conv-supervision-secret-0123456789";
static CS_W3A_SEQ: AtomicU64 = AtomicU64::new(1);

struct CsW3aDb {
    root: PathBuf,
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner: u64,
}

impl CsW3aDb {
    fn start(label: &str, owner: u64) -> Self {
        let seq = CS_W3A_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("tofu-w3a-cs-{label}-{}-{seq}", std::process::id()));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&root).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut CS_W3A_SECRET.to_vec()).unwrap();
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
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                CS_W3A_SECRET,
                self.owner,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for CsW3aDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn try_resume_failed_turn_in_place_loads_tail_turns_when_derive_messages_is_false() {
    let owner = 51u64;
    let db = CsW3aDb::start("resume", owner);
    let client = db.client();
    let conv_id = "conv-w3a-resume-1";
    let now_ms = 1_750_000_000_000u64;

    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": owner,
                "command_id": "cs-w3a-pair-1",
                "input_projection": {"content": "Run full verification"},
                "config": {"model": "test-model"},
                "now": now_ms,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "W3A resume test",
                    "createdAt": now_ms,
                    "settings": {"model": "test-model"},
                },
            })
            .as_object(),
            Some("cs-w3a-pair-1"),
            None,
        )
        .unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("task-{attempt_id}");
    let base_rev = pair["turn"]["projectionRevision"].as_u64().unwrap_or(0);

    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": attempt_id,
                "task_id": task_id,
                "user_id": owner,
            })
            .as_object(),
            Some("cs-w3a-bind-1"),
            None,
        )
        .unwrap();

    let identity = StorageIdentity {
        owner_user_id: owner,
        conversation_id: conv_id.to_owned(),
        task_id,
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
    };
    let mut proj = Map::new();
    proj.insert("role".into(), json!("assistant"));
    proj.insert(
        "content".into(),
        json!("partial output before interruption"),
    );
    retire_attempt_interrupted(
        &client,
        &identity,
        base_rev,
        proj,
        1,
        "provider_error",
        now_ms + 1_000,
        None,
        "cs-w3a-retire-1",
    )
    .unwrap();

    // Confirm `derive_messages=false` returns empty `messages` (the old dead code path).
    let raw_doc = read_conversation_doc(&client, owner, conv_id, false).unwrap();
    assert!(
        raw_doc
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "derive_messages=false must not populate messages"
    );

    // `try_resume_failed_turn_in_place` must load the newest Turn via `read_conversation_tail_turns`
    // and dispatch a real successor attempt in place.
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!("test-model"));
    let resumed = try_resume_failed_turn_in_place(&client, owner, conv_id, &cfg, "cs-w3a-res-1")
        .expect("interrupted resumable assistant turn must resume in place");
    assert_eq!(resumed["ok"], json!(true));
    assert_eq!(resumed["status"], json!("resumed"));
    assert_eq!(resumed["turn_id"], json!(turn_id));
    let new_attempt_id = resumed["attempt_id"].as_str().unwrap();
    assert!(!new_attempt_id.is_empty() && new_attempt_id != attempt_id);
}
