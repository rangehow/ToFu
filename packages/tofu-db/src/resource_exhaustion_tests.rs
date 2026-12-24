use super::*;

use crate::semantic_executor::map_storage_error;

const LABELS: [(Reason, &str); REASONS] = [
    (Reason::ArchiveOwner, "raw_archive_owner_capacity"),
    (
        Reason::ArchiveConversation,
        "raw_archive_conversation_capacity",
    ),
    (
        Reason::ArchiveRestoreBudget,
        "raw_archive_restore_byte_budget",
    ),
    (Reason::DomainBound, "domain_resource_bound"),
    (Reason::CapacityQuota, "capacity_quota"),
    (Reason::AccountingOverflow, "request_accounting_overflow"),
    (Reason::ReservationFailure, "allocation_reservation_failure"),
    (Reason::OsMemoryFailure, "os_memory_failure"),
    (Reason::Other, "other"),
];

fn reservation() -> TryReserveError {
    Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err()
}

#[test]
fn reason_labels_follow_the_generated_contract_order() {
    for (reason, label) in LABELS {
        assert_eq!(
            NATIVE_RESOURCE_EXHAUSTION_REASON_NAMES[reason as usize],
            label
        );
    }
}

#[test]
fn declared_classes_reach_their_contract_reason() {
    let cases = [
        (
            raw_archive_owner_capacity("raw archive owner capacity is exhausted"),
            Reason::ArchiveOwner,
        ),
        (
            raw_archive_conversation_capacity("raw archive conversation capacity is exhausted"),
            Reason::ArchiveConversation,
        ),
        (
            raw_archive_restore_budget("raw archive snapshot exceeds retained-byte budget"),
            Reason::ArchiveRestoreBudget,
        ),
        (
            domain_bound("turn list exceeds 10000 rows"),
            Reason::DomainBound,
        ),
        (
            capacity_quota("swarm session capacity reached"),
            Reason::CapacityQuota,
        ),
        (
            accounting_overflow("storage.v2 frame byte accounting overflow"),
            Reason::AccountingOverflow,
        ),
        (
            reservation_failure("storage.v2 streamed request allocation failed"),
            Reason::ReservationFailure,
        ),
        (reservation_error(reservation()), Reason::ReservationFailure),
    ];
    for (error, expected) in cases {
        assert!(is_refusal(&error));
        assert_eq!(classify(&error), expected);
    }
    #[cfg(unix)]
    assert_eq!(
        classify(&io::Error::from_raw_os_error(12)),
        Reason::OsMemoryFailure
    );
    // Neither a bare kind nor text equal to a declared literal carries a class.
    assert_eq!(
        classify(&io::Error::from(io::ErrorKind::OutOfMemory)),
        Reason::Other
    );
    assert_eq!(
        classify(&io::Error::new(
            io::ErrorKind::OutOfMemory,
            "turn list exceeds 10000 rows"
        )),
        Reason::Other
    );
}

#[test]
fn retryable_table_marks_only_the_domain_bound_deterministic() {
    assert_eq!(
        NATIVE_RESOURCE_EXHAUSTION_REASON_RETRYABLE,
        [true, true, true, false, true, true, true, true, true]
    );
}

#[test]
fn a_domain_bound_is_refused_once_with_its_literal_and_never_retried() {
    for bound in [
        "swarm response exceeds its aggregate bound",
        "conversation sync page exceeds 8 MiB",
        "turn list exceeds 10000 rows",
        "versioned document response exceeds 8 MiB",
        "Turn event patch exceeds its bound",
    ] {
        let error = map_storage_error(domain_bound(bound));
        assert_eq!(error.code(), "database_resource_exhausted");
        assert!(!error.retryable(), "{bound}");
        assert_eq!(
            error,
            SemanticExecutionError::ResourceBound(BoundRefusal(bound))
        );
        assert_eq!(error.to_string(), "database_resource_exhausted");
    }
    let before = resource_exhaustion_snapshot().counters[Reason::DomainBound as usize].count;
    let error = semantic_bound("billing ledger list scan exceeds its row bound");
    assert_eq!(error.code(), "database_resource_exhausted");
    assert!(!error.retryable());
    assert!(resource_exhaustion_snapshot().counters[Reason::DomainBound as usize].count > before);
}

#[test]
fn transient_capacity_and_memory_refusals_stay_retryable() {
    let transient = [
        capacity_quota("swarm session capacity reached"),
        capacity_quota("swarm agent capacity reached"),
        raw_archive_owner_capacity("raw archive owner capacity is exhausted"),
        raw_archive_conversation_capacity("raw archive conversation capacity is exhausted"),
        raw_archive_restore_budget("raw archive snapshot exceeds retained-byte budget"),
        accounting_overflow("storage.v2 frame byte accounting overflow"),
        reservation_failure("storage.v2 streamed request allocation failed"),
        reservation_error(reservation()),
        io::Error::from(io::ErrorKind::OutOfMemory),
    ];
    for error in transient {
        let mapped = map_storage_error(error);
        assert_eq!(mapped.code(), "database_resource_exhausted");
        assert!(mapped.retryable());
        assert!(matches!(
            mapped,
            SemanticExecutionError::ResourceExhausted(_)
        ));
    }
    let payload = map_storage_error(io::Error::new(
        io::ErrorKind::InvalidInput,
        "storage_payload_too_large: retained existing priority",
    ));
    assert_eq!(payload.code(), "storage_payload_too_large");
    assert!(!payload.retryable());
    assert!(semantic_refusal(&io::Error::from(io::ErrorKind::InvalidInput)).is_none());
}

#[test]
fn snapshot_exports_fixed_labels_and_counts_never_message_text() {
    let counters = [const { AtomicU64::new(0) }; REASONS];
    for error in [
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "/private/user-key payload-secret",
        ),
        io::Error::new(io::ErrorKind::OutOfMemory, "secret-body".repeat(1024)),
        domain_bound("declared secret-free literal"),
        capacity_quota("declared quota literal"),
    ] {
        increment(&counters, classify(&error));
    }
    let encoded = serde_json::to_string(&snapshot(&counters)).unwrap();
    for text in ["private", "secret", "declared", "literal"] {
        assert!(!encoded.contains(text), "{text}");
    }
    let snapshot = snapshot(&counters);
    assert_eq!(snapshot.counters[Reason::Other as usize].count, 2);
    assert_eq!(snapshot.counters[Reason::DomainBound as usize].count, 1);
    assert_eq!(snapshot.counters[Reason::CapacityQuota as usize].count, 1);
}

fn request(
    operation: &str,
    payload: serde_json::Value,
    command_id: Option<&str>,
) -> crate::protocol::Request {
    crate::protocol::Request {
        correlation_id: [3; 16],
        deadline_unix_ms: 10_000_000_000,
        owner_id: 11,
        tenant_id: Some(7),
        command_id: command_id.map(str::to_owned),
        schema_id: crate::generated_storage_operations::STORAGE_SCHEMA_VERSION,
        operation: operation.to_owned(),
        payload: serde_json::to_vec(&payload).unwrap(),
    }
}

fn execute(
    database: &mut crate::authority::AuthorityDatabase,
    request: &crate::protocol::Request,
    now_unix_ms: u64,
) -> Result<Vec<u8>, SemanticExecutionError> {
    use crate::semantic::{admit_request, AuthenticatedScope};
    let negotiated = crate::protocol::NegotiatedProtocol {
        protocol_version: crate::protocol::PROTOCOL_VERSION,
        schema_id: crate::generated_storage_operations::STORAGE_SCHEMA_VERSION,
    };
    let scope = AuthenticatedScope {
        owner_id: request.owner_id,
        tenant_id: request.tenant_id,
    };
    let admitted = admit_request(request, negotiated, scope, now_unix_ms).unwrap();
    crate::semantic_executor::execute_admitted_request(database, admitted, now_unix_ms)
}

// The real refusal sites: an unwindowed `conversation.get` and a
// `conversation.list` over one oversized transcript must classify as
// domain_resource_bound and therefore be non-retryable on the wire.
#[test]
fn oversized_transcript_reads_refuse_as_a_non_retryable_domain_bound() {
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    let mut database = crate::authority::AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            json!({
                "conv_id": "oversized", "user_id": 11,
            }),
            Some("oversized-create"),
        ),
        1_000,
    )
    .unwrap();
    let chunk = "x".repeat(3_000_000);
    let turn_count = crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES / 3_000_000 + 1;
    for ordinal in 0..turn_count as u64 {
        let command_id = format!("oversized-append-{ordinal}");
        execute(
            &mut database,
            &request(
                "turn.append_settled",
                json!({
                    "conversation_id": "oversized",
                    "user_id": 11,
                    "command_id": command_id,
                    "actor": "assistant",
                    "projection": {"content": chunk},
                    "turn_id": format!("oversized-turn-{ordinal}"),
                }),
                Some(&command_id),
            ),
            1_001 + ordinal,
        )
        .unwrap();
    }
    let before = resource_exhaustion_snapshot().counters[Reason::DomainBound as usize].count;

    let refused = execute(
        &mut database,
        &request(
            "conversation.get",
            json!({"conv_id": "oversized", "user_id": 11}),
            None,
        ),
        2_000,
    )
    .unwrap_err();
    assert_eq!(refused.code(), "database_resource_exhausted");
    assert!(!refused.retryable());

    let refused = execute(
        &mut database,
        &request(
            "conversation.list",
            json!({"user_id": 11, "ids": ["oversized"], "include_messages": true}),
            None,
        ),
        2_001,
    )
    .unwrap_err();
    assert_eq!(refused.code(), "database_resource_exhausted");
    assert!(!refused.retryable());
    assert!(
        resource_exhaustion_snapshot().counters[Reason::DomainBound as usize].count > before + 1
    );

    // A bounded window of the same transcript still reads.
    execute(
        &mut database,
        &request(
            "conversation.get",
            json!({"conv_id": "oversized", "user_id": 11, "message_window": 2}),
            None,
        ),
        2_002,
    )
    .unwrap();
}

// A semantic scan bound refuses before any read; it used to be emitted as
// retryable load shedding, so the client replayed a request that can never fit.
#[test]
fn a_list_offset_beyond_its_scan_bound_is_a_non_retryable_bound() {
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    let mut database = crate::authority::AuthorityDatabase::initialize(directory.path()).unwrap();
    let scan_rows = crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS;
    let refused = execute(
        &mut database,
        &request(
            "billing.ledger.list",
            json!({"user_id": "billing-user", "limit": 1, "offset": scan_rows, "kinds": []}),
            None,
        ),
        1_000,
    )
    .unwrap_err();
    assert_eq!(
        refused,
        SemanticExecutionError::ResourceBound(BoundRefusal(
            "billing ledger list scan exceeds its row bound"
        ))
    );
    assert!(!refused.retryable());
    let within = execute(
        &mut database,
        &request(
            "billing.ledger.list",
            json!({"user_id": "billing-user", "limit": 1, "offset": scan_rows - 1, "kinds": []}),
            None,
        ),
        1_001,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&within).unwrap(),
        json!([])
    );
}

#[test]
fn concurrent_snapshot_stays_fixed_and_counts_saturate() {
    let counters = std::sync::Arc::new([const { AtomicU64::new(0) }; REASONS]);
    let mut writers = Vec::new();
    for _ in 0..4 {
        let counters = counters.clone();
        writers.push(std::thread::spawn(move || {
            for _ in 0..1000 {
                increment(&counters, Reason::ArchiveConversation);
            }
        }));
    }
    for _ in 0..100 {
        let snap = snapshot(&counters);
        assert_eq!(snap.fixed_counter_bytes, 72);
        assert_eq!(snap.counters.len(), 9);
        assert!(snap.counters[Reason::ArchiveConversation as usize].count <= 4000);
    }
    for writer in writers {
        writer.join().unwrap();
    }
    assert_eq!(
        snapshot(&counters).counters[Reason::ArchiveConversation as usize].count,
        4000
    );
    counters[Reason::Other as usize].store(u64::MAX, Ordering::Relaxed);
    increment(&counters, Reason::Other);
    assert_eq!(
        snapshot(&counters).counters[Reason::Other as usize].count,
        u64::MAX
    );
}

#[test]
fn every_reservation_failure_is_classified_by_reservation_error() {
    let vec_overflow = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    let string_overflow = String::new().try_reserve(usize::MAX).unwrap_err();
    let before_reservation =
        resource_exhaustion_snapshot().counters[Reason::ReservationFailure as usize].count;

    for error in [
        reservation_error(vec_overflow),
        reservation_error(string_overflow),
        reservation_failure("storage.v2 streamed request allocation failed"),
    ] {
        assert!(is_refusal(&error), "{error:?}");
        assert!(!is_domain_bound(&error), "{error:?}");
        assert_eq!(classify(&error), Reason::ReservationFailure);
        let mapped = map_storage_error(error);
        assert_eq!(mapped.code(), "database_resource_exhausted");
        assert!(mapped.retryable(), "{mapped:?}");
        assert!(matches!(
            mapped,
            SemanticExecutionError::ResourceExhausted(_)
        ));
    }

    let after_reservation =
        resource_exhaustion_snapshot().counters[Reason::ReservationFailure as usize].count;
    assert!(
        after_reservation >= before_reservation + 3,
        "expected at least 3 reservation refusals counted, before={before_reservation} after={after_reservation}"
    );

    // Contrast: wrapping TryReserveError in io::Error::other drops refusal
    // classification and degrades into a non-retryable internal error.
    let misclassified = io::Error::other(reservation());
    assert!(!is_refusal(&misclassified));
    assert!(semantic_refusal(&misclassified).is_none());
    let internal = map_storage_error(misclassified);
    assert_eq!(internal.code(), "database_internal");
    assert!(!internal.retryable(), "{internal:?}");
}

#[test]
fn every_resource_refusal_declares_its_class() {
    let cases: Vec<(Reason, io::Error, Option<&'static str>)> = vec![
        (
            Reason::ArchiveOwner,
            raw_archive_owner_capacity("raw archive owner capacity is exhausted"),
            None,
        ),
        (
            Reason::ArchiveConversation,
            raw_archive_conversation_capacity("raw archive conversation capacity is exhausted"),
            None,
        ),
        (
            Reason::ArchiveRestoreBudget,
            raw_archive_restore_budget("raw archive snapshot exceeds retained-byte budget"),
            None,
        ),
        (
            Reason::DomainBound,
            domain_bound("turn list exceeds 10000 rows"),
            Some("turn list exceeds 10000 rows"),
        ),
        (
            Reason::CapacityQuota,
            capacity_quota("swarm session capacity reached"),
            None,
        ),
        (
            Reason::AccountingOverflow,
            accounting_overflow("storage.v2 frame byte accounting overflow"),
            None,
        ),
        (
            Reason::ReservationFailure,
            reservation_error(reservation()),
            None,
        ),
        #[cfg(unix)]
        (
            Reason::OsMemoryFailure,
            io::Error::from_raw_os_error(12),
            None,
        ),
        (
            Reason::Other,
            io::Error::from(io::ErrorKind::OutOfMemory),
            None,
        ),
    ];

    for (expected_reason, error, expected_bound_literal) in cases {
        let before = resource_exhaustion_snapshot().counters[expected_reason as usize].count;
        assert!(is_refusal(&error), "{expected_reason:?}");
        assert_eq!(
            is_domain_bound(&error),
            expected_reason == Reason::DomainBound,
            "{expected_reason:?}"
        );
        assert_eq!(classify(&error), expected_reason);

        let mapped = map_storage_error(error);
        let expected_retryable =
            NATIVE_RESOURCE_EXHAUSTION_REASON_RETRYABLE[expected_reason as usize];
        assert_eq!(mapped.code(), "database_resource_exhausted");
        assert_eq!(
            mapped.retryable(),
            expected_retryable,
            "{expected_reason:?}"
        );
        match expected_bound_literal {
            Some(literal) => assert_eq!(
                mapped,
                SemanticExecutionError::ResourceBound(BoundRefusal(literal))
            ),
            None => assert!(
                matches!(mapped, SemanticExecutionError::ResourceExhausted(_)),
                "expected ResourceExhausted for {expected_reason:?}, got {mapped:?}"
            ),
        }
        let after = resource_exhaustion_snapshot().counters[expected_reason as usize].count;
        assert!(
            after > before,
            "counter for {expected_reason:?} did not advance: before={before} after={after}"
        );
    }

    for non_refusal_kind in [
        io::ErrorKind::InvalidInput,
        io::ErrorKind::InvalidData,
        io::ErrorKind::NotFound,
        io::ErrorKind::AlreadyExists,
        io::ErrorKind::WouldBlock,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::TimedOut,
        io::ErrorKind::Other,
    ] {
        let err = io::Error::from(non_refusal_kind);
        assert!(!is_refusal(&err), "{non_refusal_kind:?}");
        assert!(!is_refusal_kind(non_refusal_kind), "{non_refusal_kind:?}");
        assert!(semantic_refusal(&err).is_none(), "{non_refusal_kind:?}");
    }
}

#[test]
fn retryable_refusals_keep_their_class_and_fixed_literal() {
    let cases = [
        (
            capacity_quota("compaction archive collection is full"),
            "capacity_quota",
            "compaction archive collection is full",
        ),
        (
            raw_archive_owner_capacity("raw archive owner capacity is exhausted"),
            "raw_archive_owner_capacity",
            "raw archive owner capacity is exhausted",
        ),
        (
            reservation_error(reservation()),
            "allocation_reservation_failure",
            "allocation_reservation_failure",
        ),
    ];
    for (error, expected_reason, expected_message) in cases {
        let mapped = map_storage_error(error);
        let SemanticExecutionError::ResourceExhausted(refusal) = &mapped else {
            panic!("expected retryable ResourceExhausted for {expected_reason}");
        };
        assert_eq!((*refusal).reason(), expected_reason);
        assert_eq!((*refusal).message(), expected_message);
        assert_eq!(mapped.code(), "database_resource_exhausted");
        assert!(mapped.retryable());
    }
}
