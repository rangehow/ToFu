//! Domain-organized semantic executor test suites.

use super::*;
use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
use crate::semantic::{admit_request, AuthenticatedScope};
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation, Vfs};

#[path = "../../swarm_native_dispatch_tests.rs"]
mod swarm_native_dispatch_tests;

#[path = "../../transcript_archive_mutation_tests.rs"]
mod transcript_archive_mutation_tests;

mod archives_and_research_faults;
mod artifacts_providers_and_workers;
mod attempt_dispatch_and_records;
mod compaction_and_blob_faults;
mod continuations_and_live_guidance;
mod conversation_and_turn_faults;
mod conversations_and_trash;
mod desktop_waits_and_cleanup;
mod logs_plugins_and_project_brain;
mod research_resume_and_attended;
mod swarm_timers_and_scheduler;
mod task_results_and_events;
mod tenants_billing_and_queues;
mod tool_pruning_and_core_faults;
mod turn_attempts_and_branches;
mod turn_events_faults_and_receipts;
mod turn_events_replay;
mod turn_pairs_and_visible_sync;
mod turn_retirement_and_podcasts;

pub(super) fn request(
    operation: &str,
    owner_id: u64,
    payload: Value,
    command_id: Option<&str>,
) -> Request {
    Request {
        correlation_id: [3; 16],
        deadline_unix_ms: 10_000_000_000,
        owner_id,
        tenant_id: Some(7),
        command_id: command_id.map(str::to_owned),
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: operation.to_owned(),
        payload: serde_json::to_vec(&payload).unwrap(),
    }
}

pub(super) fn execute(
    database: &mut AuthorityDatabase,
    request: &Request,
    now_unix_ms: u64,
) -> Result<Value, SemanticExecutionError> {
    let negotiated = NegotiatedProtocol {
        protocol_version: PROTOCOL_VERSION,
        schema_id: STORAGE_SCHEMA_VERSION,
    };
    let scope = AuthenticatedScope {
        owner_id: request.owner_id,
        tenant_id: request.tenant_id,
    };
    let admitted = if request.payload.len() > crate::generated_storage_v2::MAX_PAYLOAD_BYTES {
        crate::semantic::admit_streamed_request(request, negotiated, scope, now_unix_ms, usize::MAX)
    } else {
        admit_request(request, negotiated, scope, now_unix_ms)
    }
    .unwrap();
    let response = execute_admitted_request(database, admitted, now_unix_ms)?;
    serde_json::from_slice(&response).map_err(|_| {
        SemanticExecutionError::Integrity("test response is not valid JSON".to_owned())
    })
}

pub(super) fn prepared_vfs() -> std::sync::Arc<DeterministicVfs> {
    let vfs = std::sync::Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(std::path::Path::new("/data")).unwrap();
    vfs.sync_directory(std::path::Path::new("/")).unwrap();
    vfs.arm_fault(None).unwrap();
    vfs
}

pub(super) fn simulated_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

include!("../../legacy_receipt_semantic_tests.rs");
include!("../../paper_build_artifact_tests.rs");
include!("../../paper_document_tests.rs");
include!("../../semantic_request_inspector_projection_tests.rs");

#[test]
fn response_proof_keeps_semantic_integrity_errors_at_envelope_depth_boundaries() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let key = crate::versioned_document::record_key(7, 11, "proof", "row").unwrap();
    let bodies = [
        (
            format!("{}null{}", "[".repeat(125), "]".repeat(125)),
            true,
            true,
        ),
        (
            format!("{}null{}", "[".repeat(126), "]".repeat(126)),
            true,
            false,
        ),
        (
            format!("{}null{}", "[".repeat(127), "]".repeat(127)),
            false,
            false,
        ),
        ("-0".to_owned(), true, true),
        (
            r#"{"first":0,"$serde_json::private::RawValue":"not json"}"#.to_owned(),
            false,
            false,
        ),
    ];
    for (body, get_valid, list_valid) in bodies {
        // Raw-body seeding exercises historical/imported representations
        // that a normal record.put canonicalizes before storing.
        let mut transaction = database.begin(7, 11).unwrap();
        crate::versioned_document::put(
            &database,
            &mut transaction,
            crate::versioned_document::PutRequest {
                key: key.clone(),
                namespace: "proof".into(),
                logical_key: "row".into(),
                value_json: body.into_bytes(),
                expected_version: None,
                updated_at_ms: 1,
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
        for (operation, valid) in [("record.get", get_valid), ("record.list", list_valid)] {
            let query = request(
                operation,
                11,
                json!({"namespace":"proof", "key":"row", "prefix":"row", "limit":1}),
                None,
            );
            let result = execute(&mut database, &query, 2_000);
            if valid {
                assert!(result.is_ok(), "{operation}: {result:?}");
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    integrity_failure("transaction response is not valid JSON")
                );
            }
        }
    }
}

include!("../../turn_settlement_regression_tests.rs");
include!("../../turn_dispatchable_index_tests.rs");
include!("../../turn_recovery_bytes_tests.rs");
include!("../../semantic_event_batch_composition_tests.rs");
include!("../../semantic_turn_event_batch_tests.rs");
include!("../../turn_structural_commit_tests.rs");
