use super::*;

#[test]
fn timestamp_parser_matches_iso_claim_ordering_and_timezone_rules() {
    let naive = parse_timestamp("2026-02-28T23:59:59.123456").unwrap();
    let later = parse_timestamp("2026-03-01 00:00:00").unwrap();
    assert!(!naive.aware);
    assert_eq!(later.micros - naive.micros, 876_544);

    let utc = parse_timestamp("2026-09-04T08:00:00Z").unwrap();
    let offset = parse_timestamp("2026-09-04T16:00:00+08:00").unwrap();
    assert!(utc.aware && offset.aware);
    assert_eq!(utc.micros, offset.micros);
}

#[test]
fn timestamp_parser_rejects_invalid_calendar_and_timezone_values() {
    for value in [
        "2025-02-29T00:00:00",
        "2026-13-01T00:00:00",
        "2026-01-01T24:00:00",
        "2026-01-01T00:00:60",
        "2026-01-01T00:00:00+24:00",
        "2026-01-01T00:00:00.",
    ] {
        assert!(parse_timestamp(value).is_none(), "accepted {value}");
    }
    assert!(parse_timestamp("2024-02-29T00:00:00").is_some());
}

#[test]
fn claim_due_handles_null_last_run_and_last_poll_at_without_bricking() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let mut doc = serde_json::Map::new();
    doc.insert("id".into(), json!("sched-null-test"));
    doc.insert("user_id".into(), json!(11));
    doc.insert("system_key".into(), json!(""));
    doc.insert("name".into(), json!("null-test"));
    doc.insert("schedule".into(), json!("* * * * *"));
    doc.insert("task_type".into(), json!("command"));
    doc.insert("command".into(), json!("echo hi"));
    doc.insert("enabled".into(), json!(1));
    doc.insert("last_run".into(), Value::Null);
    doc.insert("last_poll_at".into(), Value::Null);
    doc.insert("run_count".into(), json!(0));
    doc.insert("fail_count".into(), json!(0));
    doc.insert("updated_at".into(), json!("2026-01-01T00:00:00Z"));
    doc.insert("created_at".into(), json!("2026-01-01T00:00:00Z"));
    doc.insert("tools_config".into(), json!({}));
    execute(
        &database,
        &mut tx,
        &Request::Create {
            task_id: "sched-null-test".into(),
            document: doc,
            updated_at_ms: 1_000,
        },
    )
    .unwrap();
    database.commit(tx).unwrap();

    for lane in ["run", "poll"] {
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        let raw = execute(
            &database,
            &mut tx,
            &Request::ClaimDue {
                task_id: "sched-null-test".into(),
                lane: lane.into(),
                now: "2026-01-02T00:00:00Z".into(),
                parsed_now: parse_timestamp("2026-01-02T00:00:00Z").unwrap(),
                minimum_interval_seconds: 60,
                updated_at_ms: 2_000,
            },
        )
        .unwrap()
        .unwrap();
        database.commit(tx).unwrap();
        let parsed: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed["claimed"], true, "lane={lane}");
    }
}
