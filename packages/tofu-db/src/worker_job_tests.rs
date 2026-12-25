use super::*;
use crate::vfs::{DeterministicVfs, Operation, Vfs};
use std::path::Path;
use std::sync::Arc;

fn prepared() -> (Arc<DeterministicVfs>, AuthorityDatabase) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let database = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    database.set_worker_lease_test_time(100_000);
    (vfs, database)
}

fn seed(database: &mut AuthorityDatabase, id: &str) {
    seed_at(database, id, 1_000);
}

fn seed_at(database: &mut AuthorityDatabase, id: &str, available_at_ms: u64) {
    let mut tx = database.begin_with_identity_claim_scopes(7, 41).unwrap();
    enqueue(
        database,
        &mut tx,
        EnqueueRequest {
            task_id: id.to_owned(),
            user_id: 41,
            tenant_id: "tenant-a".to_owned(),
            task_kind: "lease-kind".to_owned(),
            payload: json!({}),
            idempotency_key: id.to_owned(),
            request_digest: "a".repeat(64),
            priority: 100,
            available_at_ms,
            now_ms: 1_000,
        },
    )
    .unwrap();
    database.commit(tx).unwrap();
}

fn take(database: &mut AuthorityDatabase, worker: &str, observed: u64) -> Option<Value> {
    let mut tx = database.begin_with_identity_claim_scopes(7, 41).unwrap();
    let response = claim_next(
        database,
        &mut tx,
        worker,
        observed,
        10_000,
        &["lease-kind".into()],
    )
    .unwrap();
    if response.is_some() {
        database.commit(tx).unwrap();
    }
    response.map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn active_projection_crosses_queue_pages_and_includes_leased_work_once() {
    let (_, mut db) = prepared();
    let count = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS + 1;
    for ordinal in 0..count {
        seed(&mut db, &format!("active-{ordinal:05}"));
    }
    let read = |db: &AuthorityDatabase, owner| {
        let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
        serde_json::from_slice::<Value>(
            &active_list(db, &mut tx, &["lease-kind".into()], owner).unwrap(),
        )
        .unwrap()
    };
    let queued = read(&db, Some(41));
    assert_eq!(queued.as_array().unwrap().len(), count);
    assert_eq!(queued[0]["taskId"], "active-00000");
    take(&mut db, "active-holder", 100_000).unwrap();
    let active = read(&db, None);
    assert_eq!(active.as_array().unwrap().len(), count);
    assert_eq!(
        active
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["status"] == "running")
            .count(),
        1
    );
    assert_eq!(read(&db, Some(42)), json!([]));
}

#[test]
fn conversation_publication_dependency_rejects_a_commit_after_takeover() {
    let (_, mut db) = prepared();
    let task_id = "conversation-attempt:publishing";
    let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    enqueue(
        &db,
        &mut tx,
        EnqueueRequest {
            task_id: task_id.into(),
            user_id: 41,
            tenant_id: "tenant-a".into(),
            task_kind: "conversation-attempt".into(),
            payload: json!({"attemptId":"publishing"}),
            idempotency_key: task_id.into(),
            request_digest: "a".repeat(64),
            priority: 100,
            available_at_ms: 1_000,
            now_ms: 1_000,
        },
    )
    .unwrap();
    db.commit(tx).unwrap();
    let mut claim_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    claim_next(
        &db,
        &mut claim_tx,
        "old",
        1,
        10_000,
        &["conversation-attempt".into()],
    )
    .unwrap()
    .unwrap();
    db.commit(claim_tx).unwrap();

    let mut publication = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    require_conversation_publication_claim(
        &db,
        &mut publication,
        "publishing",
        task_id,
        Some(&PublicationClaim {
            worker_id: "old".into(),
            fencing_token: 1,
        }),
        false,
        false,
    )
    .unwrap();
    // A domain write disjoint from the job: only the fence's read dependency
    // can prevent this otherwise valid transaction from committing late.
    let visible = EntityKey::new(7, 41, "publication_test", b"visible").unwrap();
    db.entity_put(&mut publication, visible.clone(), b"old".to_vec())
        .unwrap();
    db.set_worker_lease_test_time(110_000);
    let mut replacement = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let claimed = claim_next(
        &db,
        &mut replacement,
        "new",
        1,
        10_000,
        &["conversation-attempt".into()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&claimed).unwrap()["fencingToken"],
        2
    );
    db.commit(replacement).unwrap();
    assert!(db.commit(publication).is_err());

    let mut current = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    assert!(db.entity_get(&mut current, &visible).unwrap().is_none());
    require_conversation_publication_claim(
        &db,
        &mut current,
        "publishing",
        task_id,
        Some(&PublicationClaim {
            worker_id: "new".into(),
            fencing_token: 2,
        }),
        false,
        false,
    )
    .unwrap();
    db.entity_put(&mut current, visible, b"new".to_vec())
        .unwrap();
    db.commit(current).unwrap();
}

#[test]
fn utc_queue_eligibility_does_not_follow_a_lease_high_water_after_rollback() {
    let (_, mut db) = prepared();
    seed(&mut db, "future-slot");
    let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let mut job = read_job(&db, &mut tx, "future-slot").unwrap().unwrap();
    remove_queued_index(&db, &mut tx, &job).unwrap();
    job.available_at_ms = 150_000;
    put_job(&db, &mut tx, &job).unwrap();
    put_queued_index(&db, &mut tx, &job).unwrap();
    db.commit(tx).unwrap();
    db.set_worker_lease_test_time(200_000);
    db.set_worker_queue_test_time(90_000);
    assert!(take(&mut db, "holder", 250_000).is_none());
    db.set_worker_queue_test_time(150_000);
    let claimed = take(&mut db, "holder", 1).unwrap();
    assert_eq!(claimed["fencingToken"], 1);
    assert_eq!(claimed["leaseDeadlineMs"], 210_000);
}

#[test]
fn a_steady_stream_of_expiring_leases_cannot_starve_queued_work() {
    let (_, mut db) = prepared();
    // Holders that die in turn: one 10 s lease expires every 2.5 s, so an
    // expired lease is due at every claim below.
    for ordinal in 0..4_u64 {
        db.set_worker_lease_test_time(100_000 + 2_500 * ordinal);
        seed(&mut db, &format!("storm-{ordinal}"));
        assert_eq!(
            take(&mut db, "storm", 1).unwrap()["taskId"],
            format!("storm-{ordinal}")
        );
    }
    // Claimable after storm-0's lease expired (110_000), before the others.
    seed_at(&mut db, "waiting", 111_000);
    let mut claimed = Vec::new();
    for step in 0..8_u64 {
        db.set_worker_lease_test_time(120_000 + 2_500 * step);
        let job = take(&mut db, "storm", 1).expect("a claim is due at every step");
        claimed.push((
            job["taskId"].as_str().unwrap().to_owned(),
            job["fencingToken"].as_u64().unwrap(),
        ));
    }
    // It waits only for the one lease that expired before it was claimable;
    // the storm keeps its deadline order and every takeover advances the fence.
    let expected: [(&str, u64); 8] = [
        ("storm-0", 2),
        ("waiting", 1),
        ("storm-1", 2),
        ("storm-2", 2),
        ("storm-3", 2),
        ("storm-0", 3),
        ("waiting", 2),
        ("storm-1", 3),
    ];
    assert_eq!(claimed, expected.map(|(id, fence)| (id.to_owned(), fence)));
}

#[test]
fn claim_order_measures_each_wait_on_its_own_clock_after_a_utc_rollback() {
    let (_, mut db) = prepared();
    seed(&mut db, "held");
    assert_eq!(
        take(&mut db, "holder", 1).unwrap()["leaseDeadlineMs"],
        110_000
    );
    seed_at(&mut db, "queued", 95_000);
    // UTC fell 20 s behind the advancing lease clock: the lease has been
    // claimable for 10 s, the queued job for 5 s though its raw time is earlier.
    db.set_worker_lease_test_time(120_000);
    db.set_worker_queue_test_time(100_000);
    let first = take(&mut db, "successor", 1).unwrap();
    assert_eq!(
        (&first["taskId"], &first["fencingToken"]),
        (&json!("held"), &json!(2))
    );
    assert_eq!(take(&mut db, "successor", 1).unwrap()["taskId"], "queued");
}

#[test]
fn caller_observations_cannot_revive_or_prematurely_expire_a_claim() {
    let (_, mut db) = prepared();
    seed(&mut db, "owned-job");
    let first = take(&mut db, "holder", 1).unwrap();
    assert_eq!(first["leaseDeadlineMs"], 110_000);
    assert!(take(&mut db, "rival", 800_000).is_none());
    db.set_worker_lease_test_time(110_000);
    let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let state: Value =
        serde_json::from_slice(&claim_state(&db, &mut tx, "owned-job", "holder", 1, 1).unwrap())
            .unwrap();
    assert_eq!(state["ok"], false);
    let pulse: Value = serde_json::from_slice(
        &heartbeat(
            &db,
            &mut tx,
            HeartbeatRequest {
                task_id: "owned-job",
                worker_id: "holder",
                fence: 1,
                now_ms: 1,
                lease_ms: 60_000,
                replay_cursor: 1,
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(pulse["ok"], false);
    let terminal: Value = serde_json::from_slice(
        &complete(
            &db,
            &mut tx,
            CompleteRequest {
                task_id: "owned-job",
                worker_id: "holder",
                fence: 1,
                now_ms: 1,
                terminal_status: "succeeded",
                result_ref: "",
                replay_cursor: 1,
                error: json!({}),
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(terminal["ok"], false);
    drop(tx);
    let next = take(&mut db, "rival", 1).unwrap();
    assert_eq!(next["fencingToken"], 2);
    assert_eq!(next["leaseDeadlineMs"], 120_000);
}

#[test]
fn reopening_with_a_rolled_back_clock_revokes_old_holders_and_recovers_the_index() {
    let (vfs, mut db) = prepared();
    seed(&mut db, "restart-job");
    let first = take(&mut db, "old-holder", 1).unwrap();
    let epoch = db.worker_lease_epoch();
    drop(db);
    vfs.crash().unwrap();
    let mut db = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    db.set_worker_lease_test_time(90_000);
    assert_ne!(db.worker_lease_epoch(), epoch);
    let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let state: Value = serde_json::from_slice(
        &claim_state(&db, &mut tx, "restart-job", "old-holder", 1, 1).unwrap(),
    )
    .unwrap();
    assert_eq!(state["ok"], false);
    drop(tx);
    let next = take(&mut db, "new-holder", 1).unwrap();
    assert_eq!(
        next["fencingToken"],
        first["fencingToken"].as_u64().unwrap() + 1
    );
    assert_eq!(next["leaseDeadlineMs"], 100_000);
}

fn horizon(database: &AuthorityDatabase) -> Value {
    let mut tx = database.begin_with_identity_claim_scopes(7, 41).unwrap();
    let bytes = claim_horizon(database, &mut tx, &["lease-kind".into()]).unwrap();
    assert!(
        !tx.has_business_mutation(),
        "a horizon probe must not write"
    );
    serde_json::from_slice::<Value>(&bytes).unwrap()["claimableInMs"].clone()
}

#[test]
fn claim_horizon_predicts_every_claim_by_the_same_clocks() {
    let (_, mut db) = prepared();
    db.set_worker_queue_test_time(1_000);
    assert_eq!(horizon(&db), Value::Null);
    seed(&mut db, "due");
    assert_eq!(horizon(&db), json!(0));
    assert_eq!(take(&mut db, "holder", 1).unwrap()["taskId"], "due");
    // The live lease (100_000 + 10_000) is the only future claim.
    assert_eq!(horizon(&db), json!(10_000));
    assert!(take(&mut db, "rival", 1).is_none());

    let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    enqueue(
        &db,
        &mut tx,
        EnqueueRequest {
            task_id: "delayed".to_owned(),
            user_id: 41,
            tenant_id: "tenant-a".to_owned(),
            task_kind: "lease-kind".to_owned(),
            payload: json!({}),
            idempotency_key: "delayed".to_owned(),
            request_digest: "b".repeat(64),
            priority: 900,
            available_at_ms: 4_000,
            now_ms: 1_000,
        },
    )
    .unwrap();
    db.commit(tx).unwrap();
    assert_eq!(horizon(&db), json!(3_000));
    assert!(take(&mut db, "rival", 1).is_none());
    db.set_worker_queue_test_time(4_000);
    assert_eq!(horizon(&db), json!(0));
    assert_eq!(take(&mut db, "rival", 1).unwrap()["taskId"], "delayed");

    assert_eq!(horizon(&db), json!(10_000));
    db.set_worker_lease_test_time(110_000);
    assert_eq!(horizon(&db), json!(0));
    let recovered = take(&mut db, "successor", 1).unwrap();
    assert_eq!(recovered["taskId"], "due");
    assert_eq!(recovered["fencingToken"], 2);
    assert_eq!(take(&mut db, "successor", 1).unwrap()["taskId"], "delayed");
    assert_eq!(horizon(&db), json!(10_000));

    // A lease from another authority lifecycle is claimable immediately.
    let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let mut job = read_job(&db, &mut tx, "due").unwrap().unwrap();
    let live_lease = lease_key(&tx, &job).unwrap();
    db.entity_delete(&mut tx, live_lease).unwrap();
    job.lease_authority_epoch = "0".repeat(32);
    job.lease_deadline_ms = 900_000;
    put_job(&db, &mut tx, &job).unwrap();
    put_lease_index(&db, &mut tx, &job).unwrap();
    db.commit(tx).unwrap();
    assert_eq!(horizon(&db), json!(0));
    assert_eq!(take(&mut db, "successor", 1).unwrap()["fencingToken"], 3);
}

#[test]
fn indexed_recovery_covers_legacy_and_both_sides_of_the_current_epoch() {
    let (_, mut db) = prepared();
    for (id, old_epoch) in [
        ("legacy", ""),
        ("older", "00000000000000000000000000000000"),
        ("newer", "ffffffffffffffffffffffffffffffff"),
    ] {
        seed(&mut db, id);
        assert_eq!(take(&mut db, "old-holder", 1).unwrap()["taskId"], id);
        let mut tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
        let mut job = read_job(&db, &mut tx, id).unwrap().unwrap();
        let old_key = lease_key(&tx, &job).unwrap();
        db.entity_delete(&mut tx, old_key).unwrap();
        job.lease_authority_epoch = old_epoch.to_owned();
        job.lease_deadline_ms = 500_000;
        put_job(&db, &mut tx, &job).unwrap();
        put_lease_index(&db, &mut tx, &job).unwrap();
        db.commit(tx).unwrap();
        let recovered = take(&mut db, "current-holder", 1).unwrap();
        assert_eq!(recovered["taskId"], id);
        assert_eq!(recovered["fencingToken"], 2);
    }
    assert!(take(&mut db, "rival", 600_000).is_none());
}

#[test]
fn claim_read_work_is_constant_after_five_hundred_twelve_queued_jobs() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 41).unwrap();
    for index in 0..512_u64 {
        enqueue(
            &database,
            &mut seed,
            EnqueueRequest {
                task_id: format!("bounded-job-{index:04}"),
                user_id: 41,
                tenant_id: "tenant-a".to_owned(),
                task_kind: "bounded-kind".to_owned(),
                payload: json!({"index": index}),
                idempotency_key: format!("bounded-key-{index:04}"),
                request_digest: format!("{index:064x}"),
                priority: 100,
                available_at_ms: 1_000 + index,
                now_ms: 1_000,
            },
        )
        .unwrap();
    }
    database.commit(seed).unwrap();

    vfs.arm_fault(None).unwrap();
    let mut claim = database.begin_with_identity_claim_scopes(7, 90).unwrap();
    let selected = claim_next(
        &database,
        &mut claim,
        "bounded-worker",
        2_000,
        60_000,
        &["bounded-kind".to_owned()],
    )
    .unwrap()
    .unwrap();
    let selected: Value = serde_json::from_slice(&selected).unwrap();
    assert_eq!(selected["taskId"], "bounded-job-0000");
    let reads = vfs
        .trace()
        .unwrap()
        .into_iter()
        .filter(|operation| operation == &Operation::Read)
        .count();
    assert!(reads <= 32, "claim performed {reads} physical reads");
    database.commit(claim).unwrap();
}

#[test]
fn heartbeat_decouples_from_conversation_publication_claim_occ() {
    let (_, mut db) = prepared();
    let task_id = "conversation-attempt:hb-occ";
    let mut seed_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    enqueue(
        &db,
        &mut seed_tx,
        EnqueueRequest {
            task_id: task_id.into(),
            user_id: 41,
            tenant_id: "tenant-a".into(),
            task_kind: "conversation-attempt".into(),
            payload: json!({"attemptId": "hb-occ"}),
            idempotency_key: task_id.into(),
            request_digest: "b".repeat(64),
            priority: 100,
            available_at_ms: 1_000,
            now_ms: 1_000,
        },
    )
    .unwrap();
    db.commit(seed_tx).unwrap();

    let mut claim_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let claimed: Value = serde_json::from_slice(
        &claim_next(
            &db,
            &mut claim_tx,
            "holder",
            1,
            10_000,
            &["conversation-attempt".into()],
        )
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(claimed["leaseDeadlineMs"], 110_000);
    db.commit(claim_tx).unwrap();

    // 1. In-flight publication transaction starts BEFORE a concurrent heartbeat commits.
    let mut pub_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    require_conversation_publication_claim(
        &db,
        &mut pub_tx,
        "hb-occ",
        task_id,
        Some(&PublicationClaim {
            worker_id: "holder".into(),
            fencing_token: 1,
        }),
        false,
        false,
    )
    .unwrap();
    let visible1 = EntityKey::new(7, 41, "publication_test", b"hb-1").unwrap();
    db.entity_put(&mut pub_tx, visible1.clone(), b"ok-1".to_vec())
        .unwrap();

    // Concurrent heartbeat extends lease to 170_000 while pub_tx is in flight.
    db.set_worker_lease_test_time(105_000);
    let mut hb_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let hb_res: Value = serde_json::from_slice(
        &heartbeat(
            &db,
            &mut hb_tx,
            HeartbeatRequest {
                task_id,
                worker_id: "holder",
                fence: 1,
                now_ms: 105_000,
                lease_ms: 65_000,
                replay_cursor: 3,
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(hb_res["ok"], true);
    assert_eq!(hb_res["job"]["leaseDeadlineMs"], 170_000);
    assert_eq!(hb_res["job"]["heartbeatAtMs"], 105_000);
    assert_eq!(hb_res["job"]["replayCursor"], 3);
    db.commit(hb_tx).unwrap();

    // pub_tx MUST commit cleanly with ZERO OCC `database_conflict`!
    db.commit(pub_tx)
        .expect("heartbeat must not cause OCC conflict on concurrent publication claim");

    // 2. Advance past initial claim deadline (110_000) into heartbeat-renewed window (130_000).
    db.set_worker_lease_test_time(130_000);
    let mut pub_tx2 = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    require_conversation_publication_claim(
        &db,
        &mut pub_tx2,
        "hb-occ",
        task_id,
        Some(&PublicationClaim {
            worker_id: "holder".into(),
            fencing_token: 1,
        }),
        false,
        false,
    )
    .expect("renewed heartbeat keeps claim valid past initial lease deadline");
    let visible2 = EntityKey::new(7, 41, "publication_test", b"hb-2").unwrap();
    db.entity_put(&mut pub_tx2, visible2.clone(), b"ok-2".to_vec())
        .unwrap();

    // Another concurrent heartbeat while pub_tx2 is in flight -> STILL zero OCC conflict!
    let mut hb_tx2 = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let hb_res2: Value = serde_json::from_slice(
        &heartbeat(
            &db,
            &mut hb_tx2,
            HeartbeatRequest {
                task_id,
                worker_id: "holder",
                fence: 1,
                now_ms: 130_000,
                lease_ms: 60_000,
                replay_cursor: 7,
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(hb_res2["ok"], true);
    assert_eq!(hb_res2["job"]["leaseDeadlineMs"], 190_000);
    db.commit(hb_tx2).unwrap();
    db.commit(pub_tx2)
        .expect("second concurrent heartbeat must also not conflict with publication");

    // `get` and `active_list` reflect the merged heartbeat state and consistent lease index.
    let mut read_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    let fetched: Value =
        serde_json::from_slice(&get(&db, &mut read_tx, task_id, 41).unwrap().unwrap()).unwrap();
    assert_eq!(fetched["leaseDeadlineMs"], 190_000);
    assert_eq!(fetched["heartbeatAtMs"], 130_000);
    assert_eq!(fetched["replayCursor"], 7);
    let active: Value = serde_json::from_slice(
        &active_list(
            &db,
            &mut read_tx,
            &["conversation-attempt".into()],
            Some(41),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(active.as_array().unwrap().len(), 1);
    drop(read_tx);

    // 3. Cancellation STILL strictly fences an in-flight publication via OCC!
    let mut pub_tx3 = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    require_conversation_publication_claim(
        &db,
        &mut pub_tx3,
        "hb-occ",
        task_id,
        Some(&PublicationClaim {
            worker_id: "holder".into(),
            fencing_token: 1,
        }),
        false,
        false,
    )
    .unwrap();
    let visible3 = EntityKey::new(7, 41, "publication_test", b"hb-3").unwrap();
    db.entity_put(&mut pub_tx3, visible3, b"must-fail".to_vec())
        .unwrap();

    let mut cancel_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    request_cancel(&db, &mut cancel_tx, task_id, 41, 131_000, "user_stop")
        .unwrap()
        .unwrap();
    db.commit(cancel_tx).unwrap();
    assert!(
        db.commit(pub_tx3).is_err(),
        "concurrent request_cancel MUST still reject in-flight publication via OCC"
    );

    // 4. Expired heartbeat window STILL strictly refuses publication!
    db.set_worker_lease_test_time(200_000);
    let mut expired_tx = db.begin_with_identity_claim_scopes(7, 41).unwrap();
    assert!(
        require_conversation_publication_claim(
            &db,
            &mut expired_tx,
            "hb-occ",
            task_id,
            Some(&PublicationClaim {
                worker_id: "holder".into(),
                fencing_token: 1,
            }),
            true,
            false,
        )
        .is_err(),
        "expired lease without renewal must still refuse publication"
    );
}

#[test]
fn active_list_projects_attempt_id_and_owner_scoped_operations_isolate_users() {
    let (_vfs, mut db) = prepared();
    db.set_worker_queue_test_time(100_000);
    let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
    enqueue(
        &db,
        &mut tx,
        EnqueueRequest {
            task_id: "conversation-attempt:att-11".into(),
            user_id: 11,
            tenant_id: "tenant-7".into(),
            task_kind: "conversation-attempt".into(),
            payload: json!({"conversationId": "conv-11", "attemptId": "att-11"}),
            idempotency_key: "k-11".into(),
            request_digest: "a".repeat(64),
            priority: 10,
            available_at_ms: 100_000,
            now_ms: 100_000,
        },
    )
    .unwrap();
    enqueue(
        &db,
        &mut tx,
        EnqueueRequest {
            task_id: "conversation-attempt:att-22".into(),
            user_id: 22,
            tenant_id: "tenant-7".into(),
            task_kind: "conversation-attempt".into(),
            payload: json!({"conversationId": "conv-22"}),
            idempotency_key: "k-22".into(),
            request_digest: "b".repeat(64),
            priority: 1,
            available_at_ms: 105_000,
            now_ms: 100_000,
        },
    )
    .unwrap();
    db.commit(tx).unwrap();

    // active_list projects attemptId when present and omits it when absent.
    let mut rtx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
    let rows_11: Value = serde_json::from_slice(
        &active_list(&db, &mut rtx, &["conversation-attempt".into()], Some(11)).unwrap(),
    )
    .unwrap();
    assert_eq!(rows_11.as_array().unwrap().len(), 1);
    assert_eq!(rows_11[0]["taskId"], "conversation-attempt:att-11");
    assert_eq!(rows_11[0]["attemptId"], "att-11");
    let rows_22: Value = serde_json::from_slice(
        &active_list(&db, &mut rtx, &["conversation-attempt".into()], Some(22)).unwrap(),
    )
    .unwrap();
    assert_eq!(rows_22.as_array().unwrap().len(), 1);
    assert!(rows_22[0].get("attemptId").is_none());

    // claim_horizon_for_owner returns each owner's independent horizon.
    let h11: Value = serde_json::from_slice(
        &claim_horizon_for_owner(&db, &mut rtx, &["conversation-attempt".into()], Some(11))
            .unwrap(),
    )
    .unwrap();
    let h22: Value = serde_json::from_slice(
        &claim_horizon_for_owner(&db, &mut rtx, &["conversation-attempt".into()], Some(22))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(h11["claimableInMs"], 0);
    assert_eq!(h22["claimableInMs"], 5_000);
    drop(rtx);

    // Owner 22 cannot claim owner 11's ready job; owner 11 claims its own job.
    let mut c22 = db.begin_with_identity_claim_scopes(7, 22).unwrap();
    assert!(claim_next_for_owner(
        &db,
        &mut c22,
        "w-22",
        100_000,
        60_000,
        &["conversation-attempt".into()],
        Some(22),
    )
    .unwrap()
    .is_none());
    drop(c22);

    let mut c11 = db.begin_with_identity_claim_scopes(7, 11).unwrap();
    let claimed: Value = serde_json::from_slice(
        &claim_next_for_owner(
            &db,
            &mut c11,
            "w-11",
            100_000,
            60_000,
            &["conversation-attempt".into()],
            Some(11),
        )
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(claimed["taskId"], "conversation-attempt:att-11");
    let fence = claimed["fencingToken"].as_u64().unwrap();
    db.commit(c11).unwrap();

    // Wrong owner is rejected by heartbeat, claim_state, defer, and complete.
    let mut wrong = db.begin_with_identity_claim_scopes(7, 22).unwrap();
    let hb_wrong: Value = serde_json::from_slice(
        &heartbeat_for_owner(
            &db,
            &mut wrong,
            HeartbeatRequest {
                task_id: "conversation-attempt:att-11",
                worker_id: "w-11",
                fence,
                now_ms: 101_000,
                lease_ms: 60_000,
                replay_cursor: 1,
            },
            Some(22),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(hb_wrong, json!({"ok": false, "error": "stale_fence"}));
    let cs_wrong: Value = serde_json::from_slice(
        &claim_state_for_owner(
            &db,
            &mut wrong,
            "conversation-attempt:att-11",
            "w-11",
            fence,
            101_000,
            Some(22),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cs_wrong, json!({"ok": false, "error": "stale_fence"}));
    let def_wrong: Value = serde_json::from_slice(
        &defer_for_owner(
            &db,
            &mut wrong,
            DeferRequest {
                task_id: "conversation-attempt:att-11",
                worker_id: "w-11",
                fence,
                now_ms: 101_000,
                available_at_ms: 102_000,
                automation_clock: false,
                replay_cursor: 0,
                observed_cancel_sequence: 0,
                observed_wake_sequence: 0,
            },
            Some(22),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(def_wrong, json!({"ok": false, "error": "stale_fence"}));
    let comp_wrong: Value = serde_json::from_slice(
        &complete_for_owner(
            &db,
            &mut wrong,
            CompleteRequest {
                task_id: "conversation-attempt:att-11",
                worker_id: "w-11",
                fence,
                now_ms: 101_000,
                terminal_status: "succeeded",
                result_ref: "ok",
                replay_cursor: 0,
                error: json!({}),
            },
            Some(22),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        comp_wrong,
        json!({"ok": false, "error": "stale_fence_or_cancelled"})
    );
    drop(wrong);

    // Matching owner succeeds.
    let mut right = db.begin_with_identity_claim_scopes(7, 11).unwrap();
    let comp_right: Value = serde_json::from_slice(
        &complete_for_owner(
            &db,
            &mut right,
            CompleteRequest {
                task_id: "conversation-attempt:att-11",
                worker_id: "w-11",
                fence,
                now_ms: 101_000,
                terminal_status: "succeeded",
                result_ref: "ok",
                replay_cursor: 0,
                error: json!({}),
            },
            Some(11),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(comp_right["ok"], true);
    db.commit(right).unwrap();
}
