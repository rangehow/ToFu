use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn channel_approval_rolls_back_both_records_on_conflicting_queue_index() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(dir.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |operation: &str, id: &str, payload: Value| {
        let spec = &registry()[operation];
        let digest = hex::encode(Sha256::digest(payload.to_string()));
        backend.command(
            operation,
            &digest,
            Some(id),
            &|session| (spec.handler)(session, payload.as_object().unwrap()),
            deadline(),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
    };
    let thread = "u11/thread/github:org/repo#1";
    let item = "u11/outbox/ob123";
    let old = "u11/outbox-active/github:org/repo#1/00000000000000000000-ob123";
    let new = "u11/outbox-active/github:org/repo#1/00000000000000000004-ob123";
    for (id, key, value) in [
        ("thread", thread, json!({"key":"github:org/repo#1","outboxSeq":3})),
        ("item", item, json!({"id":"ob123","thread":"github:org/repo#1","state":"draft","queueSeq":0})),
        ("old", old, json!({"itemId":"ob123"})),
        ("new", new, json!({"itemId":"ob123"})),
    ] {
        command("record.put", id, json!({"namespace":"channels.v1","key":key,"expected_version":0,"value":value}))
            .unwrap();
    }
    let decision = json!({
        "namespace":"channels.v1","user_id":11,"channels_approval":{
            "item_id":"ob123","item_version":1,"previous_queue_seq":0,"thread_version":1,
            "item":{"id":"ob123","thread":"github:org/repo#1","state":"queued","queueSeq":4},
            "thread":{"key":"github:org/repo#1","outboxSeq":4},
        }
    });
    let get = |key| {
        let payload = json!({"namespace":"channels.v1","key":key});
        backend
            .query(|session| (registry()["record.get"].handler)(session, payload.as_object().unwrap()), deadline())
            .unwrap()
    };
    assert!(command("record.put", "conflict", decision.clone()).is_err());
    assert_eq!(get(thread)["value"]["outboxSeq"], 3);
    assert_eq!(get(item)["value"]["state"], "draft");
    assert_eq!(get(old)["value"]["itemId"], "ob123");
    command("record.delete", "remove-conflict", json!({"namespace":"channels.v1","key":new})).unwrap();
    let receipt = command("record.put", "approve", decision.clone()).unwrap();
    assert_eq!(receipt["key"], item);
    assert_eq!(receipt["version"], 2);
    assert_eq!(command("record.put", "approve", decision).unwrap(), receipt);
    assert_eq!(get(thread)["value"]["outboxSeq"], 4);
    assert_eq!(get(item)["value"]["state"], "queued");
    assert_eq!(get(new)["value"]["itemId"], "ob123");
    assert!(get(old).is_null());
    backend.close();
}
