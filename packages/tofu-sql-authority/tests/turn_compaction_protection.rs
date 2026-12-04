use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn compaction_rechecks_project_binding_after_the_planned_revision() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |operation: &str, id: &str, value: Value| {
        let digest = format!("{:x}", Sha256::digest(value.to_string()));
        let spec = &registry()[operation];
        let payload = value.as_object().unwrap();
        backend
            .command(
                operation,
                &digest,
                Some(id),
                &|session| {
                    let value = (spec.handler)(session, payload)?;
                    match spec.after {
                        Some(after) => after(session, operation, payload, value),
                        None => Ok(value),
                    }
                },
                deadline(),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
            .map(|value| {
                if value["_storageCommitContract"].is_string() {
                    value["value"].clone()
                } else {
                    value
                }
            })
    };
    let project = "/fixture/compaction/project";
    for (owner, conversation) in [(11, "project-member"), (12, "separate-owner")] {
        for (ordinal, suffix) in ["first", "middle", "last"].into_iter().enumerate() {
            let id = format!("{conversation}-{suffix}");
            command(
                "turn.append_settled",
                &id,
                json!({
                    "conversation_id": conversation,
                    "user_id": owner,
                    "command_id": id,
                    "actor": "human",
                    "turn_id": id,
                    "projection": {"content": format!("Turn {ordinal}")},
                    "conversation_defaults": {
                        "allowCreate": true,
                        "settings": {"projectPath": format!("{project}/")}
                    }
                }),
            )
            .unwrap();
        }
    }
    let view = |owner, conversation| {
        let operation = "conversation.get";
        let payload = json!({"conv_id": conversation, "user_id": owner});
        backend
            .query(
                |session| (registry()[operation].handler)(session, payload.as_object().unwrap()),
                deadline(),
            )
            .unwrap()
    };
    let compact = |owner, conversation| {
        command(
            "turn.compact",
            &format!("{conversation}-compact"),
            json!({
                "conversation_id": conversation,
                "user_id": owner,
                "expected_conversation_revision": 3,
                "summary_turn_id": format!("{conversation}-summary"),
                "summary_projection": {
                    "content": "Real summary",
                    "compaction": {"blockId": "compaction"}
                },
                "delete_turn_ids": [format!("{conversation}-middle")],
                "insert_after_turn_id": format!("{conversation}-first"),
                "insert_before_turn_id": format!("{conversation}-last")
            }),
        )
    };
    let before = view(11, "project-member");
    assert_eq!(before["metadata"]["rev"], 3);
    let key = format!("11:{:x}", Sha256::digest(project.as_bytes()));
    for (version, target) in [(0, "project-router"), (1, "")] {
        command(
            "record.put",
            &format!("project-binding-{version}"),
            json!({
                "namespace": "project.coordination.binding.v1",
                "key": key,
                "expected_version": version,
                "value": {"user_id": 11, "projectPath": project, "conversationId": target}
            }),
        )
        .unwrap();
        assert_eq!(compact(11, "project-member").unwrap_err().code, "database_conflict");
        assert_eq!(view(11, "project-member"), before);
    }
    assert_eq!(compact(12, "separate-owner").unwrap()["applied"], true);
    assert_eq!(view(12, "separate-owner")["metadata"]["rev"], 4);
    backend.close();
}
