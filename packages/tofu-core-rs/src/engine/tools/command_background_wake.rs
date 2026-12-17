//! A recovered command batch enters the existing conversation Turn authority.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Map, Value};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};
use tofu_tasks::background::uuidv5_namespace_url;

use crate::engine::storage_v2::read_attempt;
use crate::engine::types::{Message, Role};

const COMMAND_PREFIX: &str = "background-batch:";
const RECEIPT_IDS: &str = "_nativeBackgroundWakeReceipts";
const BATCH_PROMPT: &str = "The background commands for the previous task have finished. Review the attached results together, complete any remaining work, and give the user one consolidated update.";

const COMPLETION_ATTEMPT_FIELDS: &[&str] = &[
    "assistantMsgId",
    "excludeLast",
    "resumePrefill",
    "contentPrefix",
    "planMode",
];

fn canonical_path_rewrite(value: &Value, mappings: &[(String, String)]) -> Value {
    let Some(s) = value.as_str() else {
        return value.clone();
    };
    let p = Path::new(s);
    if !p.is_absolute() {
        return value.clone();
    }
    for (src, dst) in mappings {
        let sp = Path::new(src);
        let dp = Path::new(dst);
        if !sp.is_absolute() || !dp.is_absolute() {
            continue;
        }
        if let Ok(suffix) = p.strip_prefix(sp) {
            let joined = if suffix.as_os_str().is_empty() {
                dp.to_path_buf()
            } else {
                dp.join(suffix)
            };
            return Value::String(joined.to_string_lossy().into_owned());
        }
    }
    value.clone()
}

fn completion_config(config: &Value, dispatch_admission_key: &str) -> Map<String, Value> {
    let original = config.as_object().cloned().unwrap_or_default();
    let mut cleaned = Map::new();
    for (k, v) in &original {
        let keep_prefix =
            k == dispatch_admission_key || (!k.starts_with('_') && !k.starts_with("checkpoint"));
        if keep_prefix
            && !COMPLETION_ATTEMPT_FIELDS.contains(&k.as_str())
            && !matches!(
                k.as_str(),
                "canonicalProjectPath" | "canonicalProjectPaths" | "workspaceRuntimeRoots"
            )
        {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    let mut mappings: Vec<(String, String)> = Vec::new();
    if let (Some(p), Some(c)) = (
        original.get("projectPath").and_then(Value::as_str),
        original.get("canonicalProjectPath").and_then(Value::as_str),
    ) {
        if !c.is_empty() {
            mappings.push((p.to_owned(), c.to_owned()));
        }
    }
    if let (Some(extras), Some(cextras)) = (
        original.get("projectPaths").and_then(Value::as_array),
        original
            .get("canonicalProjectPaths")
            .and_then(Value::as_array),
    ) {
        if extras.len() == cextras.len() {
            for (s, t) in extras.iter().zip(cextras.iter()) {
                if let (Some(sv), Some(tv)) = (s.as_str(), t.as_str()) {
                    if !tv.is_empty() {
                        mappings.push((sv.to_owned(), tv.to_owned()));
                    }
                }
            }
        }
    }
    mappings.sort_by_key(|a| std::cmp::Reverse(a.0.chars().count()));

    if let Some(pp) = cleaned.get("projectPath").cloned() {
        cleaned.insert("projectPath".into(), canonical_path_rewrite(&pp, &mappings));
    }
    for key in ["projectPaths", "readOnlyPaths"] {
        if let Some(arr) = cleaned.get(key).and_then(Value::as_array).cloned() {
            let rewritten: Vec<Value> = arr
                .iter()
                .map(|p| canonical_path_rewrite(p, &mappings))
                .collect();
            cleaned.insert(key.into(), Value::Array(rewritten));
        }
    }
    cleaned
}

fn invalid(message: &str) -> StorageError {
    StorageError::new("database_protocol_error", message)
}

pub(super) fn background_rows(
    storage: &StorageV2Client,
    conversation: &str,
    selected: &BTreeSet<String>,
) -> StorageResult<BTreeMap<String, Value>> {
    let mut matches = BTreeMap::new();
    let mut cursor = Value::Null;
    while matches.len() < selected.len() {
        let payload = json!({
            "user_id": storage.owner_id(), "conv_id": conversation, "mode":"background_page",
            "cursor":cursor,
        });
        let page = storage.query("queue.list", payload.as_object(), None, None)?;
        let rows = page["items"]
            .as_array()
            .ok_or_else(|| invalid("Background receipt page is invalid"))?;
        for row in rows {
            let Some(id) = row["queueId"].as_str() else {
                continue;
            };
            if selected.contains(id)
                && row["kind"] == "background_receipt"
                && row["userId"] == storage.owner_id()
                && row["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                && row["payload"]["_backgroundCommand"].as_str() == id.strip_prefix("background:")
            {
                matches.insert(id.to_owned(), row.clone());
            }
        }
        let next = &page["nextCursor"];
        if next.is_null() {
            break;
        }
        if next == &cursor {
            return Err(invalid("Background receipt page did not progress"));
        }
        cursor = next.clone();
    }
    Ok(matches)
}

fn command_id(owner: u64, conversation: &str, selected: &BTreeSet<String>) -> String {
    let keys = selected
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(":");
    let id = uuidv5_namespace_url(&format!(
        "tofu:background-batch:{owner}:{conversation}:{keys}"
    ));
    format!("{COMMAND_PREFIX}{id}")
}

fn wake_create_pair_payload(
    owner: u64,
    conversation: &str,
    id: &str,
    now: u64,
    config: Map<String, Value>,
) -> Value {
    json!({
        "user_id": owner,
        "conversation_id": conversation,
        "command_id": id,
        "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
        "dispatch_worker": true,
        "require_lane_idle": true,
        "reject_if_human_queued": true,
        "lane_id": "main",
        "kind": "reply",
        "input_actor": "virtual_user",
        "output_actor": "assistant",
        "now": now,
        "input_projection": {
            "content": BATCH_PROMPT,
            "timestamp": now,
            "_initiator": "proactive",
            "_proactive": true,
            "_isVirtualUser": true,
            "origin": {
                "blockId": "origin",
                "initiator": "proactive",
            },
        },
        "conversation_defaults": {"allowCreate": false},
        "config": config,
    })
}

/// The authority owns the idle lane, queued human intent, command replay and
/// worker publication checks in the same transaction.
pub(super) fn admit(
    storage: &StorageV2Client,
    conversation: &str,
    launch_attempts: &BTreeMap<String, String>,
) -> StorageResult<bool> {
    let selected = launch_attempts.keys().cloned().collect();
    let rows = background_rows(storage, conversation, &selected)?;
    let Some((first_id, _)) = rows.iter().min_by_key(|(id, row)| {
        (
            row["priority"].as_u64(),
            row["timestamp"].as_u64(),
            id.as_str(),
        )
    }) else {
        // The user or an existing delivery already removed these receipts.
        return Ok(true);
    };
    let source = read_attempt(
        storage,
        storage.owner_id(),
        &launch_attempts[first_id],
        true,
    )
    .map_err(|error| StorageError::new(&error.code, error.message))?;
    if source["conversationId"] != conversation || !source["config"].is_object() {
        return Err(invalid(
            "Background batch lost the original conversation attempt",
        ));
    }
    let mut config = completion_config(&source["config"], "_projectDispatchAdmission");
    if config
        .remove("_projectDispatchAdmission")
        .is_some_and(|value| !value.is_null())
    {
        return Ok(true);
    }
    let selected: BTreeSet<_> = rows.keys().cloned().collect();
    let id = command_id(storage.owner_id(), conversation, &selected);
    config.insert(RECEIPT_IDS.into(), json!(selected));
    let now = rows
        .values()
        .filter_map(|row| row["timestamp"].as_u64())
        .max()
        .unwrap_or(1);
    let payload = wake_create_pair_payload(storage.owner_id(), conversation, &id, now, config);
    match storage.command("turn.create_pair", payload.as_object(), Some(&id), None) {
        Ok(value) => {
            Ok(value["aborted"] == true || value["attempt"]["attemptId"].as_str().is_some())
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_conflict"
                    | "turn_in_progress"
                    | "turn_superseded_by_human"
                    | "turn_lane_advanced"
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

pub(in crate::engine) fn wake_command_id(attempt: &Value) -> Option<&str> {
    attempt["commandId"]
        .as_str()
        .filter(|id| id.starts_with(COMMAND_PREFIX))
}

/// Include the owner-scoped durable evidence in the model request without
/// publishing the complete command logs as a user transcript message.
pub(in crate::engine) fn add_receipt_messages(
    storage: &StorageV2Client,
    conversation: &str,
    attempt: &Value,
    config: &Map<String, Value>,
    messages: &mut Vec<Message>,
) -> StorageResult<()> {
    let Some(id) = wake_command_id(attempt) else {
        return Ok(());
    };
    let Some(ids) = config.get(RECEIPT_IDS).and_then(Value::as_array) else {
        return Ok(());
    };
    let ids = ids
        .iter()
        .map(|entry| entry.as_str().map(str::to_owned))
        .collect::<Option<BTreeSet<_>>>()
        .ok_or_else(|| invalid("Background wake receipt IDs are invalid"))?;
    if ids.is_empty() || id != command_id(storage.owner_id(), conversation, &ids) {
        return Err(invalid(
            "Background wake receipt IDs differ from the recorded batch",
        ));
    }
    let rows = background_rows(storage, conversation, &ids)?;
    if rows.is_empty() {
        return Err(invalid("Background wake no longer has an eligible receipt"));
    }
    for row in rows.values() {
        let text = row["payload"]["text"]
            .as_str()
            .expect("validated receipt text");
        messages.push(Message::text(Role::User, text));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tofu_contracts::turn_steer::{VALID_ORIGIN_FIELDS, VALID_ORIGIN_INITIATORS};

    #[test]
    fn wake_payload_uses_virtual_user_canonical_origin_and_strips_plan_mode() {
        let source_config = json!({
            "model": "mock-model",
            "planMode": true,
            "assistantMsgId": "old-msg",
            "_conversationExecutionIdentity": {"version": 1, "attended": true},
            "_coordinatorReportScope": {"owner": 7},
            "projectPath": "/tmp/ws",
        });
        let mut config = completion_config(&source_config, "_projectDispatchAdmission");
        let selected = BTreeSet::from(["background:cmd-1".to_owned()]);
        let id = command_id(7, "conv-wake", &selected);
        config.insert(RECEIPT_IDS.into(), json!(selected));

        let payload = wake_create_pair_payload(7, "conv-wake", &id, 1_700_000_000_500, config);
        assert_eq!(payload["input_actor"], "virtual_user");
        assert_eq!(payload["dispatch_mode"], "conversation_executor");
        assert_eq!(payload["dispatch_worker"], true);
        assert!(payload.get("dispatch_principal").is_none());
        assert!(payload.get("queue_binding").is_none());
        assert!(payload["config"].get("planMode").is_none());
        assert!(payload["config"].get("assistantMsgId").is_none());
        assert!(payload["config"]
            .get("_conversationExecutionIdentity")
            .is_none());
        assert!(payload["config"].get("_coordinatorReportScope").is_none());
        assert_eq!(payload["input_projection"]["_isVirtualUser"], true);
        assert_eq!(payload["input_projection"]["_proactive"], true);
        assert_eq!(payload["input_projection"]["_initiator"], "proactive");
        let origin = payload["input_projection"]["origin"]
            .as_object()
            .expect("origin object");
        assert_eq!(
            origin,
            json!({"blockId": "origin", "initiator": "proactive"})
                .as_object()
                .unwrap()
        );
        assert!(origin
            .keys()
            .all(|key| VALID_ORIGIN_FIELDS.contains(&key.as_str())));
        assert!(VALID_ORIGIN_INITIATORS.contains(&origin["initiator"].as_str().unwrap()));
    }

    #[test]
    fn admit_is_accepted_by_tofudb_with_virtual_user_origin_and_no_plan_mode() {
        use crate::engine::storage_v2::{
            claim_next_worker_job, retire_attempt_interrupted, start_attempt, StorageIdentity,
            WorkerClaim,
        };
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::{SystemTime, UNIX_EPOCH};
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let secret = b"cmd-bg-wake-unit-test-secret-0123456789";
        let owner = 11u64;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let root = std::env::temp_dir().join(format!(
            "tofu-cmd-bg-wake-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let daemon_cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(daemon_cfg, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let port = serde_json::from_str::<Value>(&line).unwrap()["port"]
            .as_u64()
            .unwrap() as u16;
        let client =
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1)))
                .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let conv_id = "conv-wake-e2e";
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "title": "Wake test",
                    "created_at": now_ms,
                    "settings": {"model": "mock-model"},
                })
                .as_object(),
                Some("create-conv-wake"),
                None,
            )
            .unwrap();
        let initial = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conv_id,
                    "user_id": owner,
                    "command_id": "seed-turn-1",
                    "input_actor": "human",
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "input_projection": {"content": "Start build", "timestamp": now_ms},
                    "config": {
                        "model": "mock-model",
                        "planMode": true,
                        "_conversationExecutionIdentity": {
                            "version": 1,
                            "attended": true,
                            "principal": {
                                "kind": "user",
                                "subject_id": "user:11",
                                "owner_user_id": owner,
                                "tenant_id": null,
                                "scopes": [],
                            },
                        },
                    },
                })
                .as_object(),
                Some("seed-turn-1"),
                None,
            )
            .unwrap();
        let source_attempt_id = initial["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let source_turn_id = initial["turn"]["turnId"].as_str().unwrap().to_owned();
        let source_task_id = initial["attempt"]["taskId"].as_str().unwrap().to_owned();
        let worker_id = "wake-test-worker";
        let job = claim_next_worker_job(
            &client,
            worker_id,
            &[tofu_contracts::conversation_dispatch::CONVERSATION_JOB_KIND],
            now_ms.saturating_add(5_000),
            60_000,
            "claim-seed-turn-1",
        )
        .unwrap();
        let claim = WorkerClaim::from_job_document(&job, worker_id).unwrap();
        let started = start_attempt(
            &client,
            owner,
            &source_attempt_id,
            &source_task_id,
            &claim,
            None,
            "start-seed-turn-1",
        )
        .unwrap();
        let base_revision = started["turn"]["projectionRevision"]
            .as_u64()
            .unwrap_or_else(|| {
                crate::engine::storage_v2::read_turn_record(
                    &client,
                    owner,
                    conv_id,
                    &source_turn_id,
                )
                .unwrap()["projectionRevision"]
                    .as_u64()
                    .unwrap_or(0)
            });
        let mut projection = Map::new();
        projection.insert("content".into(), json!("Started in background"));
        let retired = retire_attempt_interrupted(
            &client,
            &StorageIdentity {
                owner_user_id: owner,
                conversation_id: conv_id.to_owned(),
                task_id: source_task_id,
                turn_id: source_turn_id,
                attempt_id: source_attempt_id.clone(),
            },
            base_revision,
            projection,
            1,
            "server_restart",
            now_ms.saturating_add(6_000),
            Some(&claim),
            "retire-seed-turn-1",
        )
        .unwrap();
        assert_eq!(retired["applied"], true, "{retired}");
        client
            .command(
                "queue.enqueue",
                json!({
                    "user_id": owner,
                    "conv_id": conv_id,
                    "queue_id": "background:job-42",
                    "kind": "background_receipt",
                    "priority": 80,
                    "created_at_ms": now_ms.saturating_add(7_000),
                    "config": {},
                    "message": {
                        "text": "exit_code=0\nok",
                        "_backgroundCommand": "job-42",
                        "timestamp": now_ms.saturating_add(7_000),
                    },
                })
                .as_object(),
                Some("background:job-42"),
                None,
            )
            .unwrap();

        let launches = BTreeMap::from([("background:job-42".to_owned(), source_attempt_id)]);
        assert!(admit(&client, conv_id, &launches).unwrap());

        let turns = client
            .query(
                "turn.list",
                json!({
                    "user_id": owner,
                    "conversation_id": conv_id,
                    "lane_id": "main",
                    "include_projection": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let rows = turns["turns"]
            .as_array()
            .or_else(|| turns.as_array())
            .expect("turn list");
        let wake_input = rows
            .iter()
            .find(|t| t["projection"]["content"] == BATCH_PROMPT)
            .expect("wake input turn");
        assert_eq!(wake_input["actor"], "virtual_user");
        assert_eq!(
            wake_input["projection"]["origin"],
            json!({"blockId": "origin", "initiator": "proactive"})
        );
        assert_eq!(wake_input["projection"]["_isVirtualUser"], true);

        let wake_output = rows
            .iter()
            .find(|t| t["parentTurnId"] == wake_input["turnId"])
            .expect("wake output turn");
        let wake_attempt = read_attempt(
            &client,
            owner,
            wake_output["currentAttemptId"].as_str().unwrap(),
            true,
        )
        .unwrap();
        assert!(wake_attempt["config"].get("planMode").is_none());
        assert!(wake_attempt["config"]
            .get("_conversationExecutionIdentity")
            .is_none());

        drop(lease);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(&root);
    }
}
