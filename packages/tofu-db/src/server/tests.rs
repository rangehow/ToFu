use super::*;
use crate::protocol::{
    read_frame, read_frame_or_eof_with_admission, write_frame, PROTOCOL_VERSION,
};
use crate::turn_search_projection::TurnSearchDocument;
use crate::vfs::{DeterministicVfs, Vfs};
use serde_json::{json, Value};
use std::io::Cursor;
use std::sync::Arc;

fn hello() -> Hello {
    Hello {
        correlation_id: [1; 16],
        minimum_version: PROTOCOL_VERSION,
        maximum_version: PROTOCOL_VERSION,
        schema_ids: vec![STORAGE_SCHEMA_VERSION],
        auth_token: [9; crate::protocol::AUTH_TOKEN_BYTES],
    }
}

fn request(operation: &str, owner_id: u64, payload: Value) -> Request {
    Request {
        correlation_id: [2; 16],
        deadline_unix_ms: 10_000,
        owner_id,
        tenant_id: Some(7),
        command_id: None,
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: operation.to_owned(),
        payload: serde_json::to_vec(&payload).unwrap(),
    }
}

fn scope() -> AuthenticatedScope {
    AuthenticatedScope {
        owner_id: 11,
        tenant_id: Some(7),
    }
}

fn authenticator() -> StorageV2Authenticator {
    StorageV2Authenticator::new(&[9; crate::protocol::AUTH_TOKEN_BYTES], scope()).unwrap()
}

#[test]
fn resume_anchor_conflict_echoes_the_bare_conflict_code_on_the_wire() {
    // An anchor that does not match the current settlement is an ordinary
    // optimistic-concurrency conflict, exactly like the SQL authority's
    // "The requested resume anchor is not current." It is NOT a
    // ConflictFence literal: those are reserved for the deterministic
    // worker-claim ownership fences and the command-receipt identity
    // fence. Pin the wire shape here because
    // turn.attempt.create's admission path is what a Coordinator hits
    // when it echoes a stale or mistyped resume anchor.
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    let mut create = request(
        "conversation.create",
        11,
        json!({
            "conv_id": "anchor-wire", "user_id": 11, "title": "Anchor wire", "settings": {}
        }),
    );
    create.command_id = Some("anchor-wire-conversation".into());
    assert_eq!(session.dispatch(&mut database, &create, 500).status, 0);
    let mut seed = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "anchor-wire", "user_id": 11,
            "command_id": "anchor-wire-seed", "actor": "assistant", "kind": "reply",
            "turn_id": "anchor-wire-turn",
            "projection": {"content": "done", "thinking": "", "segments": [], "toolRounds": []},
            "settlement": {"outcome": "completed", "cause": "fixture", "resumeOptions": [
                {"operation": "regenerate", "anchor": {"type": "turn_start"}}]},
            "defaults": {"allowCreate": true, "title": "Anchor wire", "settings": {},
                         "created_at_ms": 1_000}
        }),
    );
    seed.command_id = Some("anchor-wire-seed-receipt".into());
    let seeded = session.dispatch(&mut database, &seed, 1_000);
    assert_eq!(seeded.status, 0, "seed refused: {:?}", seeded.error_message);
    let mut stale = request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": "anchor-wire", "turn_id": "anchor-wire-turn", "user_id": 11,
            "command_id": "anchor-wire-stale", "operation": "regenerate",
            "dispatch_mode": "conversation_executor", "target_actor": "assistant",
            "target_kind": "reply", "expected_projection_revision": 1, "config": {},
            "resume_anchor": {"type": "tool_checkpoint"}
        }),
    );
    stale.command_id = Some("anchor-wire-stale-receipt".into());
    let refused = session.dispatch(&mut database, &stale, 2_000);
    assert_eq!(
        refused.error_code.as_deref(),
        Some("database_conflict"),
        "unexpected refusal: {:?}",
        refused.error_message
    );
    assert_eq!(refused.error_message.as_deref(), Some("database_conflict"));
    assert!(!refused.retryable);
    let mut advertised = stale.clone();
    advertised.command_id = Some("anchor-wire-advertised-receipt".into());
    advertised.payload = serde_json::to_vec(&json!({
        "conversation_id": "anchor-wire", "turn_id": "anchor-wire-turn", "user_id": 11,
        "command_id": "anchor-wire-advertised", "operation": "regenerate",
        "dispatch_mode": "conversation_executor", "target_actor": "assistant",
        "target_kind": "reply", "expected_projection_revision": 1, "config": {},
        "resume_anchor": {"type": "turn_start"}
    }))
    .unwrap();
    let accepted = session.dispatch(&mut database, &advertised, 3_000);
    assert_eq!(
        accepted.status, 0,
        "advertised anchor refused: {:?}",
        accepted.error_message
    );
}

#[test]
fn a_reused_command_id_names_its_receipt_conflict_on_the_wire() {
    // A command ID whose receipt names another request carries the same
    // literal reason the SQL authority returns. A conversation command
    // reused with other content was already accepted; a client that saw
    // only the bare code took it for a closed steer window and queued the
    // input a second time (2026-11-17 Global Router re-forwards).
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    let create = |title: &str| {
        let mut create = request(
            "conversation.create",
            11,
            json!({"conv_id": "reuse-wire", "user_id": 11, "title": title, "settings": {}}),
        );
        create.command_id = Some("reuse-wire-command".into());
        create
    };
    let created = session.dispatch(&mut database, &create("First"), 500);
    assert_eq!(
        created.status, 0,
        "create refused: {:?}",
        created.error_message
    );
    let replay = session.dispatch(&mut database, &create("First"), 600);
    assert_eq!(
        replay.status, 0,
        "identical replay refused: {:?}",
        replay.error_message
    );
    let reused = session.dispatch(&mut database, &create("Second"), 700);
    assert_eq!(reused.error_code.as_deref(), Some("database_conflict"));
    assert_eq!(
        reused.error_message.as_deref(),
        Some(crate::semantic_executor::COMMAND_ID_REUSED)
    );
    assert!(!reused.retryable);
}

#[test]
fn recovery_snapshot_reads_published_state_while_writer_is_held() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    let work_id = format!("pw_{:x}", Sha256::digest(b"task"));
    let mut start = request(
        "project_brain.work.start",
        11,
        json!({
            "owner_user_id": 11, "project_key": "/recovery",
            "work_item": {"id": &work_id[..27], "taskId": "task", "status": "active",
                "title": "Recover me", "startedAt": 1, "conversationId": "conversation",
                "trigger": "file_write", "changedPaths": [], "artifacts": [],
                "resultSummary": "", "finishedAt": null,
                "_titlePriority": 100, "_titleRefined": false}, "timestamp": 1
        }),
    );
    start.command_id = Some("recovery-seed".into());
    let seeded = session.dispatch(&mut database, &start, 1_000);
    assert_eq!(seeded.status, 0, "{:?}", seeded.error_message);
    let before = database.logical_outbox_status(7, 11).unwrap().last_sequence;
    let wal_before = database.wal_len().unwrap();
    let published = database.enable_published_queries().unwrap();
    let database = Mutex::new(database);
    let stores = StorageV2Stores::new(&database, None).with_published_queries(published);
    let crate::authority_admission::Admission::Entered(_permit) = stores
        .authority_admission
        .acquire(Instant::now() + Duration::from_secs(1), &mut || true)
        .unwrap()
    else {
        panic!("writer admission failed")
    };
    let guard = database.lock().unwrap();
    let mut snapshot = request("project_brain.recovery.snapshot", 11, json!({}));
    snapshot.command_id = Some("recovery-read".into());
    snapshot.deadline_unix_ms = 1_100;
    let RequestDispatch::Responded(response) = dispatch_one_request(
        &stores,
        &session,
        &snapshot,
        false,
        1_000,
        &mut || 1_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("recovery disconnected")
    };
    assert_eq!(response.status, 0, "{:?}", response.error_message);
    let page: Value = serde_json::from_slice(&response.payload).unwrap();
    assert_eq!(page["projects"][0]["workItems"][0]["taskId"], "task");
    assert_eq!(page["capped"], false);
    assert_eq!(guard.wal_len().unwrap(), wal_before);
    assert_eq!(
        guard.logical_outbox_status(7, 11).unwrap().last_sequence,
        before
    );
    // Snapshot routing never bypasses the normal admission boundary.
    snapshot.owner_id = 12;
    let RequestDispatch::Responded(denied) = dispatch_one_request(
        &stores,
        &session,
        &snapshot,
        false,
        1_000,
        &mut || 1_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("denied recovery disconnected")
    };
    assert_eq!(
        denied.error_code.as_deref(),
        Some("authority_scope_mismatch")
    );
}

#[test]
fn canonical_dispatch_payload_survives_transfer_and_public_mutation_discards_proof() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    for (index, value) in [
        json!({"text":"plain"}),
        json!({"text":"\n\\\"中".repeat(10000)}),
        json!({"numbers":[u64::MAX, i64::MIN, 1.25, -0.0, 1e-200]}),
        json!({"escaped\nkey": [null, true, null]}),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("proof-{index}");
        let mut put = request(
            "record.put",
            11,
            json!({"namespace":"proof", "key":key, "value":value, "user_id":11}),
        );
        put.command_id = Some(format!("put-{key}"));
        assert_eq!(session.dispatch(&mut database, &put, 1000).status, 0);
        let get = request(
            "record.get",
            11,
            json!({"namespace":"proof", "key":key, "user_id":11}),
        );
        let admitted = session.admit(&get, 1000).unwrap();
        let response = session.dispatch_admitted(
            &mut database,
            admitted,
            1000,
            AuthorityGarbageCollectionBudget::conservative(),
        );
        assert_eq!(response.status, 0);
        assert_eq!(
            response.canonical_payload(),
            Some(response.payload.as_slice())
        );
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["value"], value);
        // The public API exposes a Vec only after consuming the capsule.
        // Rewrapping even byte-identical public bytes cannot mint a proof.
        let mut public = response.into_response();
        assert!(DispatchedResponse::from(public.clone())
            .canonical_payload()
            .is_none());
        public.payload = b"not JSON".to_vec();
        let mutated = DispatchedResponse::from(public);
        assert!(mutated.canonical_payload().is_none());
    }
    let missing = request(
        "record.get",
        11,
        json!({"namespace":"proof","key":"missing","user_id":11}),
    );
    let response = session.dispatch_admitted(
        &mut database,
        session.admit(&missing, 1000).unwrap(),
        1000,
        AuthorityGarbageCollectionBudget::conservative(),
    );
    // The exact absence literal is certified by the immutable IR shape.
    // Public extraction still destroys both canonical and snapshot proof.
    assert_eq!(response.canonical_payload(), Some(b"null".as_slice()));
    assert_eq!(response.payload, b"null");
    let public = DispatchedResponse::from(response.into_response());
    assert!(public.canonical_payload().is_none());
    assert!(!public.snapshot_cacheable());
    let denied = request(
        "record.get",
        12,
        json!({"namespace":"proof","key":"proof-0","user_id":12}),
    );
    assert_eq!(
        session.dispatch(&mut database, &denied, 1000).status,
        STATUS_FORBIDDEN
    );
}

#[test]
fn commit_notice_reencoding_and_unverified_literals_do_not_inherit_payload_proof() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    let mut put = request(
        "record.put",
        11,
        json!({"namespace":"proof","key":"notice","value":{"v":1},"user_id":11}),
    );
    put.command_id = Some("notice-put".to_owned());
    assert_eq!(session.dispatch(&mut database, &put, 1000).status, 0);
    let get = request(
        "record.get",
        11,
        json!({"namespace":"proof","key":"notice","user_id":11}),
    );
    let admitted = session.admit(&get, 1000).unwrap();
    let selected = execute_admitted_request_with_notices(
        &mut database,
        admitted,
        1000,
        AuthorityGarbageCollectionBudget::conservative(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(selected.json_proven());
    let response = session.finish_admitted(
        admitted,
        Ok(selected),
        vec![crate::authority::ConversationCommitNotice {
            user_id: 11,
            key: "conversation".to_owned(),
            sequence: 1,
        }],
    );
    assert_eq!(response.status, 0);
    assert!(response.canonical_payload().is_none());
    let payload: Value = serde_json::from_slice(&response.payload).unwrap();
    assert_eq!(payload["value"]["value"], json!({"v":1}));
    for bytes in [
        b"[18446744073709551616,1.25]".as_slice(),
        b"[-0,1.5]",
        b"[1,]",
        b"1e400",
    ] {
        let response = session.finish_admitted(
            admitted,
            Ok(crate::transaction_ir::IrResponse::unverified(
                bytes.to_vec(),
            )),
            Vec::new(),
        );
        assert!(response.canonical_payload().is_none());
        assert_eq!(response.payload, bytes);
    }
}

#[test]
fn integrity_error_response_carries_the_bounded_diagnostic() {
    let req = request("turn.event.record", 11, json!({}));
    let response = error_response(
        &req,
        STORAGE_SCHEMA_VERSION,
        SessionDispatchError::Execution(crate::semantic_executor::integrity_failure(
            "stored turn projection\nis missing segments",
        )),
    );
    assert_eq!(response.status, STATUS_INTEGRITY_FAILURE);
    assert_eq!(response.error_code.as_deref(), Some("database_integrity"));
    let message = response.error_message.unwrap();
    assert!(message.contains("stored turn projection is missing segments"));
    assert!(!message.contains('\n'));
}

#[test]
fn validation_fence_names_its_literal_while_other_invalid_input_stays_opaque() {
    let req = request("turn.event.record", 11, json!({}));
    let respond = |error: io::Error| {
        error_response(
            &req,
            STORAGE_SCHEMA_VERSION,
            SessionDispatchError::Execution(crate::semantic_executor::map_storage_error(error)),
        )
    };
    let fenced = respond(crate::semantic_executor::validation_fence(
        "attempt event exceeds the conversation-sync document bound",
    ));
    assert_eq!(fenced.status, STATUS_BAD_REQUEST);
    assert_eq!(
        fenced.error_code.as_deref(),
        Some("database_protocol_error")
    );
    assert!(!fenced.retryable);
    assert_eq!(
        fenced.error_message.as_deref(),
        Some("attempt event exceeds the conversation-sync document bound")
    );
    let opaque = respond(io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid type: string \"private user-body\"",
    ));
    assert_eq!(
        opaque.error_code.as_deref(),
        Some("database_protocol_error")
    );
    assert_eq!(
        opaque.error_message.as_deref(),
        Some("turn.event.record: invalid payload")
    );
    assert!(
        !opaque
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("private user-body"),
        "opaque error message must never echo request values"
    );
}

#[test]
fn framed_request_negotiates_dispatches_and_preserves_correlation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    assert_eq!(session.negotiated().schema_id, STORAGE_SCHEMA_VERSION);
    let request = request("desktop.egress_agent.get", 11, json!({"owner_user_id": 11}));
    let mut request_frame = Vec::new();
    write_frame(&mut request_frame, &Message::Request(request.clone())).unwrap();
    let decoded = read_frame(&mut Cursor::new(request_frame)).unwrap();
    let response = session
        .dispatch_message(&mut database, &decoded, 1_000)
        .unwrap();
    let mut response_frame = Vec::new();
    write_frame(&mut response_frame, &response).unwrap();
    let Message::Response(response) = read_frame(&mut Cursor::new(response_frame)).unwrap() else {
        panic!("server response was not a response message");
    };
    assert_eq!(response.status, 0);
    assert_eq!(response.correlation_id, request.correlation_id);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.payload).unwrap(),
        json!({"present": false, "agent_id": "", "updated_at_ms": 0})
    );
}

#[test]
fn authentication_and_cross_owner_fail_before_storage_io() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(std::path::Path::new("/data")).unwrap();
    vfs.sync_directory(std::path::Path::new("/")).unwrap();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    let authenticator = authenticator();
    let mut wrong_token = hello();
    wrong_token.auth_token = [8; crate::protocol::AUTH_TOKEN_BYTES];
    assert_eq!(
        authenticator.authenticate(&wrong_token).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let rendered = format!("{authenticator:?}");
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("9, 9"));

    let session = authenticator.authenticate(&hello()).unwrap();
    let cross_owner_request = request("desktop.egress_agent.get", 12, json!({"owner_user_id": 12}));
    vfs.arm_fault(None).unwrap();
    let response = session.dispatch(&mut database, &cross_owner_request, 1_000);
    assert_eq!(response.status, STATUS_FORBIDDEN);
    assert_eq!(
        response.error_code.as_deref(),
        Some("authority_scope_mismatch")
    );
    assert!(vfs.trace().unwrap().is_empty());

    let mut wrong_schema = request("desktop.egress_agent.get", 11, json!({"owner_user_id": 11}));
    wrong_schema.schema_id += 1;
    let response = session.dispatch(&mut database, &wrong_schema, 1_000);
    assert_eq!(response.status, STATUS_BAD_REQUEST);
    assert_eq!(response.schema_id, STORAGE_SCHEMA_VERSION);
    assert_eq!(response.correlation_id, wrong_schema.correlation_id);
    assert_eq!(
        response.error_code.as_deref(),
        Some("schema_not_negotiated")
    );
}

#[test]
fn authenticated_session_rejects_non_request_messages() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let session = authenticator().authenticate(&hello()).unwrap();
    assert_eq!(
        session
            .dispatch_message(&mut database, &Message::Hello(hello()), 1_000)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn connection_requires_authenticated_hello_and_runs_until_clean_boundary_eof() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let request = request("desktop.egress_agent.get", 11, json!({"owner_user_id": 11}));
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(request.clone())).unwrap();
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let frame_budget = FrameAdmissionBudget::maximum();
    let metrics = serve_connection(
        &mut reader,
        &mut output,
        &database,
        &authenticator(),
        &frame_budget,
        || 1_000,
    )
    .unwrap();
    assert_eq!(
        metrics,
        ConnectionMetrics {
            request_frames: 1,
            response_frames: 2,
        }
    );

    let mut responses = Cursor::new(output);
    let Message::Response(acknowledgement) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not emit a Hello acknowledgement");
    };
    assert_eq!(acknowledgement.correlation_id, hello().correlation_id);
    assert_eq!(acknowledgement.status, 0);
    assert!(acknowledgement.payload.is_empty());
    let Message::Response(response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not emit a request response");
    };
    assert_eq!(response.correlation_id, request.correlation_id);
    assert_eq!(response.status, 0);
    assert!(read_frame_or_eof_with_admission(&mut responses, |_| Ok(()))
        .unwrap()
        .is_none());
    assert_eq!(frame_budget.metrics().unwrap().in_flight_frames, 0);
    assert_eq!(frame_budget.metrics().unwrap().in_flight_bytes, 0);
}

#[test]
fn control_operations_answer_before_semantic_admission() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let health = request("system.health", 11, json!({}));
    let metrics_request = request("system.metrics", 11, json!({}));
    let unknown = request("system.nope", 11, json!({}));
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    for message in [&health, &metrics_request, &unknown] {
        write_frame(&mut input, &Message::Request(message.clone())).unwrap();
    }
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let frame_budget = FrameAdmissionBudget::maximum();
    let stores = StorageV2Stores::new(&database, None).with_control_observers(
        crate::control_ops::ControlObservers {
            wal_durability: Some("strict"),
            wal_flush_interval_milliseconds: Some(0),
            resource_budget: Some(json!({"memoryCapacityBytes": 4096})),
            ..crate::control_ops::ControlObservers::default()
        },
    );
    serve_connection_until(
        &mut reader,
        &mut output,
        stores,
        &authenticator(),
        &frame_budget,
        DEFAULT_SESSION_IDLE_TIMEOUT,
        || 1_000,
        || true,
    )
    .unwrap();

    let mut responses = Cursor::new(output);
    let Message::Response(_) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not emit a Hello acknowledgement");
    };
    let Message::Response(health_response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not answer system.health");
    };
    assert_eq!(health_response.status, 0);
    assert_eq!(health_response.correlation_id, health.correlation_id);
    let health_payload: Value = serde_json::from_slice(&health_response.payload).unwrap();
    assert_eq!(
        health_payload["contract"],
        json!(crate::control_ops::SYSTEM_HEALTH_CONTRACT)
    );
    assert_eq!(health_payload["ready"], json!(true));
    assert_eq!(health_payload["walDurability"], json!("strict"));
    assert_eq!(
        health_payload["resourceBudget"],
        json!({"memoryCapacityBytes": 4096})
    );

    let Message::Response(metrics_response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not answer system.metrics");
    };
    assert_eq!(metrics_response.status, 0);
    assert_eq!(
        metrics_response.correlation_id,
        metrics_request.correlation_id
    );
    let metrics_payload: Value = serde_json::from_slice(&metrics_response.payload).unwrap();
    assert_eq!(
        metrics_payload["contract"],
        json!(crate::control_ops::SYSTEM_METRICS_CONTRACT)
    );
    assert!(metrics_payload["commitStages"].is_array());
    assert!(metrics_payload["durability"].is_object());

    // Other system.* names still flow through semantic admission and fail
    // closed as unknown operations.
    let Message::Response(unknown_response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not answer the unknown operation");
    };
    assert_eq!(unknown_response.status, STATUS_BAD_REQUEST);
    assert_eq!(
        unknown_response.error_code.as_deref(),
        Some("unknown_operation")
    );
}

#[test]
fn command_parks_through_a_rotation_install_instead_of_bouncing_busy() {
    // Fill an authority to the hard WAL ceiling with the soft threshold
    // disabled, then reserve the rotation lane: appends backpressure
    // until the install completes. The framed command must be held by
    // the park loop and succeed after the install — an instant reject
    // (today's client-visible busy) fails this test.
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let rotation_barrier = std::sync::Arc::new(crate::rotation_barrier::RotationBarrier::new());
    let prepared = {
        let mut authority = database.lock().unwrap();
        let engine = authority.engine_mut_for_test();
        engine.set_rotation_threshold_bytes_for_test(crate::ACTIVE_LOG_CHECKPOINT_BYTES);
        for index in 0..31_u8 {
            let payload = vec![index; 2 * 1024 * 1024];
            engine
                .commit_transaction(b"large-seed", &[&payload])
                .unwrap();
        }
        match engine.try_prepare_rotation_checkpoint().unwrap() {
            crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
            other => panic!("expected a ready rotation, got {other:?}"),
        }
    };
    let mut command = request(
        "record.put",
        11,
        json!({"namespace": "bench", "key": "parked", "value": {"v": 1}}),
    );
    command.command_id = Some("parked-command-1".to_owned());
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(command.clone())).unwrap();
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let frame_budget = FrameAdmissionBudget::maximum();
    let stores = StorageV2Stores::new(&database, None)
        .with_rotation_barrier(std::sync::Arc::clone(&rotation_barrier));
    std::thread::scope(|scope| {
        let connection = scope.spawn(move || {
            serve_connection_until(
                &mut reader,
                &mut output,
                stores,
                &authenticator(),
                &frame_budget,
                DEFAULT_SESSION_IDLE_TIMEOUT,
                || 1_000,
                || true,
            )
            .unwrap();
            output
        });
        // Let the command reach its park, then install the rotation and
        // signal — exactly what the daemon rotation driver does.
        std::thread::sleep(std::time::Duration::from_millis(50));
        {
            let mut authority = database.lock().unwrap();
            let outcome = crate::engine::encode_rotation_segments(&prepared);
            authority
                .finish_rotation_checkpoint(prepared, outcome)
                .unwrap();
        }
        rotation_barrier.signal_completion();
        let output = connection.join().unwrap();
        let mut responses = Cursor::new(output);
        let Message::Response(_) = read_frame(&mut responses).unwrap() else {
            panic!("connection did not emit a Hello acknowledgement");
        };
        let Message::Response(response) = read_frame(&mut responses).unwrap() else {
            panic!("connection did not answer the parked command");
        };
        assert_eq!(response.status, 0);
        assert_eq!(response.correlation_id, command.correlation_id);
    });
}

#[test]
fn prepared_command_rechecks_deadline_before_publication() {
    let directory = tempfile::tempdir().unwrap();
    let authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    let wal_before = authority.wal_len().unwrap();
    let database = Mutex::new(authority);
    let stores = StorageV2Stores::new(&database, None);
    let session = authenticator().authenticate(&hello()).unwrap();
    let mut command = request(
        "record.put",
        11,
        json!({"namespace": "deadline-test", "key": "k", "value": {"v": 1}}),
    );
    command.command_id = Some("prepared-deadline".to_owned());
    command.deadline_unix_ms = 2_000;
    // Advance wall time after the preparation budget was sampled. No
    // amount of available commit capacity authorizes an expired command.
    let mut fresh_reads = 4;
    let mut now = || {
        if fresh_reads > 0 {
            fresh_reads -= 1;
            1_000
        } else {
            2_000
        }
    };
    let RequestDispatch::Responded(response) = dispatch_one_request(
        &stores,
        &session,
        &command,
        false,
        1_000,
        &mut now,
        &mut || true,
    )
    .unwrap() else {
        panic!("live connection lost");
    };
    assert_eq!(response.error_code.as_deref(), Some("deadline_elapsed"));
    let authority = database.lock().unwrap();
    assert_eq!(authority.wal_len().unwrap(), wal_before);
    assert_eq!(authority.snapshot_pin_metrics().unwrap().active_handles, 0);
}

#[test]
fn parked_rotation_observes_deadline_and_disconnect_without_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    let engine = authority.engine_mut_for_test();
    let store = engine.block_store_shared();
    let registration = store.register_background_packer().unwrap();
    engine
        .commit_transaction(b"covered", &[b"covered payload"])
        .unwrap();
    let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
        crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
        other => panic!("expected rotation, got {other:?}"),
    };
    let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
    // Capture a legacy single-WAL snapshot before attaching the driver:
    // its install still retires window writes and requires this fence.
    engine.attach_rotation_driver();
    engine
        .commit_transaction(b"window", &[b"window payload"])
        .unwrap();
    let _adoption = engine.prepare_pack_publication_for_test();
    assert_eq!(
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    let wal_before = authority.wal_len().unwrap();
    let staged_before = store.pending_staged_bytes().unwrap();
    let database = Mutex::new(authority);
    let barrier = std::sync::Arc::new(crate::rotation_barrier::RotationBarrier::new());
    let stores = StorageV2Stores::new(&database, None).with_rotation_barrier(barrier);
    let session = authenticator().authenticate(&hello()).unwrap();
    let mut command = request(
        "record.put",
        11,
        json!({"namespace": "park-test", "key": "k", "value": {"v": 1}}),
    );
    command.command_id = Some("park-deadline".to_owned());
    command.deadline_unix_ms = 1_200;
    let start = Instant::now();
    let RequestDispatch::Responded(response) = dispatch_one_request(
        &stores,
        &session,
        &command,
        false,
        1_000,
        &mut || 1_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("live connection lost");
    };
    assert_eq!(response.error_code.as_deref(), Some("database_busy"));
    assert!(start.elapsed() >= Duration::from_millis(100));
    assert!(start.elapsed() < Duration::from_secs(3));
    command.deadline_unix_ms = 61_000;
    let mut checks = 0;
    let start = Instant::now();
    assert!(matches!(
        dispatch_one_request(
            &stores,
            &session,
            &command,
            false,
            1_000,
            &mut || 1_000,
            &mut || {
                checks += 1;
                checks < 3
            }
        )
        .unwrap(),
        RequestDispatch::ConnectionClosed
    ));
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(database.lock().unwrap().wal_len().unwrap(), wal_before);
    assert_eq!(store.pending_staged_bytes().unwrap(), staged_before);
    drop(registration);
}

#[test]
fn connection_reassembles_identity_bound_blob_chunks_under_shared_budget() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let payload = serde_json::to_vec(&json!({
        "user_id":11,
        "content":"streamed tool result",
        "media_type":"text/plain",
        "created_at_ms":1_000,
        "expires_at_ms":2_000
    }))
    .unwrap();
    let midpoint = payload.len() / 2;
    let correlation_id = [7; 16];
    let stream_id = [8; 16];
    let command_id = "streamed-tool-put".to_owned();
    let chunk = |index: u32, final_chunk: bool, bytes: &[u8]| {
        Message::BlobChunk(crate::protocol::BlobChunk {
            correlation_id,
            deadline_unix_ms: 10_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: Some(command_id.clone()),
            schema_id: STORAGE_SCHEMA_VERSION,
            payload: bytes.to_vec(),
            stream_id,
            chunk_index: index,
            final_chunk,
            total_payload_bytes: payload.len() as u64,
        })
    };
    let terminator = Request {
        correlation_id,
        deadline_unix_ms: 10_000,
        owner_id: 11,
        tenant_id: Some(7),
        command_id: Some(command_id.clone()),
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: "tool_result_artifact.put".to_owned(),
        payload: Vec::new(),
    };
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &chunk(0, false, &payload[..midpoint])).unwrap();
    write_frame(&mut input, &chunk(1, true, &payload[midpoint..])).unwrap();
    write_frame(&mut input, &Message::Request(terminator)).unwrap();
    let mut output = Vec::new();
    let frame_budget = FrameAdmissionBudget::maximum();
    let metrics = serve_connection(
        &mut Cursor::new(input),
        &mut output,
        &database,
        &authenticator(),
        &frame_budget,
        || 1_000,
    )
    .unwrap();
    assert_eq!(metrics.request_frames, 3);
    assert_eq!(metrics.response_frames, 2);
    let mut responses = Cursor::new(output);
    let _acknowledgement = read_frame(&mut responses).unwrap();
    let Message::Response(response) = read_frame(&mut responses).unwrap() else {
        panic!("streamed request did not emit a response");
    };
    assert_eq!(response.status, 0);
    let response: Value = serde_json::from_slice(&response.payload).unwrap();
    assert_eq!(response["sizeBytes"], "streamed tool result".len());
    assert!(response["artifactRef"]
        .as_str()
        .unwrap()
        .starts_with("tool-result:"));
    let budget_metrics = frame_budget.metrics().unwrap();
    assert_eq!(budget_metrics.in_flight_frames, 0);
    assert_eq!(budget_metrics.in_flight_bytes, 0);
    assert!(budget_metrics.peak_in_flight_frames >= 2);
    assert!(budget_metrics.peak_in_flight_bytes >= payload.len());
}

static MULTIPLEX_EVICT_CLOCK_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn multiplex_evict_clock() -> u64 {
    1_000 + MULTIPLEX_EVICT_CLOCK_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) * 1_000
}

struct ExpiredPendingStreamReader {
    input: Cursor<Vec<u8>>,
    budget: FrameAdmissionBudget,
    idle_lapses: usize,
}

impl std::io::Read for ExpiredPendingStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if (self.input.position() as usize) < self.input.get_ref().len() {
            return self.input.read(buf);
        }
        if self.idle_lapses == 0 {
            self.idle_lapses += 1;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "no bytes yet",
            ));
        }
        let metrics = self.budget.metrics().unwrap();
        assert_eq!(metrics.in_flight_frames, 0);
        assert_eq!(metrics.in_flight_bytes, 0);
        assert_eq!(metrics.owned_payload_bytes, 0);
        Ok(0)
    }
}

#[test]
fn idle_expired_pending_stream_is_evicted_and_releases_its_reservation() {
    let directory = tempfile::tempdir().unwrap();
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(directory.path()).unwrap(),
    ));
    let stores = {
        let stores = StorageV2Stores::new(database.as_ref(), None);
        Arc::new(OwnedStorageV2Stores::new(
            Arc::clone(&database),
            None,
            stores.into_bindings(),
        ))
    };
    let total_payload_bytes = 64_u64;
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(
        &mut input,
        &Message::BlobChunk(crate::protocol::BlobChunk {
            correlation_id: [7; 16],
            deadline_unix_ms: 2_500,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: Some("expired-stream".to_owned()),
            schema_id: STORAGE_SCHEMA_VERSION,
            payload: vec![b'x'; 8],
            stream_id: [8; 16],
            chunk_index: 0,
            final_chunk: false,
            total_payload_bytes,
        }),
    )
    .unwrap();
    let budget = FrameAdmissionBudget::maximum();
    let mut reader = ExpiredPendingStreamReader {
        input: Cursor::new(input),
        budget: budget.clone(),
        idle_lapses: 0,
    };
    let pool = DispatchWorkerPool::new(256 * 1024, Duration::from_secs(5));
    let stopping = Arc::new(AtomicBool::new(false));
    serve_connection_multiplexed(
        &mut reader,
        Vec::new(),
        stores,
        &authenticator(),
        &budget,
        &pool,
        Duration::from_secs(60),
        multiplex_evict_clock,
        &stopping,
        || {},
    )
    .unwrap();
    assert_eq!(reader.idle_lapses, 1);
    let metrics = budget.metrics().unwrap();
    assert!(metrics.peak_in_flight_bytes >= total_payload_bytes as usize);
    assert!(metrics.peak_in_flight_frames >= 1);
    assert_eq!(metrics.in_flight_frames, 0);
    assert_eq!(metrics.in_flight_bytes, 0);
    assert_eq!(metrics.owned_payload_bytes, 0);
}

#[test]
fn streamed_transport_defers_operation_and_command_admission_to_semantics() {
    for (operation, command_id) in [
        ("swarm.agent.save", Some("save")),
        ("turn.projection.update", Some("turn")),
        ("raw_archive.put", Some("archive")),
        ("record.get", None),
    ] {
        let session = authenticator().authenticate(&hello()).unwrap();
        let budget = FrameAdmissionBudget::maximum();
        let mut pending = None;
        PendingStreamedRequest::append(
            &mut pending,
            crate::protocol::BlobChunk {
                correlation_id: [7; 16],
                deadline_unix_ms: 10_000,
                owner_id: 11,
                tenant_id: Some(7),
                command_id: command_id.map(str::to_owned),
                schema_id: STORAGE_SCHEMA_VERSION,
                payload: b"{}".to_vec(),
                stream_id: [8; 16],
                chunk_index: 0,
                final_chunk: true,
                total_payload_bytes: 2,
            },
            &session,
            &budget,
            1_000,
        )
        .unwrap();
        let (request, reservations) = pending
            .unwrap()
            .consume(Request {
                correlation_id: [7; 16],
                deadline_unix_ms: 10_000,
                owner_id: 11,
                tenant_id: Some(7),
                command_id: command_id.map(str::to_owned),
                schema_id: STORAGE_SCHEMA_VERSION,
                operation: operation.to_owned(),
                payload: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            session
                .admit_streamed(&request, 1_000)
                .unwrap()
                .operation
                .name,
            operation
        );
        if command_id.is_some() {
            let missing_id = Request {
                command_id: None,
                ..request
            };
            assert_eq!(
                session
                    .admit_streamed(&missing_id, 1_000)
                    .unwrap_err()
                    .error_code
                    .as_deref(),
                Some("command_id_required")
            );
        }
        drop(reservations);
        assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
    }
}

#[test]
fn streamed_request_rejects_gaps_and_reserves_declared_total_once() {
    let session = authenticator().authenticate(&hello()).unwrap();
    let budget = FrameAdmissionBudget::maximum();
    let make_chunk = |chunk_index, final_chunk, total_payload_bytes| crate::protocol::BlobChunk {
        correlation_id: [7; 16],
        deadline_unix_ms: 10_000,
        owner_id: 11,
        tenant_id: Some(7),
        command_id: Some("stream-budget".to_owned()),
        schema_id: STORAGE_SCHEMA_VERSION,
        payload: vec![1],
        stream_id: [8; 16],
        chunk_index,
        final_chunk,
        total_payload_bytes,
    };

    let mut pending = None;
    assert_eq!(
        PendingStreamedRequest::append(
            &mut pending,
            make_chunk(1, false, 2),
            &session,
            &budget,
            1_000,
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::InvalidInput
    );
    PendingStreamedRequest::append(
        &mut pending,
        make_chunk(0, false, 2),
        &session,
        &budget,
        1_000,
    )
    .unwrap();
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 1);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 2);
    assert_eq!(
        PendingStreamedRequest::append(
            &mut pending,
            make_chunk(1, true, 3),
            &session,
            &budget,
            1_000,
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::InvalidInput
    );
    PendingStreamedRequest::append(
        &mut pending,
        make_chunk(1, true, 2),
        &session,
        &budget,
        1_000,
    )
    .unwrap();
    drop(pending);
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 0);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
}

#[test]
fn streamed_request_demand_beyond_former_byte_and_chunk_quotas_completes_and_releases() {
    let session = authenticator().authenticate(&hello()).unwrap();
    let budget = FrameAdmissionBudget::maximum();
    let mut pending = None;
    for ordinal in 0..70 {
        PendingStreamedRequest::append(
            &mut pending,
            crate::protocol::BlobChunk {
                correlation_id: [7; 16],
                deadline_unix_ms: 10_000,
                owner_id: 11,
                tenant_id: Some(7),
                command_id: Some("request-demand".to_owned()),
                schema_id: STORAGE_SCHEMA_VERSION,
                payload: vec![9; 1024 * 1024],
                stream_id: [8; 16],
                chunk_index: ordinal,
                final_chunk: ordinal == 69,
                total_payload_bytes: 70 * 1024 * 1024,
            },
            &session,
            &budget,
            1_000,
        )
        .unwrap();
    }
    let (request, reservations) = pending
        .take()
        .unwrap()
        .consume(Request {
            correlation_id: [7; 16],
            deadline_unix_ms: 10_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: Some("request-demand".to_owned()),
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: "record.get".to_owned(),
            payload: Vec::new(),
        })
        .unwrap();
    assert_eq!(request.payload.len(), 70 * 1024 * 1024);
    assert!(request.payload.iter().all(|byte| *byte == 9));
    assert_eq!(
        budget.metrics().unwrap().owned_payload_bytes,
        70 * 1024 * 1024
    );
    drop(request);
    drop(reservations);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
}

#[test]
fn maximum_streamed_request_has_owned_accounting_without_raw_buffer_quota() {
    let session = authenticator().authenticate(&hello()).unwrap();
    let chunk = || crate::protocol::BlobChunk {
        correlation_id: [7; 16],
        deadline_unix_ms: 10_000,
        owner_id: 11,
        tenant_id: Some(7),
        command_id: Some("maximum-stream-budget".to_owned()),
        schema_id: STORAGE_SCHEMA_VERSION,
        payload: vec![1],
        stream_id: [8; 16],
        chunk_index: 0,
        final_chunk: false,
        total_payload_bytes: (70 * 1024 * 1024) as u64,
    };

    let constrained = FrameAdmissionBudget::new(MAX_FRAME_BODY_BYTES).unwrap();
    let mut requested = None;
    PendingStreamedRequest::append(&mut requested, chunk(), &session, &constrained, 1_000).unwrap();
    assert_eq!(
        constrained.metrics().unwrap().owned_payload_bytes,
        (70 * 1024 * 1024)
    );
    assert_eq!(constrained.metrics().unwrap().memory_buffer_bytes, 0);
    drop(requested);
    assert_eq!(constrained.metrics().unwrap().in_flight_bytes, 0);

    let sufficient = FrameAdmissionBudget::maximum();
    let mut accepted = None;
    PendingStreamedRequest::append(&mut accepted, chunk(), &session, &sufficient, 1_000).unwrap();
    let accepted_state = accepted.as_ref().unwrap();
    assert_eq!(accepted_state.payload.capacity(), (70 * 1024 * 1024));
    assert_eq!(accepted_state.payload.len(), 1);
    let metrics = sufficient.metrics().unwrap();
    assert_eq!(metrics.in_flight_frames, 1);
    assert_eq!(metrics.in_flight_bytes, (70 * 1024 * 1024));
    drop(accepted);
    let released = sufficient.metrics().unwrap();
    assert_eq!(released.in_flight_frames, 0);
    assert_eq!(released.in_flight_bytes, 0);
    assert_eq!(released.peak_in_flight_frames, 1);
    assert_eq!(released.peak_in_flight_bytes, (70 * 1024 * 1024));
}

#[test]
fn large_success_response_streams_ordered_chunks_then_empty_terminator() {
    let payload = vec![7; STREAMED_RESPONSE_CHUNK_BYTES * 2 + 7];
    let response = Response {
        correlation_id: [12; 16],
        schema_id: STORAGE_SCHEMA_VERSION,
        payload: payload.clone(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    };
    let budget = FrameAdmissionBudget::maximum();
    let mut encoded = Vec::new();
    assert_eq!(
        write_response_frames(&mut encoded, response, &budget).unwrap(),
        4
    );

    let mut reader = Cursor::new(encoded);
    let mut reassembled = Vec::new();
    for expected_index in 0..3 {
        let Message::ResponseChunk(chunk) = read_frame(&mut reader).unwrap() else {
            panic!("large response did not emit an ordered response chunk");
        };
        assert_eq!(chunk.correlation_id, [12; 16]);
        assert_eq!(chunk.schema_id, STORAGE_SCHEMA_VERSION);
        assert_eq!(chunk.stream_id, [12; 16]);
        assert_eq!(chunk.chunk_index, expected_index);
        assert_eq!(chunk.final_chunk, expected_index == 2);
        reassembled.extend_from_slice(&chunk.payload);
    }
    let Message::Response(terminator) = read_frame(&mut reader).unwrap() else {
        panic!("large response did not emit its success terminator");
    };
    assert_eq!(terminator.correlation_id, [12; 16]);
    assert_eq!(terminator.status, 0);
    assert!(terminator.payload.is_empty());
    assert_eq!(reassembled, payload);
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 0);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
}

#[test]
fn response_demand_beyond_former_byte_and_chunk_quotas_reassembles_exactly() {
    let expected = vec![9; 70 * 1024 * 1024 + 7];
    let response = Response {
        correlation_id: [13; 16],
        schema_id: STORAGE_SCHEMA_VERSION,
        payload: expected.clone(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    };
    let budget = FrameAdmissionBudget::maximum();
    let mut encoded = Vec::new();
    assert_eq!(
        write_response_frames(&mut encoded, response, &budget).unwrap(),
        72
    );
    let mut reader = Cursor::new(encoded);
    let mut restored = Vec::new();
    for ordinal in 0..71 {
        let Message::ResponseChunk(chunk) = read_frame(&mut reader).unwrap() else {
            panic!("missing response chunk");
        };
        assert_eq!(chunk.chunk_index, ordinal);
        assert_eq!(chunk.final_chunk, ordinal == 70);
        restored.extend_from_slice(&chunk.payload);
    }
    let Message::Response(end) = read_frame(&mut reader).unwrap() else {
        panic!("missing terminator");
    };
    assert_eq!(end.status, 0);
    assert_eq!(end.correlation_id, [13; 16]);
    assert!(end.payload.is_empty());
    assert_eq!(blake3::hash(&restored), blake3::hash(&expected));
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
}

#[test]
fn connection_streams_large_artifact_get_without_expanding_frame_limit() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let content = "z".repeat(STREAMED_RESPONSE_CHUNK_BYTES + 17);
    let mut create = request(
        "artifact.create",
        11,
        json!({
            "artifact_id":"large-artifact",
            "conv_id":"large-conversation",
            "source":"write_file",
            "source_ref":{"path":"large.md"},
            "format":"markdown",
            "title":"large.md",
            "content":content,
            "meta":{},
            "created_at":1_000
        }),
    );
    create.command_id = Some("create-large-artifact".to_owned());
    let get = request(
        "artifact.get",
        11,
        json!({"artifact_id":"large-artifact","include_content":true}),
    );
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(create)).unwrap();
    write_frame(&mut input, &Message::Request(get)).unwrap();
    let mut output = Vec::new();
    let budget = FrameAdmissionBudget::maximum();
    let metrics = serve_connection(
        &mut Cursor::new(input),
        &mut output,
        &database,
        &authenticator(),
        &budget,
        || 1_000,
    )
    .unwrap();
    assert_eq!(metrics.request_frames, 2);
    assert_eq!(metrics.response_frames, 5);

    let mut reader = Cursor::new(output);
    let _acknowledgement = read_frame(&mut reader).unwrap();
    let Message::Response(created) = read_frame(&mut reader).unwrap() else {
        panic!("artifact create response was not singular");
    };
    assert_eq!(created.status, 0);
    let mut reassembled = Vec::new();
    for expected_index in 0..2 {
        let Message::ResponseChunk(chunk) = read_frame(&mut reader).unwrap() else {
            panic!("artifact get response was not streamed");
        };
        assert_eq!(chunk.chunk_index, expected_index);
        assert_eq!(chunk.final_chunk, expected_index == 1);
        reassembled.extend_from_slice(&chunk.payload);
    }
    let Message::Response(terminator) = read_frame(&mut reader).unwrap() else {
        panic!("artifact get stream lacked its terminator");
    };
    assert_eq!(terminator.status, 0);
    assert!(terminator.payload.is_empty());
    let document: Value = serde_json::from_slice(&reassembled).unwrap();
    assert_eq!(document["content"].as_str().unwrap(), content);
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 0);
}

#[test]
fn conversation_search_uses_projection_without_acquiring_authority() {
    let authority_directory = tempfile::tempdir().unwrap();
    let projection_directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(authority_directory.path()).unwrap());
    let mut projection =
        TurnSearchProjection::initialize(projection_directory.path(), 128 * 1024 * 1024).unwrap();
    projection
        .replace_conversation(
            7,
            11,
            "conversation-1",
            5_000,
            "",
            &[TurnSearchDocument {
                turn_id: "turn-1".to_owned(),
                ordinal: 1,
                search_text: "independent projection lane".to_owned(),
                chunk_index: 0,
                role: "user".into(),
                match_field: "content".into(),
            }],
        )
        .unwrap();
    let projection = Mutex::new(projection);
    let authority_guard = database.lock().unwrap();
    let search = request(
        "conversation.search",
        11,
        json!({"user_id": 11, "query": "projection", "limit": 50}),
    );
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(search)).unwrap();
    let mut output = Vec::new();

    let metrics = serve_connection_until(
        &mut Cursor::new(input),
        &mut output,
        StorageV2Stores::new(&database, Some(&projection)),
        &authenticator(),
        &FrameAdmissionBudget::maximum(),
        DEFAULT_SESSION_IDLE_TIMEOUT,
        || 1_000,
        || true,
    )
    .unwrap();
    drop(authority_guard);

    assert_eq!(metrics.request_frames, 1);
    let mut responses = Cursor::new(output);
    read_frame(&mut responses).unwrap();
    let Message::Response(response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not emit a search response");
    };
    assert_eq!(response.status, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.payload).unwrap(),
        json!([{"id": "conversation-1", "snippet": "…independent projection lane…",
            "role": "user", "match_field": "content", "turn_id": "turn-1", "ordinal": 1}])
    );
}

#[test]
fn connection_rejects_expired_request_without_waiting_for_authority() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let authority_guard = database.lock().unwrap();
    let mut expired = request("desktop.egress_agent.get", 11, json!({"owner_user_id": 11}));
    expired.deadline_unix_ms = 999;
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(expired.clone())).unwrap();
    let mut output = Vec::new();

    let metrics = serve_connection(
        &mut Cursor::new(input),
        &mut output,
        &database,
        &authenticator(),
        &FrameAdmissionBudget::maximum(),
        || 1_000,
    )
    .unwrap();
    drop(authority_guard);

    assert_eq!(metrics.request_frames, 1);
    let mut responses = Cursor::new(output);
    read_frame(&mut responses).unwrap();
    let Message::Response(response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not emit a deadline response");
    };
    assert_eq!(response.correlation_id, expired.correlation_id);
    assert_eq!(response.status, STATUS_DEADLINE_ELAPSED);
    assert_eq!(response.error_code.as_deref(), Some("deadline_elapsed"));
}

#[test]
fn connection_authority_acquisition_is_bounded_by_request_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let authority_guard = database.lock().unwrap();
    let mut bounded = request("desktop.egress_agent.get", 11, json!({"owner_user_id": 11}));
    bounded.deadline_unix_ms = 1_002;
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(bounded.clone())).unwrap();
    let mut output = Vec::new();

    let started_at = Instant::now();
    let metrics = serve_connection(
        &mut Cursor::new(input),
        &mut output,
        &database,
        &authenticator(),
        &FrameAdmissionBudget::maximum(),
        || 1_000,
    )
    .unwrap();
    let elapsed = started_at.elapsed();
    drop(authority_guard);

    assert_eq!(metrics.request_frames, 1);
    assert!(elapsed < Duration::from_secs(1));
    let mut responses = Cursor::new(output);
    read_frame(&mut responses).unwrap();
    let Message::Response(response) = read_frame(&mut responses).unwrap() else {
        panic!("connection did not emit an acquisition deadline response");
    };
    assert_eq!(response.correlation_id, bounded.correlation_id);
    assert_eq!(response.status, STATUS_DEADLINE_ELAPSED);
    assert_eq!(response.error_code.as_deref(), Some("deadline_elapsed"));
}

#[test]
fn authority_acquisition_releases_connection_worker_during_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let authority_guard = database.lock().unwrap();
    let mut connection_alive = || false;

    let admission = crate::authority_admission::AuthorityAdmission::default();
    let outcome =
        acquire_authority_until(&database, 60_000, &mut connection_alive, &admission).unwrap();
    drop(authority_guard);

    assert!(matches!(outcome, AuthorityAcquisition::ConnectionClosed));
}

#[test]
fn authority_acquisition_wakes_via_condvar_on_background_release() {
    let directory = tempfile::tempdir().unwrap();
    let authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    let admission = authority.authority_admission();
    let database = Arc::new(Mutex::new(authority));

    // Background holder acquires the mutex through the notifying guard.
    let bg_guard = crate::authority_admission::lock_authority_notifying(&database).unwrap();
    let wait_db = Arc::clone(&database);
    let wait_admission = Arc::clone(&admission);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        entered_tx.send(()).unwrap();
        let started = Instant::now();
        let acquired =
            acquire_authority_until(&wait_db, 5_000, &mut || true, &wait_admission).unwrap();
        let waited = started.elapsed();
        assert!(matches!(acquired, AuthorityAcquisition::Acquired(_)));
        done_tx.send(waited).unwrap();
    });

    entered_rx.recv().unwrap();
    // Give the waiter a brief window to park on Condvar::wait_timeout.
    thread::sleep(Duration::from_millis(5));
    let release_at = Instant::now();
    drop(bg_guard);

    let waited = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let wake_latency = release_at.elapsed();
    waiter.join().unwrap();
    // Condvar wakes immediately on drop instead of waiting for a 25 ms
    // fallback slice or polling every 1 ms.
    assert!(
        wake_latency < Duration::from_millis(20),
        "expected prompt Condvar wakeup after release, took {wake_latency:?} (total {waited:?})"
    );
}

#[test]
fn uncontended_foreground_acquisition_and_replica_build_record_no_wait_pressure() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let admission = crate::authority_admission::AuthorityAdmission::default();
    for _ in 0..1000 {
        let acquired =
            acquire_authority_until(&database, 60_000, &mut || true, &admission).unwrap();
        assert!(matches!(acquired, AuthorityAcquisition::Acquired(_)));
    }
    assert_eq!(
        admission.foreground_wait_nanos(),
        0,
        "1000 uncontended authority acquisitions must record no foreground wait"
    );
    let ReplicaBuildOutcome::Built(replica) = build_replica_until(
        &database,
        60_000,
        &mut || true,
        &admission,
        ReplicaPurpose::Query,
        None,
    )
    .unwrap() else {
        panic!("uncontended replica build must succeed")
    };
    drop(replica);
    assert_eq!(
        admission.foreground_wait_nanos(),
        0,
        "replica construction without contention must record no foreground wait"
    );
}

#[test]
fn blocked_foreground_authority_acquisition_records_contended_wait() {
    let directory = tempfile::tempdir().unwrap();
    let authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    let admission = authority.authority_admission();
    let database = Arc::new(Mutex::new(authority));
    let held = database.lock().unwrap();
    let wait_db = Arc::clone(&database);
    let wait_admission = Arc::clone(&admission);
    let waiter = thread::spawn(move || {
        let acquired =
            acquire_authority_until(&wait_db, 5_000, &mut || true, &wait_admission).unwrap();
        assert!(matches!(acquired, AuthorityAcquisition::Acquired(_)));
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !admission.has_waiters() {
        assert!(
            Instant::now() < deadline,
            "foreground acquisition never blocked on the authority mutex"
        );
        thread::yield_now();
    }
    drop(held);
    waiter.join().unwrap();
    assert!(
        admission.foreground_wait_nanos() > 0,
        "blocking on a held authority mutex must record contended foreground wait"
    );
}

#[test]
fn connection_rejects_wrong_token_without_ack_or_storage_io() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(std::path::Path::new("/data")).unwrap();
    vfs.sync_directory(std::path::Path::new("/")).unwrap();
    let database = Mutex::new(
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap(),
    );
    let mut invalid_hello = hello();
    invalid_hello.auth_token = [8; crate::protocol::AUTH_TOKEN_BYTES];
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(invalid_hello)).unwrap();
    let mut output = Vec::new();
    vfs.arm_fault(None).unwrap();
    assert_eq!(
        serve_connection(
            &mut Cursor::new(input),
            &mut output,
            &database,
            &authenticator(),
            &FrameAdmissionBudget::maximum(),
            || 1_000,
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(output.is_empty());
    assert!(vfs.trace().unwrap().is_empty());
}

#[test]
fn connection_distinguishes_clean_eof_from_a_truncated_next_frame() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    input.extend_from_slice(&[0, 0, 1]);
    assert_eq!(
        serve_connection(
            &mut Cursor::new(input),
            &mut Vec::new(),
            &database,
            &authenticator(),
            &FrameAdmissionBudget::maximum(),
            || 1_000,
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn small_frame_reservations_exceed_retired_count_quota_and_release_all_bytes() {
    let budget = FrameAdmissionBudget::new(MAX_FRAME_BODY_BYTES).unwrap();
    let guards: Vec<_> = (0..1024).map(|_| budget.admit(64).unwrap()).collect();
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 1024);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 65536);
    drop(guards);
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 0);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
}

#[test]
fn resource_exhaustion_retry_flag_follows_its_contract_reason() {
    // A deterministic per-request bound (domain_resource_bound) arrives
    // non-retryable and names itself: replaying the identical request
    // re-reads the same bytes to be refused again. Transient shedding stays
    // retryable and names its fixed construction-site reason so diagnostics
    // distinguish it without logging payloads.
    let request = request(
        "conversation.get",
        11,
        json!({"conv_id": "c", "user_id": 11}),
    );
    for (execution, retryable, message) in [
        (
            crate::semantic_executor::map_storage_error(crate::resource_exhaustion::domain_bound(
                "turn list exceeds 10000 rows",
            )),
            false,
            "turn list exceeds 10000 rows",
        ),
        (
            crate::semantic_executor::map_storage_error(
                crate::resource_exhaustion::capacity_quota("swarm session capacity reached"),
            ),
            true,
            "swarm session capacity reached",
        ),
    ] {
        let response = error_response(
            &request,
            STORAGE_SCHEMA_VERSION,
            SessionDispatchError::Execution(execution),
        );
        assert_eq!(response.status, STATUS_RESOURCE_EXHAUSTED);
        assert_eq!(
            response.error_code.as_deref(),
            Some("database_resource_exhausted")
        );
        assert_eq!(response.error_message.as_deref(), Some(message));
        assert_eq!(response.retryable, retryable);
    }
}

#[test]
fn a_full_volume_answers_a_retryable_unavailable_naming_storage_full() {
    // The code stays the transient database_unavailable every caller
    // already retries; only the message names the cause, also when the
    // refusal arrives through a latched barrier that kept its kind.
    let request = request(
        "conversation.get",
        11,
        json!({"conv_id": "c", "user_id": 11}),
    );
    for (error, message) in [
        (
            io::Error::new(io::ErrorKind::StorageFull, "No space left on device"),
            "storage_full",
        ),
        (
            io::Error::new(io::ErrorKind::QuotaExceeded, "Disk quota exceeded"),
            "storage_full",
        ),
        (
            crate::engine::reopen_required(
                io::ErrorKind::QuotaExceeded,
                "tofu-db WAL background barrier failed; close and reopen the engine".to_owned(),
            ),
            "storage_full",
        ),
        (
            crate::engine::reopen_required(
                io::ErrorKind::Other,
                "tofu-db authority outcome is uncertain; close and reopen the engine".to_owned(),
            ),
            "database_unavailable",
        ),
    ] {
        let response = error_response(
            &request,
            STORAGE_SCHEMA_VERSION,
            SessionDispatchError::Execution(crate::semantic_executor::map_storage_error(error)),
        );
        assert_eq!(response.status, STATUS_UNAVAILABLE);
        assert_eq!(response.error_code.as_deref(), Some("database_unavailable"));
        assert_eq!(response.error_message.as_deref(), Some(message));
        assert!(response.retryable);
    }
}

#[test]
fn an_unclassified_engine_error_answers_a_non_retryable_internal_error_naming_its_cause() {
    let request = request(
        "conversation.get",
        11,
        json!({"conv_id": "c", "user_id": 11}),
    );
    let response = error_response(
        &request,
        STORAGE_SCHEMA_VERSION,
        SessionDispatchError::Execution(crate::semantic_executor::map_storage_error(
            io::Error::other("entity overlay lock is poisoned"),
        )),
    );
    assert_eq!(response.status, STATUS_INTERNAL);
    assert_eq!(response.error_code.as_deref(), Some("database_internal"));
    assert_eq!(
        response.error_message.as_deref(),
        Some("entity overlay lock is poisoned")
    );
    assert!(!response.retryable);
}

#[test]
fn sub_frame_and_zero_memory_hints_select_file_buffers_without_refusal() {
    for hint in [0, 1, 1024, MAX_FRAME_BODY_BYTES - 1] {
        let budget = FrameAdmissionBudget::new(hint).unwrap();
        let plan = budget.plan_frame(MAX_FRAME_BODY_BYTES).unwrap();
        assert!(plan.spilled);
        assert_eq!(budget.metrics().unwrap().memory_buffer_bytes, 0);
        assert_eq!(
            budget.metrics().unwrap().file_buffer_bytes,
            MAX_FRAME_BODY_BYTES
        );
        drop(plan);
        assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
    }
}

#[test]
fn zero_memory_hint_round_trips_real_frames_through_anonymous_files() {
    let budget = FrameAdmissionBudget::new(0).unwrap();
    let message = Message::Response(Response {
        correlation_id: [9; 16],
        schema_id: STORAGE_SCHEMA_VERSION,
        payload: vec![7; 4096],
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    });
    let mut encoded = Vec::new();
    write_frame_with_buffer_plan(&mut encoded, &message, |bytes| {
        let plan = budget.plan_frame(bytes)?;
        assert!(plan.spilled);
        Ok(plan)
    })
    .unwrap();
    let restored =
        crate::protocol::read_frame_or_eof_with_buffer_plan(&mut Cursor::new(encoded), |bytes| {
            let plan = budget.plan_frame(bytes)?;
            assert!(plan.spilled);
            Ok(plan)
        })
        .unwrap();
    assert_eq!(restored.unwrap(), message);
    let metrics = budget.metrics().unwrap();
    assert_eq!(metrics.in_flight_frames, 0);
    assert_eq!(metrics.in_flight_bytes, 0);
    assert_eq!(metrics.memory_buffer_bytes, 0);
    assert_eq!(metrics.file_buffer_bytes, 0);
    assert!(metrics.peak_in_flight_bytes > 4096);
}

#[test]
fn aggregate_frame_threshold_spills_without_refusal_and_releases_each_owner() {
    let budget = FrameAdmissionBudget::new(MAX_FRAME_BODY_BYTES).unwrap();
    let memory = budget.plan_frame(MAX_FRAME_BODY_BYTES).unwrap();
    let file = budget.plan_frame(1).unwrap();
    assert!(!memory.spilled && file.spilled);
    let metrics = budget.metrics().unwrap();
    assert_eq!(metrics.memory_buffer_bytes, MAX_FRAME_BODY_BYTES);
    assert_eq!(metrics.file_buffer_bytes, 1);
    assert_eq!(metrics.in_flight_bytes, MAX_FRAME_BODY_BYTES + 1);
    drop(memory);
    drop(file);
    assert_eq!(budget.metrics().unwrap().in_flight_frames, 0);
    assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
}

/// A query admitted against a replica executes with NO authority
/// mutex held: build the replica first (brief hold), then lock the
/// authority and prove the dispatch still answers.
#[test]
fn query_dispatch_executes_outside_the_authority_mutex() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());

    // Seed one conversation through the writer lane.
    let mut create = request(
        "conversation.create",
        11,
        json!({"conv_id":"replica-lane-conv","user_id":11,"title":"replica lane"}),
    );
    create.command_id = Some("replica-lane-create-1".to_owned());
    let count = request("conversation.count", 11, json!({"user_id": 11}));
    let mut input = Vec::new();
    write_frame(&mut input, &Message::Hello(hello())).unwrap();
    write_frame(&mut input, &Message::Request(create)).unwrap();
    write_frame(&mut input, &Message::Request(count)).unwrap();
    let mut output = Vec::new();
    serve_connection(
        &mut Cursor::new(input),
        &mut output,
        &database,
        &authenticator(),
        &FrameAdmissionBudget::maximum(),
        || 1_000,
    )
    .unwrap();
    let mut reader = Cursor::new(output);
    let _ack = read_frame(&mut reader).unwrap();
    let Message::Response(created) = read_frame(&mut reader).unwrap() else {
        panic!("create response missing");
    };
    assert_eq!(created.status, 0);
    let Message::Response(counted) = read_frame(&mut reader).unwrap() else {
        panic!("count response missing");
    };
    assert_eq!(
        counted.status,
        0,
        "count failed: {}",
        String::from_utf8_lossy(&counted.payload)
    );
    let count_payload: serde_json::Value = serde_json::from_slice(&counted.payload).unwrap();
    assert_eq!(count_payload["count"], 1);

    // Now the decisive property: a replica built under a brief hold
    // executes its whole query while the authority stays locked.
    let session = authenticator().authenticate(&hello()).unwrap();
    let mut replica = {
        let authority = database.lock().unwrap();
        authority.build_read_replica().unwrap()
    };
    let authority_guard = database.lock().unwrap();
    let count = request("conversation.count", 11, json!({"user_id": 11}));
    let admitted = admit_request(&count, session.negotiated(), scope(), 1_000).unwrap();
    let response = session.dispatch_admitted(
        &mut replica,
        admitted,
        1_000,
        AuthorityGarbageCollectionBudget::conservative(),
    );
    assert_eq!(response.status, 0);
    let payload: serde_json::Value = serde_json::from_slice(&response.payload).unwrap();
    assert_eq!(payload["count"], 1);
    drop(authority_guard);
}

#[test]
fn reader_capture_crosses_retired_count_quota_and_preserves_close_and_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let admission = crate::authority_admission::AuthorityAdmission::default();
    let replicas: Vec<_> = (0..512)
        .map(|_| database.lock().unwrap().build_read_replica().unwrap())
        .collect();
    assert!(matches!(
        build_read_replica_until(&database, 0, &mut || true, &admission).unwrap(),
        ReadReplicaAcquisition::DeadlineElapsed
    ));
    assert!(matches!(
        build_read_replica_until(&database, 1000, &mut || false, &admission).unwrap(),
        ReadReplicaAcquisition::ConnectionClosed
    ));
    let ReadReplicaAcquisition::Built(replica) =
        build_read_replica_until(&database, 1000, &mut || true, &admission).unwrap()
    else {
        panic!("reader was refused while old readers remained live");
    };
    database.lock().unwrap().begin(7, 11).unwrap();
    drop(replica);
    drop(replicas);
}

#[test]
fn preparation_capture_crosses_retired_count_quota_without_waiting_for_release() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let admission = crate::authority_admission::AuthorityAdmission::default();
    let replicas: Vec<_> = (0..512)
        .map(|_| database.lock().unwrap().build_read_replica().unwrap())
        .collect();
    {
        let mut authority = database.lock().unwrap();
        let mut transaction = authority.begin(7, 11).unwrap();
        authority
            .entity_put(
                &mut transaction,
                crate::entity::EntityKey::new(7, 11, "preparation", b"progress").unwrap(),
                b"committed".to_vec(),
            )
            .unwrap();
        authority.commit(transaction).unwrap();
    }
    let ReplicaBuildOutcome::Built(replica) = build_replica_until(
        &database,
        1000,
        &mut || true,
        &admission,
        ReplicaPurpose::Preparation,
        None,
    )
    .unwrap() else {
        panic!("preparation refused")
    };
    assert!(replica.is_preparing_transaction());
    let mut transaction = replica.begin(7, 11).unwrap();
    assert_eq!(
        replica
            .entity_get(
                &mut transaction,
                &crate::entity::EntityKey::new(7, 11, "preparation", b"progress").unwrap()
            )
            .unwrap(),
        Some(b"committed".to_vec())
    );
    drop(transaction);
    drop(replica);
    drop(replicas);
}
fn queued_permit(
    gate: &Arc<crate::authority_admission::AuthorityAdmission>,
) -> crate::authority_admission::OwnedPermit {
    let ticket = gate.enqueue(std::task::Waker::noop().clone()).unwrap();
    let crate::authority_admission::AdmissionPoll::Entered(permit) = ticket.try_enter().unwrap()
    else {
        panic!("test queue must be empty")
    };
    permit
}

#[test]
fn queued_parallel_completion_reuses_position_and_cancels_without_publication() {
    for outcome in ["commit", "deadline", "disconnect"] {
        let directory = tempfile::tempdir().unwrap();
        let authority = AuthorityDatabase::initialize(directory.path()).unwrap();
        let wal_before = authority.wal_len().unwrap();
        let database = Mutex::new(authority);
        let stores = StorageV2Stores::new(&database, None);
        let session = authenticator().authenticate(&hello()).unwrap();
        let mut command = request(
            "record.put",
            11,
            json!({"namespace":"queued-test", "key":"k", "value":{"v":1}}),
        );
        command.command_id = Some("queued-completion".to_owned());
        command.deadline_unix_ms = 2_000;
        let admitted = session.admit(&command, 1_000).unwrap();
        let ParallelPreparationOutcome::Prepared(prepared) =
            prepare_parallel_command(&stores, &session, admitted, &mut || 1_000, &mut || true)
                .unwrap()
        else {
            panic!("record.put must prepare")
        };
        let permit = queued_permit(&stores.authority_admission);
        assert_eq!(stores.authority_admission.waiting_count(), 1);
        let response = finish_parallel_command_with_permit(
            &stores,
            &session,
            admitted,
            prepared,
            Some(permit),
            &mut || if outcome == "deadline" { 2_000 } else { 1_000 },
            &mut || outcome != "disconnect",
        )
        .unwrap()
        .unwrap();
        match response {
            RequestDispatch::Responded(response) if outcome == "commit" => {
                assert_eq!(response.status, 0)
            }
            RequestDispatch::Responded(response) if outcome == "deadline" => {
                assert_eq!(response.error_code.as_deref(), Some("deadline_elapsed"))
            }
            RequestDispatch::ConnectionClosed if outcome == "disconnect" => {}
            _ => panic!("unexpected queued completion outcome"),
        }
        assert_eq!(stores.authority_admission.waiting_count(), 0);
        let authority = database.lock().unwrap();
        if outcome == "commit" {
            assert!(authority.wal_len().unwrap() > wal_before);
        } else {
            assert_eq!(authority.wal_len().unwrap(), wal_before);
        }
        assert_eq!(authority.snapshot_pin_metrics().unwrap().active_handles, 0);
    }
}

#[test]
fn queued_permit_from_another_gate_is_denied_and_released() {
    let directory = tempfile::tempdir().unwrap();
    let database = Mutex::new(AuthorityDatabase::initialize(directory.path()).unwrap());
    let expected = Arc::new(crate::authority_admission::AuthorityAdmission::default());
    let other = Arc::new(crate::authority_admission::AuthorityAdmission::default());
    let permit = queued_permit(&other);
    let Err(error) = acquire_authority_owned_until(&database, 100, &mut || true, &expected, permit)
    else {
        panic!("another admission gate must be refused")
    };
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(other.waiting_count(), 0);
    assert_eq!(expected.waiting_count(), 0);
}

#[test]
fn queued_guard_unlocks_authority_before_notifying_next_claimant() {
    struct ObserveUnlock {
        database: std::sync::Weak<Mutex<AuthorityDatabase>>,
        observed: std::sync::atomic::AtomicBool,
    }
    impl std::task::Wake for ObserveUnlock {
        fn wake(self: Arc<Self>) {
            let database = self.database.upgrade().unwrap();
            self.observed.store(
                database.try_lock().is_ok(),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(directory.path()).unwrap(),
    ));
    let gate = Arc::new(crate::authority_admission::AuthorityAdmission::default());
    let permit = queued_permit(&gate);
    let AuthorityAcquisition::Acquired(guard) =
        acquire_authority_owned_until(&database, 100, &mut || true, &gate, permit).unwrap()
    else {
        panic!("owned head must enter without waiting on itself")
    };
    let observer = Arc::new(ObserveUnlock {
        database: Arc::downgrade(&database),
        observed: std::sync::atomic::AtomicBool::new(false),
    });
    let next = gate
        .enqueue(std::task::Waker::from(Arc::clone(&observer)))
        .unwrap();
    drop(guard);
    assert!(observer.observed.load(std::sync::atomic::Ordering::Relaxed));
    let crate::authority_admission::AdmissionPoll::Entered(next) = next.try_enter().unwrap() else {
        panic!("successor was stranded")
    };
    drop(next);
    assert_eq!(gate.waiting_count(), 0);
}

#[test]
fn owned_command_phases_cross_workers_and_cancel_without_wal_or_pin_leaks() {
    for commit in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let authority = AuthorityDatabase::initialize(directory.path()).unwrap();
        let wal_before = authority.wal_len().unwrap();
        let database = Mutex::new(authority);
        let stores = StorageV2Stores::new(&database, None);
        let session = authenticator().authenticate(&hello()).unwrap();
        let mut command = request(
            "record.put",
            11,
            json!({"namespace":"owned-phase","key":"k","value":{"v":1}}),
        );
        command.command_id = Some("owned-phase-command".to_owned());
        let owned =
            crate::semantic::admit_owned_request(command, session.negotiated, scope(), 1_000)
                .unwrap();
        let OwnedCommandOutcome::Ready(compiled) =
            CompiledOwnedCommand::compile(owned, &session, 1_000)
        else {
            panic!("record.put must compile")
        };
        let permit = queued_permit(&stores.authority_admission);
        let prepared = std::thread::scope(|threads| {
            threads
                .spawn(|| compiled.prepare(&stores, &session, permit, &mut || 1_000, &mut || true))
                .join()
                .unwrap()
                .unwrap()
        });
        let OwnedCommandOutcome::Ready(prepared) = prepared else {
            panic!("must prepare")
        };
        assert_eq!(stores.authority_admission.waiting_count(), 0);
        assert_eq!(database.lock().unwrap().wal_len().unwrap(), wal_before);
        if commit {
            let permit = queued_permit(&stores.authority_admission);
            let result = std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        prepared.finish(&stores, &session, permit, &mut || 1_000, &mut || true)
                    })
                    .join()
                    .unwrap()
                    .unwrap()
            });
            let OwnedCommandOutcome::Finished(RequestDispatch::Responded(response)) = result else {
                panic!("must respond")
            };
            assert_eq!(response.status, 0);
            assert!(database.lock().unwrap().wal_len().unwrap() > wal_before);
        } else {
            std::thread::spawn(move || drop(prepared)).join().unwrap();
        }
        assert_eq!(stores.authority_admission.waiting_count(), 0);
        assert_eq!(
            database
                .lock()
                .unwrap()
                .snapshot_pin_metrics()
                .unwrap()
                .active_handles,
            0
        );
    }
}

fn retention_command(operation: &str, payload: Value, command_id: &str) -> Request {
    let mut command = request(operation, 11, payload);
    command.command_id = Some(command_id.to_owned());
    command
}

fn dispatched(
    database: &mut AuthorityDatabase,
    session: &StorageV2Session,
    request: &Request,
    now: u64,
) -> Value {
    let response = session.dispatch(database, request, now);
    assert_eq!(
        response.status, 0,
        "{} {:?}",
        request.operation, response.error_message
    );
    serde_json::from_slice(&response.payload).unwrap()
}

/// One settled Attempt whose sync replay, Attempt events and task events
/// all fall before the retention cutoff (2,000 ms). Production write-path
/// settings are pinned; the logical outbox is optional per deployment.
fn seed_settled_retention(
    database: &mut AuthorityDatabase,
    session: &StorageV2Session,
    outbox: bool,
) {
    database.set_write_overlay_for_test(true);
    database.set_entity_tombstone_reclaim_override_for_test(Some(true));
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: "retention-conversation".to_owned(),
            actor: "assistant".to_owned(),
            status: "pending".to_owned(),
            projection_json: serde_json::to_vec(&json!({
                "content": "before", "thinking": "",
                "largeStableEvidence": "x".repeat(128 * 1024),
            }))
            .unwrap(),
            projection_timestamp: None,
            settlement_json: b"{}".to_vec(),
            lane_id: "main".to_owned(),
            command_id: "retention-seed".to_owned(),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: "retention-turn".to_owned(),
            attempt_id: Some("retention-attempt".to_owned()),
            created_at_ms: 1_000,
            committed_at_ms: 1_000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Retention".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
            },
        },
    )
    .unwrap();
    database.commit(seed).unwrap();
    let mut bind = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::attempt_bind(
        database,
        &mut bind,
        "retention-attempt",
        "retention-task",
        "",
        1_200,
    )
    .unwrap();
    database.commit(bind).unwrap();
    if outbox {
        database
            .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
            .unwrap();
    }
    dispatched(
        database,
        session,
        &retention_command(
            "turn.event.record",
            json!({
                "attempt_id": "retention-attempt", "task_id": "retention-task", "user_id": 11,
                "slim": true, "content": "after", "thinking": "running",
                "task_event": {
                    "task_id": "retention-task", "sequence": 2,
                    "event": {"type": "delta", "content": "after"},
                    "preceding_events": [
                        {"task_id": "retention-task", "sequence": 0, "event": {"type": "delta", "content": "a"}},
                        {"task_id": "retention-task", "sequence": 1, "event": {"type": "delta", "content": "ft"}}
                    ]
                },
                "now": 1_300
            }),
            "retention-running",
        ),
        1_300,
    );
    dispatched(
        database,
        session,
        &retention_command(
            "turn.event.record",
            json!({
                "attempt_id": "retention-attempt", "task_id": "retention-task", "user_id": 11,
                "terminal": true, "status": "completed", "slim": true,
                "content": "final", "thinking": "done",
                "settlement": {"outcome": "completed", "cause": "finished", "resumeOptions": []},
                "now": 1_400
            }),
            "retention-terminal",
        ),
        1_400,
    );
}

fn retention_state(database: &mut AuthorityDatabase, session: &StorageV2Session) -> Value {
    let mut state = serde_json::Map::new();
    for (name, operation, payload) in [
        (
            "sync",
            "turn.sync.changes",
            json!({"conversation_id": "retention-conversation", "user_id": 11, "after": 0, "limit": 100}),
        ),
        (
            "attemptEvents",
            "turn.events.list",
            json!({"attempt_id": "retention-attempt", "user_id": 11, "projection_mode": "patch"}),
        ),
        (
            "turn",
            "turn.get",
            json!({"conversation_id": "retention-conversation", "turn_id": "retention-turn", "user_id": 11}),
        ),
        (
            "settledTaskEvents",
            "event.list",
            json!({"task_id": "retention-task"}),
        ),
        (
            "settledTaskBounds",
            "event.bounds",
            json!({"task_id": "retention-task"}),
        ),
        (
            "liveTaskEvents",
            "event.list",
            json!({"task_id": "live-task"}),
        ),
        (
            "liveTaskBounds",
            "event.bounds",
            json!({"task_id": "live-task"}),
        ),
        (
            "foreground",
            "record.list",
            json!({"namespace": "retention-foreground", "prefix": "", "limit": 100}),
        ),
    ] {
        let value = dispatched(database, session, &request(operation, 11, payload), 9_000);
        state.insert(
            name.to_owned(),
            if name == "sync" {
                crate::turn::without_sync_lineage(value)
            } else {
                value
            },
        );
    }
    Value::Object(state)
}

/// The first deferred write after any overlay merge or structural commit
/// republishes the root directory; under tombstone reclaim that root is
/// part of every range witness. Steady state between merges starts there.
#[test]
fn metadata_and_worker_settlement_prepare_without_writer_and_revalidate_conflicts() {
    for operation in [
        "integration.workspace.set_meta",
        "worker_job.complete",
        "worker_job.heartbeat",
    ] {
        for conflict in [false, true] {
            let session = authenticator().authenticate(&hello()).unwrap();
            let directory = tempfile::tempdir().unwrap();
            let mut seeded = AuthorityDatabase::initialize(directory.path()).unwrap();
            seeded.set_write_overlay_for_test(true);
            let (command, concurrent) = if operation == "integration.workspace.set_meta" {
                dispatched(
                    &mut seeded,
                    &session,
                    &retention_command(
                        "integration.workspace.register",
                        json!({
                            "user_id":11, "project_root":"/project", "task_id":"workspace", "title":"workspace",
                            "workspace_path":"/workspace", "managed":false, "base_sha":"a".repeat(40), "now":1.0,
                        }),
                        "register",
                    ),
                    1000,
                );
                let patch = |key: &str| {
                    retention_command(
                        "integration.workspace.set_meta",
                        json!({
                            "user_id":11, "project_root":"/project", "task_id":"workspace",
                            "patch_json":format!("{{\"{key}\":true}}"), "now":1.0,
                        }),
                        key,
                    )
                };
                (patch("prepared"), patch("concurrent"))
            } else {
                dispatched(
                    &mut seeded,
                    &session,
                    &retention_command(
                        "worker_job.enqueue",
                        json!({
                            "task_id":"settlement", "user_id":11, "tenant_id":"", "task_kind":"prepare-test",
                            "idempotency_key":"settlement", "payload":{}, "priority":0, "available_at_ms":0, "now_ms":1000,
                        }),
                        "enqueue",
                    ),
                    1000,
                );
                let claim = dispatched(
                    &mut seeded,
                    &session,
                    &retention_command(
                        "worker_job.claim_next",
                        json!({
                            "worker_id":"holder", "task_kinds":["prepare-test"], "now_ms":1000, "lease_ms":300000,
                        }),
                        "claim",
                    ),
                    1000,
                );
                let complete = retention_command(
                    "worker_job.complete",
                    json!({
                        "task_id":"settlement", "worker_id":"holder", "fencing_token":claim["fencingToken"],
                        "now_ms":1000, "terminal_status":"succeeded", "result_ref":"result", "replay_cursor":0, "error":{},
                    }),
                    "complete",
                );
                if operation == "worker_job.complete" {
                    (
                        complete,
                        retention_command(
                            "worker_job.request_cancel",
                            json!({
                                "task_id":"settlement", "user_id":11, "now_ms":1000, "reason":"Stop",
                            }),
                            "cancel",
                        ),
                    )
                } else {
                    // The holder's settlement ends the claim the heartbeat read.
                    (
                        retention_command(
                            "worker_job.heartbeat",
                            json!({
                                "task_id":"settlement", "worker_id":"holder", "fencing_token":claim["fencingToken"],
                                "now_ms":1000, "lease_ms":300000, "replay_cursor":7,
                            }),
                            "heartbeat",
                        ),
                        complete,
                    )
                }
            };
            let database = Mutex::new(seeded);
            let stores = StorageV2Stores::new(&database, None);
            let admitted = session.admit(&command, 1000).unwrap();
            let wal_before = database.lock().unwrap().wal_len().unwrap();
            let ParallelPreparationOutcome::Prepared(prepared) =
                prepare_parallel_command(&stores, &session, admitted, &mut || 1000, &mut || true)
                    .unwrap()
            else {
                panic!("{} must prepare outside the writer", command.operation)
            };
            assert_eq!(database.try_lock().unwrap().wal_len().unwrap(), wal_before);
            if conflict {
                dispatched(&mut database.lock().unwrap(), &session, &concurrent, 1000);
            } else {
                dispatched(
                    &mut database.lock().unwrap(),
                    &session,
                    &retention_command(
                        "record.put",
                        json!({
                            "namespace":"unrelated", "key":"live", "value":1,
                        }),
                        "live",
                    ),
                    1000,
                );
            }
            let finished = finish_parallel_command(
                &stores,
                &session,
                admitted,
                prepared,
                &mut || 1000,
                &mut || true,
            )
            .unwrap();
            if conflict {
                assert!(
                    finished.is_none(),
                    "changed owner must invalidate preparation"
                );
                let result = dispatched(&mut database.lock().unwrap(), &session, &command, 1000);
                if operation == "integration.workspace.set_meta" {
                    assert_eq!(result["origin"]["concurrent"], true);
                } else {
                    assert_eq!(result["ok"], false);
                }
            } else {
                let Some(RequestDispatch::Responded(response)) = finished else {
                    panic!("unrelated write refused")
                };
                assert_eq!(response.status, 0, "{:?}", response.error_message);
                let result: Value = serde_json::from_slice(&response.payload).unwrap();
                assert_eq!(result["ok"], true);
                if operation == "worker_job.heartbeat" {
                    let stored = dispatched(
                        &mut database.lock().unwrap(),
                        &session,
                        &request(
                            "worker_job.get",
                            11,
                            json!({"task_id":"settlement", "user_id":11}),
                        ),
                        1000,
                    );
                    assert_eq!(
                        stored["replayCursor"], 7,
                        "the prepared heartbeat is what committed"
                    );
                    assert_eq!(stored["leaseDeadlineMs"], result["job"]["leaseDeadlineMs"]);
                }
            }
            assert_eq!(
                database
                    .lock()
                    .unwrap()
                    .snapshot_pin_metrics()
                    .unwrap()
                    .active_handles,
                0
            );
        }
    }
}

fn republish_root<'a>(
    databases: impl IntoIterator<Item = &'a mut AuthorityDatabase>,
    session: &StorageV2Session,
    label: &str,
) {
    for database in databases {
        dispatched(
            database,
            session,
            &retention_command(
                "record.put",
                json!({"namespace": "retention-prime",
            "key": label, "value": {"prime": true}}),
                &format!("prime-{label}"),
            ),
            4_000,
        );
    }
}

#[test]
fn retention_prunes_prepare_outside_writer_beside_live_writes_and_match_serial() {
    for outbox in [false, true] {
        let session = authenticator().authenticate(&hello()).unwrap();
        let control_directory = tempfile::tempdir().unwrap();
        let mut control = AuthorityDatabase::initialize(control_directory.path()).unwrap();
        seed_settled_retention(&mut control, &session, outbox);
        let directory = tempfile::tempdir().unwrap();
        let mut seeded = AuthorityDatabase::initialize(directory.path()).unwrap();
        seed_settled_retention(&mut seeded, &session, outbox);
        let database = Mutex::new(seeded);
        let stores = StorageV2Stores::new(&database, None);
        // Sync replay releases its Attempt references before event retention.
        let prunes = [
            retention_command(
                "turn.sync.prune",
                json!({"user_id": 11, "created_before_ms": 2_000, "max_rows": 20_000}),
                "retention-sync-prune",
            ),
            retention_command(
                "turn.events.prune",
                json!({"user_id": 11, "settled_before_ms": 2_000, "max_attempts": 16, "max_rows": 4_096}),
                "retention-attempt-prune",
            ),
            retention_command(
                "event.prune",
                json!({"created_before_ms": 2_000, "retention_class": "streaming", "limit": 100}),
                "retention-task-prune",
            ),
        ];
        for (index, prune) in prunes.iter().enumerate() {
            let now = 5_000 + index as u64;
            // Live streaming load committed between preparation and commit.
            let live = [
                retention_command(
                    "event.append",
                    json!({"task_id": "live-task", "sequence": index + 1,
                    "event": {"type": "delta", "content": "live"}}),
                    &format!("live-append-{index}"),
                ),
                retention_command(
                    "record.put",
                    json!({"namespace": "retention-foreground",
                    "key": format!("k{index}"), "value": {"v": index}}),
                    &format!("live-record-{index}"),
                ),
            ];
            republish_root(
                [&mut control, &mut *database.lock().unwrap()],
                &session,
                &format!("{outbox}-{index}"),
            );
            let expected = session.dispatch(&mut control, prune, now);
            assert_eq!(expected.status, 0, "{:?}", expected.error_message);
            for write in &live {
                dispatched(&mut control, &session, write, now);
            }
            let admitted = session.admit(prune, now).unwrap();
            let wal_before = database.lock().unwrap().wal_len().unwrap();
            let ParallelPreparationOutcome::Prepared(prepared) =
                prepare_parallel_command(&stores, &session, admitted, &mut || now, &mut || true)
                    .unwrap()
            else {
                panic!("{} must prepare on the snapshot lane", prune.operation)
            };
            assert_eq!(database.lock().unwrap().wal_len().unwrap(), wal_before);
            for write in &live {
                dispatched(&mut database.lock().unwrap(), &session, write, now);
            }
            let Some(RequestDispatch::Responded(response)) = finish_parallel_command(
                &stores,
                &session,
                admitted,
                prepared,
                &mut || now,
                &mut || true,
            )
            .unwrap() else {
                panic!(
                    "{} conflicted with unrelated live writes (outbox={outbox})",
                    prune.operation
                )
            };
            assert_eq!(response.status, 0, "{:?}", response.error_message);
            assert_eq!(response.payload, expected.payload, "{}", prune.operation);
            if prune.operation == "turn.events.prune" {
                assert_ne!(
                    serde_json::from_slice::<Value>(&response.payload).unwrap()["deleted_rows"],
                    0
                );
            }
            assert_eq!(
                database
                    .lock()
                    .unwrap()
                    .snapshot_pin_metrics()
                    .unwrap()
                    .active_handles,
                0
            );
        }
        let state = retention_state(&mut database.lock().unwrap(), &session);
        assert_eq!(state, retention_state(&mut control, &session));
        assert_eq!(state["attemptEvents"], json!([]));
        assert_eq!(state["settledTaskEvents"], json!([]));
        assert_eq!(state["turn"]["projection"]["content"], "final");
        assert_eq!(state["liveTaskEvents"].as_array().unwrap().len(), 3);
    }
}

#[test]
fn prepared_retention_prune_commits_across_older_merges_and_retries_on_writer_after_newer_ones() {
    // A drain merge and the next deferred write physically replace the
    // witnessed root. A merge of only writes older than the snapshot leaves
    // what the prune read unchanged, so the prepared prune commits. A merge
    // that consumes a newer write sends validation to the tree, whose range
    // witnesses refuse any rewritten leaf under tombstone reclaim, so the
    // prune is retried on the writer. Both match serial execution.
    for merge_consumes_newer_write in [false, true] {
        let session = authenticator().authenticate(&hello()).unwrap();
        let control_directory = tempfile::tempdir().unwrap();
        let mut control = AuthorityDatabase::initialize(control_directory.path()).unwrap();
        seed_settled_retention(&mut control, &session, false);
        let directory = tempfile::tempdir().unwrap();
        let mut seeded = AuthorityDatabase::initialize(directory.path()).unwrap();
        seed_settled_retention(&mut seeded, &session, false);
        let database = Mutex::new(seeded);
        let stores = StorageV2Stores::new(&database, None);
        republish_root(
            [&mut control, &mut *database.lock().unwrap()],
            &session,
            "before-merge",
        );
        let prune = retention_command(
            "turn.sync.prune",
            json!({"user_id": 11,
            "created_before_ms": 2_000, "max_rows": 20_000}),
            "merged-sync-prune",
        );
        let admitted = session.admit(&prune, 5_000).unwrap();
        let ParallelPreparationOutcome::Prepared(prepared) =
            prepare_parallel_command(&stores, &session, admitted, &mut || 5_000, &mut || true)
                .unwrap()
        else {
            panic!("turn.sync.prune must prepare on the snapshot lane")
        };
        for authority in [&mut control, &mut *database.lock().unwrap()] {
            if merge_consumes_newer_write {
                republish_root([&mut *authority], &session, "after-merge");
                authority.merge_entity_overlay_fully().unwrap();
            } else {
                authority.merge_entity_overlay_fully().unwrap();
                republish_root([&mut *authority], &session, "after-merge");
            }
        }
        let expected = session.dispatch(&mut control, &prune, 5_000);
        assert_eq!(expected.status, 0, "{:?}", expected.error_message);
        let finished = finish_parallel_command(
            &stores,
            &session,
            admitted,
            prepared,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap();
        let response = if merge_consumes_newer_write {
            assert!(
                finished.is_none(),
                "a prune whose merged root holds a newer write must retry on the writer"
            );
            assert_eq!(
                database
                    .lock()
                    .unwrap()
                    .snapshot_pin_metrics()
                    .unwrap()
                    .active_handles,
                0
            );
            let RequestDispatch::Responded(response) = dispatch_one_request(
                &stores,
                &session,
                &prune,
                false,
                5_000,
                &mut || 5_000,
                &mut || true,
            )
            .unwrap() else {
                panic!("prune retry disconnected")
            };
            response
        } else {
            let Some(RequestDispatch::Responded(response)) = finished else {
                panic!("a merge of older writes must not refuse the prepared prune")
            };
            response
        };
        assert_eq!(response.status, 0, "{:?}", response.error_message);
        assert_eq!(response.payload, expected.payload);
        assert!(
            serde_json::from_slice::<Value>(&response.payload).unwrap()["deletedRows"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(
            retention_state(&mut database.lock().unwrap(), &session),
            retention_state(&mut control, &session)
        );
    }
}

#[test]
fn prepared_attempt_event_prune_refused_by_a_new_reference_keeps_the_stream_on_writer_retry() {
    let session = authenticator().authenticate(&hello()).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let mut seeded = AuthorityDatabase::initialize(directory.path()).unwrap();
    seed_settled_retention(&mut seeded, &session, false);
    dispatched(
        &mut seeded,
        &session,
        &retention_command(
            "turn.sync.prune",
            json!({"user_id": 11,
        "created_before_ms": 2_000, "max_rows": 20_000}),
            "release-sync-references",
        ),
        4_000,
    );
    dispatched(
        &mut seeded,
        &session,
        &retention_command(
            "record.put",
            json!({"namespace": "retention-prime",
        "key": "steady", "value": {"prime": true}}),
            "prime-steady",
        ),
        4_000,
    );
    let database = Mutex::new(seeded);
    let stores = StorageV2Stores::new(&database, None);
    let events = |database: &Mutex<AuthorityDatabase>| {
        dispatched(
            &mut database.lock().unwrap(),
            &session,
            &request(
                "turn.events.list",
                11,
                json!({"attempt_id": "retention-attempt", "user_id": 11,
            "projection_mode": "patch"}),
            ),
            5_000,
        )
    };
    let retained = events(&database);
    assert!(!retained.as_array().unwrap().is_empty());
    let prune = retention_command(
        "turn.events.prune",
        json!({"user_id": 11, "settled_before_ms": 2_000,
        "max_attempts": 16, "max_rows": 4_096}),
        "referenced-attempt-prune",
    );
    let admitted = session.admit(&prune, 5_000).unwrap();
    let ParallelPreparationOutcome::Prepared(prepared) =
        prepare_parallel_command(&stores, &session, admitted, &mut || 5_000, &mut || true).unwrap()
    else {
        panic!("turn.events.prune must prepare on the snapshot lane")
    };
    {
        let mut authority = database.lock().unwrap();
        let mut reference = authority.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::turn::reference_attempt_events_for_test(
            &authority,
            &mut reference,
            "retention-attempt",
            "retention-conversation",
            999,
            1,
        )
        .unwrap();
        authority.commit(reference).unwrap();
    }
    assert!(
        finish_parallel_command(
            &stores,
            &session,
            admitted,
            prepared,
            &mut || 5_000,
            &mut || true
        )
        .unwrap()
        .is_none(),
        "a stale prune deleted a referenced stream"
    );
    assert_eq!(
        database
            .lock()
            .unwrap()
            .snapshot_pin_metrics()
            .unwrap()
            .active_handles,
        0
    );
    assert_eq!(events(&database), retained);
    let RequestDispatch::Responded(response) = dispatch_one_request(
        &stores,
        &session,
        &prune,
        false,
        5_000,
        &mut || 5_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("prune retry disconnected")
    };
    assert_eq!(response.status, 0, "{:?}", response.error_message);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.payload).unwrap(),
        json!({"deleted_rows": 0, "deleted_attempts": 0, "remaining": 1})
    );
    assert_eq!(events(&database), retained);
}

#[test]
fn prepared_task_event_prune_refuses_concurrent_append_to_its_task() {
    let directory = tempfile::tempdir().unwrap();
    let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    authority.set_write_overlay_for_test(true);
    authority.set_entity_tombstone_reclaim_override_for_test(Some(true));
    let database = Mutex::new(authority);
    let stores = StorageV2Stores::new(&database, None);
    let session = authenticator().authenticate(&hello()).unwrap();
    let append = |sequence: u64| {
        retention_command(
            "event.append",
            json!({"task_id": "renewed-task",
        "sequence": sequence, "event": {"type": "delta"}}),
            &format!("renewed-{sequence}"),
        )
    };
    for sequence in [1, 2] {
        dispatched(
            &mut database.lock().unwrap(),
            &session,
            &append(sequence),
            1_000,
        );
    }
    let prune = retention_command(
        "event.prune",
        json!({"created_before_ms": 2_000,
        "retention_class": "streaming", "limit": 100}),
        "renewed-prune",
    );
    let admitted = session.admit(&prune, 5_000).unwrap();
    let ParallelPreparationOutcome::Prepared(prepared) =
        prepare_parallel_command(&stores, &session, admitted, &mut || 5_000, &mut || true).unwrap()
    else {
        panic!("event.prune must prepare on the snapshot lane")
    };
    // The prepared batch retires the whole task; this append changes its
    // metadata and physical stream, so publishing the stale batch would
    // corrupt both.
    dispatched(&mut database.lock().unwrap(), &session, &append(3), 5_000);
    assert!(
        finish_parallel_command(
            &stores,
            &session,
            admitted,
            prepared,
            &mut || 5_000,
            &mut || true
        )
        .unwrap()
        .is_none(),
        "stale prune was published"
    );
    let sequences = |database: &Mutex<AuthorityDatabase>| {
        dispatched(
            &mut database.lock().unwrap(),
            &session,
            &request("event.list", 11, json!({"task_id": "renewed-task"})),
            5_000,
        )
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["sequence"].as_u64().unwrap())
        .collect::<Vec<_>>()
    };
    assert_eq!(sequences(&database), vec![1, 2, 3]);
    let RequestDispatch::Responded(response) = dispatch_one_request(
        &stores,
        &session,
        &prune,
        false,
        5_000,
        &mut || 5_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("prune retry disconnected")
    };
    assert_eq!(response.status, 0, "{:?}", response.error_message);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.payload).unwrap()["deleted"],
        2
    );
    assert_eq!(sequences(&database), vec![3]);
    assert_eq!(
        dispatched(
            &mut database.lock().unwrap(),
            &session,
            &request("event.bounds", 11, json!({"task_id": "renewed-task"})),
            5_000
        ),
        json!({"retained_count": 1, "base_cursor": 3, "next_cursor": 4})
    );
    assert_eq!(
        database
            .lock()
            .unwrap()
            .snapshot_pin_metrics()
            .unwrap()
            .active_handles,
        0
    );
}

/// LAT-1.4: wire daemon dispatches hot published reads (`record.get`,
/// `conversation.get`, `turn.get`, etc.) through the zero-pin `try_with_cache_only`
/// fast path on warm hits, and falls back cleanly to pinned reads on cold page
/// cache misses without returning partial or stale answers.
#[test]
fn wire_daemon_hot_reads_use_cache_only_fast_path_and_fall_back_on_cold_miss() {
    let directory = tempfile::tempdir().unwrap();
    let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    // Keep mutations in the B+Tree so clearing the decoded entity page cache
    // deterministically exercises cold-page fallback to pinned reads.
    authority.set_write_overlay_for_test(false);
    let view = authority.enable_published_queries().unwrap();
    let observer = view.observer();
    // Disable query result cache (`block_cache_bytes = 0` sets query cache
    // capacity to 0) while keeping a 64 MiB decoded entity page cache warm.
    authority
        .configure_hot_data_caches(0, 64 * 1024 * 1024)
        .unwrap();
    let database = Mutex::new(authority);
    let stores = StorageV2Stores::new(&database, None).with_published_queries(view.clone());
    let session = authenticator().authenticate(&hello()).unwrap();

    // Seed one record via a wire command.
    let mut put = request(
        "record.put",
        11,
        json!({
            "user_id": 11,
            "namespace": "lat14.test",
            "key": "hot-key",
            "value": {"hello": "world"}
        }),
    );
    put.command_id = Some("lat14-put-1".to_owned());
    let RequestDispatch::Responded(put_resp) = dispatch_one_request(
        &stores,
        &session,
        &put,
        false,
        5_000,
        &mut || 5_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("put disconnected")
    };
    assert_eq!(put_resp.status, 0, "{:?}", put_resp.error_message);

    // Warm the decoded entity page cache with one initial read.
    let get = request(
        "record.get",
        11,
        json!({"user_id": 11, "namespace": "lat14.test", "key": "hot-key"}),
    );
    let RequestDispatch::Responded(warm) = dispatch_one_request(
        &stores,
        &session,
        &get,
        false,
        5_000,
        &mut || 5_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("warm read disconnected")
    };
    assert_eq!(warm.status, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&warm.payload).unwrap()["value"],
        json!({"hello": "world"})
    );

    let before = observer.metrics();
    let before_cache_only = before["cacheOnlyReads"].as_u64().unwrap();
    let before_total = before["successfulReads"].as_u64().unwrap();

    // 32 warm hot reads must all hit `try_with_cache_only` with ZERO pinned fallbacks.
    for _ in 0..32 {
        let RequestDispatch::Responded(resp) = dispatch_one_request(
            &stores,
            &session,
            &get,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("hot read disconnected")
        };
        assert_eq!(resp.status, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&resp.payload).unwrap()["value"],
            json!({"hello": "world"})
        );
    }
    let after = observer.metrics();
    let after_cache_only = after["cacheOnlyReads"].as_u64().unwrap();
    let after_total = after["successfulReads"].as_u64().unwrap();
    assert_eq!(
        after_cache_only - before_cache_only,
        32,
        "all 32 warm wire reads must execute via zero-pin cache-only fast path"
    );
    assert_eq!(
        (after_total - after_cache_only) - (before_total - before_cache_only),
        0,
        "warm wire reads must trigger 0 pinned published reads"
    );

    // Evict decoded entity page cache (`entity_page_cache_bytes = 0`) so the
    // next read misses cache-only and falls back transparently to pinned read.
    database
        .lock()
        .unwrap()
        .configure_hot_data_caches(0, 0)
        .unwrap();
    let RequestDispatch::Responded(cold_resp) = dispatch_one_request(
        &stores,
        &session,
        &get,
        false,
        5_000,
        &mut || 5_000,
        &mut || true,
    )
    .unwrap() else {
        panic!("cold read disconnected")
    };
    assert_eq!(cold_resp.status, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&cold_resp.payload).unwrap()["value"],
        json!({"hello": "world"})
    );
    let cold = observer.metrics();
    let cold_cache_only = cold["cacheOnlyReads"].as_u64().unwrap();
    let cold_total = cold["successfulReads"].as_u64().unwrap();
    assert_eq!(
        cold_cache_only, after_cache_only,
        "cold page miss must decline cache-only fast path"
    );
    assert_eq!(
        cold_total,
        after_total + 1,
        "cold page miss must fall back cleanly to one pinned published read"
    );
}

include!("../server_archive_lane_tests.rs");
include!("../server_liveness_tests.rs");
include!("../server_worker_job_preparation_tests.rs");
include!("../server_cold_io_tests.rs");
include!("../server_spill_tests.rs");
include!("../server_commit_watch_tests.rs");
