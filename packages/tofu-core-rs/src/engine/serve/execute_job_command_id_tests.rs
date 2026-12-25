use super::{
    channel_outbox_seq_command_id, coordinator_deadline_command_id,
    router_report_delivery_command_id, scoped_record_put_command_id, MAX_RECEIPT_COMMAND_ID_BYTES,
};
use serde_json::{json, Map, Value};

fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn expected_digest(owner: u64, payload: &Value) -> String {
    let mut envelope = json!({
        "operation": "record.put",
        "owner_user_id": owner,
        "payload": payload,
    });
    envelope.sort_all_objects();
    tofu_bytes_util::sha256_hex(&serde_json::to_vec(&envelope).unwrap())
}

fn reordered_payload() -> (Value, Value) {
    let mut p1 = Map::new();
    p1.insert("namespace".into(), json!("dag.worker_checkpoint.v1"));
    p1.insert("key".into(), json!("u7:conv-1"));
    p1.insert("expected_version".into(), json!(2));
    p1.insert(
        "value".into(),
        json!({
            "attemptId": "att-1",
            "recordedAtMs": 1_700_000_000_000u64,
            "nested": {"a": 1, "b": 2},
        }),
    );

    let mut p2 = Map::new();
    p2.insert(
        "value".into(),
        json!({
            "nested": {"b": 2, "a": 1},
            "recordedAtMs": 1_700_000_000_000u64,
            "attemptId": "att-1",
        }),
    );
    p2.insert("expected_version".into(), json!(2));
    p2.insert("key".into(), json!("u7:conv-1"));
    p2.insert("namespace".into(), json!("dag.worker_checkpoint.v1"));
    (Value::Object(p1), Value::Object(p2))
}

fn bad_ids() -> Vec<String> {
    vec![
        "x".repeat(250),
        "长".repeat(100),
        "id\0nul".to_owned(),
        "id\r\ncrlf".to_owned(),
        "id\x1bansi".to_owned(),
        "id\x7fdel".to_owned(),
    ]
}

#[test]
fn execute_job_record_put_command_id_is_content_addressed_and_bounded() {
    assert_eq!(
        MAX_RECEIPT_COMMAND_ID_BYTES,
        tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
    );
    let (p1, p2) = reordered_payload();
    let digest = expected_digest(7, &p1);
    let mut p_diff = p1.clone();
    p_diff["value"]["recordedAtMs"] = json!(1_700_000_000_001u64);

    // 1. Coordinator deadline site.
    let (ret, d1) = coordinator_deadline_command_id(7, "task-1", 3, p1.clone()).unwrap();
    let (_, d2) = coordinator_deadline_command_id(7, "task-1", 3, p2.clone()).unwrap();
    let (_, d_diff) = coordinator_deadline_command_id(7, "task-1", 3, p_diff.clone()).unwrap();
    let (_, d_owner) = coordinator_deadline_command_id(8, "task-1", 3, p1.clone()).unwrap();
    assert_eq!(ret, p1);
    assert_eq!(d1, d2);
    assert_eq!(d1, format!("task-1:deadline:3:{}", &digest[..16]));
    assert_ne!(d1, d_diff);
    assert_ne!(d1, d_owner);
    for bad in bad_ids() {
        let (_, fb1) = coordinator_deadline_command_id(7, &bad, 3, p1.clone()).unwrap();
        let (_, fb2) =
            coordinator_deadline_command_id(7, &format!("{bad}z"), 3, p1.clone()).unwrap();
        let (_, fb_diff) = coordinator_deadline_command_id(7, &bad, 3, p_diff.clone()).unwrap();
        assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
        let rest = fb1.strip_prefix("coord-deadline:7:3:").unwrap();
        let (id_hex, body_hex) = rest.split_once(':').unwrap();
        assert_eq!(id_hex, tofu_bytes_util::sha256_hex(bad.as_bytes()));
        assert_eq!(body_hex, digest);
        assert!(is_lower_hex_of_len(body_hex, 64));
        assert_ne!(fb1, fb2);
        assert_ne!(fb1, fb_diff);
    }
    let (_, d_extreme) =
        coordinator_deadline_command_id(u64::MAX, &"t".repeat(250), u64::MAX, p1.clone()).unwrap();
    assert!(d_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);

    // 2. Six `{kind}:{scope_id}` sites.
    for kind in [
        "tool-baseline",
        "tool-disclosure",
        "dag-checkpoint-rec",
        "dag-checkpoint-err",
        "ch-outbox-put",
        "ch-outbox-idx",
    ] {
        let (ret, s1) = scoped_record_put_command_id(kind, 7, "scope-1", p1.clone()).unwrap();
        let (_, s2) = scoped_record_put_command_id(kind, 7, "scope-1", p2.clone()).unwrap();
        let (_, s_diff) = scoped_record_put_command_id(kind, 7, "scope-1", p_diff.clone()).unwrap();
        let (_, s_owner) = scoped_record_put_command_id(kind, 8, "scope-1", p1.clone()).unwrap();
        assert_eq!(ret, p1, "{kind}");
        assert_eq!(s1, s2, "{kind}");
        assert_eq!(s1, format!("{kind}:scope-1:{}", &digest[..16]), "{kind}");
        assert_ne!(s1, s_diff, "{kind}");
        assert_ne!(s1, s_owner, "{kind}");

        for bad in bad_ids() {
            let (_, fb1) = scoped_record_put_command_id(kind, 7, &bad, p1.clone()).unwrap();
            let (_, fb2) =
                scoped_record_put_command_id(kind, 7, &format!("{bad}z"), p1.clone()).unwrap();
            let (_, fb_diff) = scoped_record_put_command_id(kind, 7, &bad, p_diff.clone()).unwrap();
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{kind}");
            assert!(
                fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES,
                "{kind}"
            );
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()), "{kind}");
            let rest = fb1.strip_prefix(&format!("{kind}:7:")).unwrap();
            let (id_hex, body_hex) = rest.split_once(':').unwrap();
            assert_eq!(id_hex, tofu_bytes_util::sha256_hex(bad.as_bytes()));
            assert_eq!(body_hex, digest);
            assert_ne!(fb1, fb2, "{kind}");
            assert_ne!(fb1, fb_diff, "{kind}");
        }
        let (_, fb_extreme) =
            scoped_record_put_command_id(kind, u64::MAX, &"s".repeat(250), p1.clone()).unwrap();
        assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{kind}");
    }

    // Exact 200 vs 201 byte boundary for `tool-baseline`.
    let exact_id = "a".repeat(169);
    let (_, at_200) =
        scoped_record_put_command_id("tool-baseline", 7, &exact_id, p1.clone()).unwrap();
    assert_eq!(at_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(at_200.starts_with(&format!("tool-baseline:{exact_id}:")));
    let over_id = "a".repeat(170);
    let (_, at_201) =
        scoped_record_put_command_id("tool-baseline", 7, &over_id, p1.clone()).unwrap();
    assert!(at_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(at_201.ends_with(&format!(":{digest}")));

    // 3. Channel outbox sequence CAS site.
    let (ret, q1) = channel_outbox_seq_command_id(7, "item-1", 0, p1.clone()).unwrap();
    let (_, q2) = channel_outbox_seq_command_id(7, "item-1", 0, p2).unwrap();
    let (_, q_diff) = channel_outbox_seq_command_id(7, "item-1", 0, p_diff.clone()).unwrap();
    let (_, q_attempt) = channel_outbox_seq_command_id(7, "item-1", 1, p1.clone()).unwrap();
    assert_eq!(ret, p1);
    assert_eq!(q1, q2);
    assert_eq!(q1, format!("ch-outbox-seq:item-1:0:{}", &digest[..16]));
    assert_ne!(q1, q_diff);
    assert_ne!(q1, q_attempt);
    for bad in bad_ids() {
        let (_, fb1) = channel_outbox_seq_command_id(7, &bad, 2, p1.clone()).unwrap();
        let (_, fb2) = channel_outbox_seq_command_id(7, &format!("{bad}z"), 2, p1.clone()).unwrap();
        let (_, fb_diff) = channel_outbox_seq_command_id(7, &bad, 2, p_diff.clone()).unwrap();
        assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
        let rest = fb1.strip_prefix("ch-outbox-seq:7:2:").unwrap();
        let (id_hex, body_hex) = rest.split_once(':').unwrap();
        assert_eq!(id_hex, tofu_bytes_util::sha256_hex(bad.as_bytes()));
        assert_eq!(body_hex, digest);
        assert_ne!(fb1, fb2);
        assert_ne!(fb1, fb_diff);
    }
    let (_, q_extreme) =
        channel_outbox_seq_command_id(u64::MAX, &"i".repeat(250), u32::MAX, p1).unwrap();
    assert!(q_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
}

#[test]
fn router_report_delivery_command_id_is_bounded_and_scoped() {
    let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
    assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, limit);

    // Short clean candidate is preserved verbatim.
    assert_eq!(
        router_report_delivery_command_id(7, "task-1", 42),
        "task-1:delivery:42"
    );

    // Exact 200-byte candidate is preserved verbatim.
    let exact_task = "t".repeat(limit - ":delivery:42".len());
    assert_eq!(
        router_report_delivery_command_id(7, &exact_task, 42),
        format!("{exact_task}:delivery:42")
    );

    // 201-byte, multi-byte UTF-8, and ASCII control bytes hash deterministically.
    let over_task = "t".repeat(limit - ":delivery:42".len() + 1);
    let utf8_task = "测".repeat(80);
    for bad in [
        over_task.as_str(),
        utf8_task.as_str(),
        "task\r1",
        "task\n1",
        "task\x001",
        "task\x7f1",
    ] {
        let a = router_report_delivery_command_id(7, bad, 42);
        let b = router_report_delivery_command_id(7, bad, 42);
        assert_eq!(a, b, "{bad:?}");
        assert!(a.len() <= limit, "{bad:?}: {a}");
        assert!(
            !a.bytes().any(|byte| byte.is_ascii_control()),
            "{bad:?}: {a:?}"
        );
        assert!(tofu_db::receipt::command_receipt_key(&a).is_ok());
        assert_ne!(a, router_report_delivery_command_id(8, bad, 42));
        assert_ne!(a, router_report_delivery_command_id(7, bad, 43));
    }

    // A 1-digit token keeps `over_task` at exact 200 bytes (verbatim); 2-digit hashes per owner.
    assert_eq!(
        router_report_delivery_command_id(7, &over_task, 1),
        format!("{over_task}:delivery:1")
    );
    assert_ne!(
        router_report_delivery_command_id(7, &over_task, 10),
        router_report_delivery_command_id(8, &over_task, 10)
    );
    let extreme = router_report_delivery_command_id(u64::MAX, &"z".repeat(250), u64::MAX);
    assert!(extreme.len() <= limit);
    assert!(!extreme.bytes().any(|byte| byte.is_ascii_control()));
}
