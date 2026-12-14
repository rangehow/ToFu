use super::*;

#[test]
fn queue_and_session_validators_report_exact_errors_and_merge_rows() {
    assert_eq!(
        normalize_queue_route(" dev1 ", " 41 ").unwrap(),
        ["dev1".to_owned(), "41".to_owned()]
    );
    let empty_cid = normalize_queue_route("  ", "41").unwrap_err();
    assert_eq!(empty_cid.error_type, "ValueError");
    assert_eq!(empty_cid.message, "client_id is required");

    let zero_owner = normalize_queue_route("dev1", "0").unwrap_err();
    assert_eq!(zero_owner.error_type, "ValueError");
    assert_eq!(
        zero_owner.message,
        "owner_user_id must be a positive integer"
    );

    let neg_wait = validate_wait_connected_args("41", Some(-1.0)).unwrap_err();
    assert_eq!(neg_wait.error_type, "ValueError");
    assert_eq!(
        neg_wait.message,
        "Browser connection wait must be finite and nonnegative"
    );
    let nan_wait = validate_wait_connected_args("41", Some(f64::NAN)).unwrap_err();
    assert_eq!(nan_wait.error_type, "ValueError");
    assert_eq!(
        nan_wait.message,
        "Browser connection wait must be finite and nonnegative"
    );
    let none_wait = validate_wait_connected_args("41", None).unwrap_err();
    assert_eq!(none_wait.error_type, "ValueError");
    assert_eq!(
        none_wait.message,
        "Browser connection wait must be finite and nonnegative"
    );
    let bad_owner_wait = validate_wait_connected_args("0", Some(5.0)).unwrap_err();
    assert_eq!(bad_owner_wait.error_type, "ValueError");
    assert_eq!(
        bad_owner_wait.message,
        "Browser connection wait requires an authenticated owner"
    );
    assert_eq!(
        validate_wait_connected_args(" 41 ", Some(0.0)).unwrap(),
        "41"
    );

    let chosen = sessions_choose_client(
        &[
            json!({"client_id": "b", "last_poll": 20.0, "profile": "p2"}),
            json!({"client_id": "a", "last_poll": 10.0, "profile": "p1"}),
        ],
        None,
    )
    .unwrap();
    assert_eq!(chosen, json!({"client_id": "b", "profile": "p2"}));

    let missing_client = sessions_choose_client(
        &[json!({"client_id": "a", "last_poll": 10.0, "profile": "p1"})],
        Some("abcdefghijkl"),
    )
    .unwrap_err();
    assert_eq!(missing_client.error_type, "RuntimeError");
    assert_eq!(
        missing_client.message,
        "Browser client abcdefgh is not connected for this user"
    );

    let no_clients = sessions_choose_client(&[], None).unwrap_err();
    assert_eq!(no_clients.error_type, "RuntimeError");
    assert_eq!(no_clients.message, "Browser extension is not connected");

    let too_long_wk = validate_tool_runtime("41", "dev1", &"x".repeat(129)).unwrap_err();
    assert_eq!(too_long_wk.error_type, "ValueError");
    assert_eq!(too_long_wk.message, "browser work context is too long");

    let merged = queue_merge_poll_row(
        None,
        10.0,
        "41",
        2,
        &[json!("read")],
        "Work",
        120,
        "1.0",
        Some(&json!({"total": 100, "used": 20, "remaining": 80, "fetched_at": 10})),
    );
    assert_eq!(merged["poll_count"], 1);
    assert_eq!(merged["first_seen"], 10.0);
    assert_eq!(merged["profile"], "Work");
    let merged2 = queue_merge_poll_row(
        Some(&merged),
        20.0,
        "41",
        2,
        &[json!("read"), json!("tabs")],
        "Work",
        0,
        "",
        None,
    );
    assert_eq!(merged2["poll_count"], 2);
    assert_eq!(merged2["first_seen"], 10.0);
    assert_eq!(merged2["last_poll"], 20.0);
    assert_eq!(merged2["chrome_major"], 120);
    assert_eq!(merged2["ext_version"], "1.0");
    assert_eq!(merged2["credit_hub_quota"]["remaining"], 80);

    let rec1 = queue_merge_recovery_row(None, 10.0, "0.9", 1, "old protocol", true);
    assert_eq!(rec1["should_log"], true);
    assert_eq!(rec1["row"]["fail_count"], 1);
    let rec2 = queue_merge_recovery_row(Some(&rec1["row"]), 20.0, "0.9", 1, "old protocol", true);
    assert_eq!(rec2["should_log"], false);
    assert_eq!(rec2["row"]["fail_count"], 2);
    let rec3 = queue_merge_recovery_row(Some(&rec2["row"]), 30.0, "0.9", 1, "new reason", true);
    assert_eq!(rec3["should_log"], true);
    assert_eq!(rec3["row"]["fail_count"], 3);
}

#[test]
fn poll_admission_and_timings_enforce_leases_and_percentiles() {
    let mut adm = PollAdmissionInstance::new();
    let (id1, fp1) = adm.enter("secret-token");
    let (id2, fp2) = adm.enter("secret-token");
    let (id3, fp3) = adm.enter("other-token");
    assert_eq!(fp1.len(), 32);
    assert_eq!(fp1, fp2);
    assert_ne!(fp1, fp3);

    assert_eq!(adm.admit_owner(&id1, " 41 ").unwrap(), "41");
    assert_eq!(adm.admit_owner(&id1, "41").unwrap(), "41");

    let bad_owner = adm.admit_owner(&id1, "0").unwrap_err();
    assert_eq!(bad_owner.error_type, "ValueError");
    assert_eq!(
        bad_owner.message,
        "owner_user_id must be a positive integer"
    );

    let owner_change = adm.admit_owner(&id1, "42").unwrap_err();
    assert_eq!(owner_change.error_type, "RuntimeError");
    assert_eq!(
        owner_change.message,
        "Browser poll lease owner cannot change"
    );

    let unknown_lease = adm.admit_owner("missing", "41").unwrap_err();
    assert_eq!(unknown_lease.error_type, "RuntimeError");
    assert_eq!(
        unknown_lease.message,
        "Browser poll lease is released or belongs to another controller"
    );

    let snap = adm.snapshot();
    assert_eq!(snap["active"], 3);
    assert_eq!(snap["activeCredentials"], 2);
    assert_eq!(snap["activeOwners"], 1);

    adm.release(&id1).unwrap();
    let double_release = adm.release(&id1).unwrap_err();
    assert_eq!(double_release.error_type, "RuntimeError");
    assert_eq!(
        double_release.message,
        "Browser poll lease belongs to another controller"
    );
    adm.release(&id2).unwrap();
    adm.release(&id3).unwrap();
    assert_eq!(adm.snapshot()["active"], 0);

    let s1 = normalize_timing_sample(-2.0, 10.0, Some(5.0), false, "read");
    assert_eq!(s1["queue_ms"], 0.0);
    assert_eq!(s1["execution_ms"], 5.0);
    assert_eq!(s1["transport_and_settlement_ms"], 7.0);

    let s2 = normalize_timing_sample(10.0, 100.0, Some(500_000.0), true, "bogus_phase");
    assert_eq!(s2["phase"], "other");
    assert_eq!(s2["execution_ms"], 300_000.0);
    assert_eq!(s2["transport_and_settlement_ms"], 0.0);

    let s3 = normalize_timing_sample(2.0, 30.0, None, false, "read");
    let sum = summarize_timings(&[s1, s2, s3], 4);
    assert_eq!(sum["command_count"], 3);
    assert_eq!(sum["dropped_samples"], 4);
    assert_eq!(sum["failed_commands"], 1);
    assert_eq!(sum["by_phase"]["read"]["commands"], 2);
    assert_eq!(sum["by_phase"]["read"]["total_ms"], 40.0);
    assert_eq!(sum["by_phase"]["other"]["commands"], 1);
    assert_eq!(sum["total_ms"]["sum"], 140.0);
    assert_eq!(sum["total_ms"]["p50"], 30.0);
    assert_eq!(sum["total_ms"]["p95"], 100.0);
}

#[test]
fn site_pacing_enforces_intervals_blocked_cooldown_empty_streak_and_ttl() {
    let mut p = SitePacingState::new();
    let missing = p.admit("", "dev1", "xhs", 5.0, 60.0, 100.0).unwrap_err();
    assert_eq!(missing.error_type, "SiteReadThrottled");
    assert_eq!(
        missing.message,
        "Native read requires an explicit owner and device"
    );

    let cd = p.admit("41", "dev1", "xhs", 5.0, 999.0, 100.0).unwrap();
    assert_eq!(cd, 600.0);

    let paced = p.admit("41", "dev1", "xhs", 5.0, 60.0, 102.0).unwrap_err();
    assert_eq!(paced.error_type, "SiteReadThrottled");
    assert_eq!(
        paced.message,
        "Native site is paced or cooling down; retry later, not through another transport"
    );

    // Blocked settle triggers cooldown immediately.
    p.settle("41", "dev1", "xhs", 60.0, false, true, 105.0);
    let cooled = p.admit("41", "dev1", "xhs", 5.0, 60.0, 130.0).unwrap_err();
    assert_eq!(cooled.error_type, "SiteReadThrottled");
    assert_eq!(
        p.admit("41", "dev1", "xhs", 5.0, 60.0, 166.0).unwrap(),
        60.0
    );

    // Three consecutive empty settles trigger cooldown; non-empty resets the streak.
    p.settle("41", "dev1", "xhs", 40.0, true, false, 167.0);
    p.settle("41", "dev1", "xhs", 40.0, true, false, 168.0);
    p.settle("41", "dev1", "xhs", 40.0, false, false, 169.0);
    assert_eq!(
        p.admit("41", "dev1", "xhs", 5.0, 40.0, 175.0).unwrap(),
        40.0
    );
    p.settle("41", "dev1", "xhs", 40.0, true, false, 176.0);
    p.settle("41", "dev1", "xhs", 40.0, true, false, 177.0);
    p.settle("41", "dev1", "xhs", 40.0, true, false, 178.0);
    let empty_cd = p.admit("41", "dev1", "xhs", 5.0, 40.0, 200.0).unwrap_err();
    assert_eq!(empty_cd.error_type, "SiteReadThrottled");

    // Entries older than PACING_TTL (900s) are evicted.
    assert_eq!(
        p.admit("41", "dev1", "xhs", 5.0, 40.0, 1200.0).unwrap(),
        40.0
    );
    p.clear();
    assert_eq!(
        p.admit("41", "dev1", "xhs", 5.0, 40.0, 1201.0).unwrap(),
        40.0
    );
}

#[test]
fn passive_commands_quota_projection_and_recovery_helpers_preserve_contracts() {
    assert!(PASSIVE_COMMANDS.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(is_passive_queue_command(None), None);
    assert_eq!(is_passive_queue_command(Some("list_tabs")), Some(true));
    assert_eq!(is_passive_queue_command(Some("page_click")), Some(false));

    assert_eq!(normalize_credit_hub_quota(None).unwrap(), None);
    assert_eq!(normalize_credit_hub_quota(Some(&json!({}))).unwrap(), None);
    let quota = normalize_credit_hub_quota(Some(&json!({
        "total": "100",
        "used": 25,
        "remaining": 75,
        "fetchedAt": 1700000,
        "fetched_at": 1000,
    })))
    .unwrap()
    .unwrap();
    assert_eq!(
        quota,
        json!({"total": 100, "used": 25, "remaining": 75, "fetched_at": 1700000})
    );
    let bad_quota = normalize_credit_hub_quota(Some(&json!({"total": "not-int"}))).unwrap_err();
    assert_eq!(bad_quota.error_type, "BadRequest");
    assert_eq!(
        bad_quota.extra.as_ref().unwrap().field.as_deref(),
        Some("creditHubQuota")
    );

    let poll_ok = validate_mark_poll(
        " dev-1 ",
        " 41 ",
        Some(&json!(2)),
        Some(&json!(["tabs", "read"])),
        &"p".repeat(100),
        Some(&json!({"total": 10, "used": 1, "remaining": 9, "fetched_at": 50})),
    )
    .unwrap();
    assert_eq!(poll_ok["client_id"], "dev-1");
    assert_eq!(poll_ok["profile"].as_str().unwrap().len(), 80);
    assert_eq!(poll_ok["credit_hub_quota"]["remaining"], 9);

    let mut clients = Map::new();
    clients.insert(
        "live-old-quota".into(),
        json!({
            "owner_user_id": "41",
            "last_poll": 95.0,
            "credit_hub_quota": {"total": 10, "used": 5, "remaining": 5, "fetched_at": 100},
        }),
    );
    clients.insert(
        "live-new-quota".into(),
        json!({
            "owner_user_id": "41",
            "last_poll": 99.0,
            "credit_hub_quota": {"total": 10, "used": 2, "remaining": 8, "fetched_at": 200},
        }),
    );
    clients.insert(
        "stale".into(),
        json!({
            "owner_user_id": "41",
            "last_poll": 80.0,
            "credit_hub_quota": {"total": 10, "used": 0, "remaining": 10, "fetched_at": 999},
        }),
    );
    clients.insert(
        "other-owner".into(),
        json!({"owner_user_id": "99", "last_poll": 99.5}),
    );

    let projected = project_connected_clients(&clients, Some("41"), 100.0);
    assert_eq!(projected.len(), 2);
    assert!(projected
        .iter()
        .all(|row| row["owner_user_id"] == "41" && row["seconds_ago"].as_f64().unwrap() < 15.0));
    assert_eq!(
        select_best_credit_hub_quota(&clients, "41", 100.0).unwrap()["fetched_at"],
        200
    );
    assert!(has_retained_client(&clients, "41", 100.0, 25.0));
    assert!(!has_retained_client(&clients, "0", 100.0, 25.0));
    assert!(is_extension_connected(
        clients.get("live-new-quota"),
        "41",
        100.0
    ));
    assert!(!is_extension_connected(clients.get("stale"), "41", 100.0));

    let notes = project_recovery_notes(
        &[
            json!({"owner": "41", "client_id": "older", "last_seen": 90.0, "fail_count": 2, "protocol_version": 1, "reason": "v1"}),
            json!({"owner": "41", "client_id": "newer", "last_seen": 98.0, "fail_count": 1, "protocol_version": 1, "reason": "v1"}),
            json!({"owner": "41", "client_id": "expired", "last_seen": 10.0, "fail_count": 5}),
            json!({"owner": "99", "client_id": "foreign", "last_seen": 99.0, "fail_count": 1}),
        ],
        "41",
        30.0,
        100.0,
        true,
    )
    .unwrap();
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0]["client_id"], "newer");
    assert_eq!(notes[1]["client_id"], "older");
    assert_eq!(notes[0]["reason"], "v1");

    assert_eq!(validate_locked_out_entry(" ", "41", "1.0").unwrap(), None);
    assert_eq!(
        validate_incompatible_entry("c1", "41", "1.2", Some(&json!("1")), "")
            .unwrap()
            .unwrap()["reason"],
        "incompatible browser protocol"
    );
}
