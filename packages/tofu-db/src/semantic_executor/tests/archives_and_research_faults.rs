//! Domain semantic-executor tests: archives and research faults.

use super::*;

fn small_paper_podcast_upsert_command(owner: u64, command_id: &str) -> Request {
    request(
        "paper.podcast.upsert",
        owner,
        json!({
            "user_id": owner, "paper_hash": "podcast-interrupt-fault",
            "mode": "short", "lang": "en", "voice": "",
            "status": "generating", "script": {}, "meta": {},
            "duration_sec": 0, "created_at": 10, "updated_at": 10,
        }),
        Some(command_id),
    )
}

fn seeded_podcast_interruption_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, usize) {
    let mut database = simulated_database(vfs.clone());
    for owner in [11, 12] {
        execute(
            &mut database,
            &small_paper_podcast_upsert_command(owner, &format!("podcast-interrupt-seed-{owner}")),
            1_000 + owner,
        )
        .unwrap();
    }
    let trace_start = vfs.trace().unwrap().len();
    (database, trace_start)
}

fn assert_paper_podcast_interruption_fault_replay(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 3_000).unwrap(),
        json!({"changed": 2})
    );
    for owner in [11, 12] {
        let value = execute(
            &mut recovered,
            &request(
                "paper.podcast.get",
                owner,
                json!({
                    "user_id": owner, "paper_hash": "podcast-interrupt-fault",
                    "mode": "short", "lang": "en", "voice": "",
                }),
                None,
            ),
            3_001,
        )
        .unwrap();
        assert_eq!(value["status"], "interrupted");
    }
}

#[test]
fn every_paper_podcast_interruption_fault_recovers_all_owner_states_and_global_index() {
    let command = request(
        "paper.podcast.mark_interrupted",
        11,
        json!({"updated_at": 20}),
        Some("podcast-interrupt-fault"),
    );
    let baseline_vfs = prepared_vfs();
    let (mut baseline, trace_start) = seeded_podcast_interruption_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    let interruption_trace = &trace[trace_start..];
    for relative_index in 0..interruption_trace.len() {
        let vfs = prepared_vfs();
        let (mut database, actual_start) = seeded_podcast_interruption_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: (actual_start + relative_index + 1) as u64,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_podcast_interruption_fault_replay(vfs, &command);
    }
    for (relative_index, operation) in interruption_trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, actual_start) = seeded_podcast_interruption_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: (actual_start + relative_index + 1) as u64,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_podcast_interruption_fault_replay(vfs, &command);
    }
}

fn paper_report_upsert_command(command_id: &str) -> Request {
    request(
        "paper.report.upsert",
        11,
        json!({
            "user_id": 11, "paper_hash": "report-fault-paper", "lang": "en",
            "report": "r".repeat(300_000), "model": "model",
            "meta": {"promptTokens": 7}, "created_at": 10,
        }),
        Some(command_id),
    )
}

#[test]
fn paper_reports_and_translations_are_split_bounded_and_reopenable() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &paper_report_upsert_command("report-put"),
            2_000
        )
        .unwrap(),
        json!({"saved": true})
    );
    let merge = request(
        "paper.report.second_pass.accumulate",
        11,
        json!({
            "user_id": 11, "paper_hash": "report-fault-paper", "lang": "en", "name": "review",
            "usage": {"prompt_tokens": 3}, "costCny": 0.5,
        }),
        Some("report-pass"),
    );
    let merged = execute(&mut database, &merge, 2_001).unwrap();
    assert_eq!(merged["meta"]["totalUsage"]["prompt_tokens"], 10);
    assert_eq!(merged["meta"]["totalCostCny"], 0.5);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "paper.translation.upsert",
                11,
                json!({
                    "user_id": 11, "paper_hash": "report-fault-paper", "lang": "zh",
                    "text": "translated", "model": "translator", "created_at": 20,
                }),
                Some("translation-put")
            ),
            2_002
        )
        .unwrap(),
        json!({"saved": true})
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let bounded = execute(&mut reopened, &request("paper.report.get", 11, json!({
            "user_id": 11, "paper_hash": "report-fault-paper", "lang": "en", "max_report_chars": 4,
        }), None), 3_000).unwrap();
    assert_eq!(bounded["report"], "rrrr");
    assert_eq!(bounded["model"], "");
    assert_eq!(bounded["meta"], json!({}));
    let translation = execute(
        &mut reopened,
        &request(
            "paper.translation.get",
            11,
            json!({
                "user_id": 11, "paper_hash": "report-fault-paper", "lang": "zh",
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(translation["text"], "translated");
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        3
    );
}

fn assert_paper_report_fault_replay(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let report = execute(
        &mut recovered,
        &request(
            "paper.report.get",
            11,
            json!({
                "user_id": 11, "paper_hash": "report-fault-paper", "lang": "en",
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(report["report"].as_str().unwrap().len(), 300_000);
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1 | 2
    ));
}

#[test]
fn every_paper_report_upsert_fault_recovers_core_meta_index_count_receipt_and_outbox() {
    let command = paper_report_upsert_command("paper-report-fault");
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_report_fault_replay(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_report_fault_replay(vfs, &command);
    }
}

fn paper_library_put_command(command_id: &str) -> Request {
    request(
        "paper.library.put",
        11,
        json!({
            "user_id": 11,
            "id": "library-primary",
            "title": "arXiv: 2401.00001",
            "pdf_url": "https://example.invalid/paper.pdf",
            "pdf_filename": "paper.pdf",
            "arxiv_id": "2401.00001",
            "paper_hash": "paper-library-hash",
            "parsed_text": "abcdef",
            "parser_version": "parser-v1",
            "qa_history": "[]",
            "images": "[]",
            "babel_cache": "{}",
            "page_count": 4,
            "folder_id": "inbox",
            "created_at": 10,
            "updated_at": 20,
        }),
        Some(command_id),
    )
}

#[test]
fn paper_library_is_projected_repaired_owner_scoped_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let put = paper_library_put_command("paper-library-put");
    assert_eq!(
        execute(&mut database, &put, 2_000).unwrap(),
        json!({"saved": true})
    );
    assert_eq!(
        execute(&mut database, &put, 2_001).unwrap(),
        json!({"saved": true})
    );
    let inputs = execute(
        &mut database,
        &request(
            "paper.library.inputs",
            11,
            json!({
                "user_id": 11,
                "arxiv_ids": [" 2401.00001 ", "2401.00001"],
                "max_text_chars": 3,
            }),
            None,
        ),
        2_002,
    )
    .unwrap();
    assert_eq!(inputs.as_array().unwrap().len(), 1);
    assert_eq!(inputs[0]["parsedText"], "abc");
    assert_eq!(inputs[0]["parsedTextLength"], 6);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "paper.library.title.backfill",
                11,
                json!({
                    "user_id": 11,
                    "paper_hash": "paper-library-hash",
                    "title": "Recovered title",
                }),
                Some("paper-library-title"),
            ),
            3_000,
        )
        .unwrap(),
        json!({"title": "Recovered title", "updated": 1})
    );
    let identity = execute(
        &mut database,
        &request(
            "paper.library.identity",
            11,
            json!({
                "user_id": 11,
                "paper_hash": "paper-library-hash",
                "max_text_chars": 0,
                "include_text_length": false,
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(identity["title"], "Recovered title");
    assert_eq!(identity["parsed_text"], "");
    assert_eq!(identity["parsed_text_length"], 0);
    assert_eq!(
        execute(
            &mut database,
            &request("paper.library.summaries", 12, json!({"user_id": 12}), None),
            3_002,
        )
        .unwrap(),
        json!([])
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let get = execute(
        &mut reopened,
        &request(
            "paper.library.reader",
            11,
            json!({"user_id": 11, "id": "library-primary"}),
            None,
        ),
        4_000,
    )
    .unwrap();
    assert_eq!(get["title"], "Recovered title");
    assert!(get.get("babelCache").is_none());
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );
}

fn assert_paper_library_fault_replay(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let listed = execute(
        &mut recovered,
        &request("paper.library.summaries", 11, json!({"user_id": 11}), None),
        3_001,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], "library-primary");
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1 | 2
    ));
}

#[test]
fn every_paper_library_put_fault_recovers_documents_indexes_count_receipt_and_outbox() {
    let command = paper_library_put_command("paper-library-fault");
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_library_fault_replay(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_library_fault_replay(vfs, &command);
    }
}

fn paper_note_create_command(command_id: &str) -> Request {
    request(
        "paper.note.create",
        11,
        json!({
            "user_id": 11,
            "id": "note-primary",
            "paper_hash": "paper-notes",
            "lang": "en",
            "anchor": {"page": 3, "quote": "bounded"},
            "note": "n".repeat(100_000),
            "created_at": 10,
            "updated_at": 11,
        }),
        Some(command_id),
    )
}

#[test]
fn paper_notes_are_ordered_blob_bounded_owner_scoped_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let create = paper_note_create_command("paper-note-create");
    assert_eq!(
        execute(&mut database, &create, 2_000).unwrap(),
        json!({"saved": true})
    );
    assert_eq!(
        execute(&mut database, &create, 2_001).unwrap(),
        json!({"saved": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "paper.note.create",
                11,
                json!({
                    "user_id": 11, "id": "note-first", "paper_hash": "paper-notes",
                    "lang": "en", "anchor": {}, "note": "first",
                    "created_at": 9, "updated_at": 9,
                }),
                Some("paper-note-first"),
            ),
            2_002,
        )
        .unwrap(),
        json!({"saved": true})
    );
    let list_request = request(
        "paper.note.list",
        11,
        json!({"user_id": 11, "paper_hash": "paper-notes", "lang": "en"}),
        None,
    );
    let listed = execute(&mut database, &list_request, 2_003).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["id"], "note-first");
    assert_eq!(listed[1]["note"].as_str().unwrap().len(), 100_000);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "paper.note.update",
                11,
                json!({"user_id": 11, "id": "note-primary", "note": "updated", "updated_at": 12}),
                Some("paper-note-update"),
            ),
            2_004,
        )
        .unwrap(),
        json!({"updated": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "paper.note.list",
                12,
                json!({"user_id": 12, "paper_hash": "paper-notes", "lang": "en"}),
                None,
            ),
            2_005,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "paper.note.delete",
                11,
                json!({"user_id": 11, "id": "note-first"}),
                Some("paper-note-delete"),
            ),
            2_006,
        )
        .unwrap(),
        json!({"deleted": true})
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let listed = execute(&mut reopened, &list_request, 3_000).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["note"], "updated");
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        4
    );
}

fn assert_paper_note_fault_replay(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let listed = execute(
        &mut recovered,
        &request(
            "paper.note.list",
            11,
            json!({"user_id": 11, "paper_hash": "paper-notes", "lang": "en"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["note"].as_str().unwrap().len(), 100_000);
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1 | 2
    ));
}

#[test]
fn every_paper_note_create_fault_recovers_document_index_count_receipt_and_outbox() {
    let command = paper_note_create_command("paper-note-fault");
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_note_fault_replay(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_paper_note_fault_replay(vfs, &command);
    }
}

fn zlib_base64(raw: &[u8]) -> String {
    use std::io::Write as _;

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(raw).unwrap();
    base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap())
}

#[test]
fn raw_archives_are_parent_fenced_quota_bounded_lazy_and_owner_scoped() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[93; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"raw-conversation",
                "user_id":11,
                "command_id":"raw-pair",
                "input_projection":{"content":"capture"},
                "conversation_defaults":{"allowCreate":true},
                "now":1_000
            }),
            Some("raw-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id,"task_id":"raw-task","user_id":11}),
            Some("raw-bind"),
        ),
        1_001,
    )
    .unwrap();
    let request_body = b"provider request";
    let response_body = b"data: first\n\ndata: second\n\n";
    let payload = json!({
        "archive_id":"raw-primary","conversation_id":"raw-conversation",
        "turn_id":turn_id,"attempt_id":attempt_id,"task_id":"raw-task",
        "user_id":11,"round_num":1,"transport_attempt":0,
        "request_blob_b64":zlib_base64(request_body),
        "response_blob_b64":zlib_base64(response_body),
        "request_bytes":request_body.len(),"response_bytes":response_body.len(),
        "request_sha256":format!("{:x}",Sha256::digest(request_body)),
        "response_sha256":format!("{:x}",Sha256::digest(response_body)),
        "integrity":"complete","truncation_reason":"",
        "summary":{"text":"Provider request/response"},
        "budget_bytes":1_048_576,"min_free_bytes":0,"available_free_bytes":0
    });
    let stored = execute(
        &mut database,
        &request("raw_archive.put", 11, payload.clone(), Some("raw-put")),
        1_002,
    )
    .unwrap();
    assert_eq!(stored["integrity"], "complete");
    assert_eq!(stored["requestAvailable"], true);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "raw_archive.put",
                11,
                payload.clone(),
                Some("raw-put-replay"),
            ),
            1_003,
        )
        .unwrap()["idempotentReplay"],
        true
    );
    let listed = execute(
        &mut database,
        &request(
            "raw_archive.list",
            11,
            json!({"user_id":11,"task_id":"raw-task","round_num":1}),
            None,
        ),
        1_004,
    )
    .unwrap();
    assert_eq!(listed["archives"].as_array().unwrap().len(), 1);
    let read = execute(
            &mut database,
            &request(
                "raw_archive.read",
                11,
                json!({"user_id":11,"task_id":"raw-task","archive_id":"raw-primary","part":"response","offset":0,"limit":16}),
                None,
            ),
            1_005,
        )
        .unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(read["dataBase64"].as_str().unwrap())
            .unwrap(),
        response_body[..16]
    );
    assert_eq!(read["hasMore"], true);
    let mut foreign_payload = payload.clone();
    foreign_payload["user_id"] = Value::from(12);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "raw_archive.put",
                12,
                foreign_payload,
                Some("raw-foreign-put"),
            ),
            1_006,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let mut quota_payload = payload;
    quota_payload["archive_id"] = Value::String("raw-quota".to_owned());
    quota_payload["available_free_bytes"] = Value::from(1);
    let quota = execute(
        &mut database,
        &request("raw_archive.put", 11, quota_payload, Some("raw-quota-put")),
        1_007,
    )
    .unwrap();
    assert_eq!(quota["integrity"], "partial");
    assert_eq!(quota["truncationReason"], "quota_exhausted");
    assert_eq!(quota["storedBytes"], 0);
    assert_eq!(quota["requestAvailable"], false);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "raw_archive.list",
                12,
                json!({"user_id":12,"task_id":"raw-task"}),
                None,
            ),
            1_008,
        )
        .unwrap(),
        json!({"archives":[]})
    );
    execute(
        &mut database,
        &request(
            "conversation.delete",
            11,
            json!({"conv_id":"raw-conversation","user_id":11}),
            Some("raw-conversation-delete"),
        ),
        1_009,
    )
    .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "raw_archive.list",
                11,
                json!({"user_id":11,"task_id":"raw-task"}),
                None,
            ),
            1_010,
        )
        .unwrap(),
        json!({"archives":[]})
    );
    let replacement = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"raw-conversation-reused",
                "user_id":11,
                "command_id":"raw-pair-reused",
                "input_projection":{"content":"capture again"},
                "conversation_defaults":{"allowCreate":true},
                "now":1_011
            }),
            Some("raw-pair-reused-receipt"),
        ),
        1_011,
    )
    .unwrap();
    let replacement_attempt = replacement["attempt"]["attemptId"].as_str().unwrap();
    let replacement_turn = replacement["attempt"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":replacement_attempt,"task_id":"raw-task","user_id":11}),
            Some("raw-bind-reused"),
        ),
        1_012,
    )
    .unwrap();
    let replacement_body = b"replacement";
    let replacement_archive = execute(
            &mut database,
            &request(
                "raw_archive.put",
                11,
                json!({
                    "archive_id":"raw-primary","conversation_id":"raw-conversation-reused",
                    "turn_id":replacement_turn,"attempt_id":replacement_attempt,"task_id":"raw-task",
                    "user_id":11,"round_num":1,"transport_attempt":0,
                    "request_blob_b64":zlib_base64(replacement_body),"response_blob_b64":zlib_base64(replacement_body),
                    "request_bytes":replacement_body.len(),"response_bytes":replacement_body.len(),
                    "request_sha256":format!("{:x}",Sha256::digest(replacement_body)),
                    "response_sha256":format!("{:x}",Sha256::digest(replacement_body)),
                    "integrity":"complete","summary":{},"budget_bytes":1_048_576
                }),
                Some("raw-reused-put"),
            ),
            1_013,
        )
        .unwrap();
    assert_eq!(replacement_archive["idempotentReplay"], false);
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        8
    );
}

fn seeded_raw_archive_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, Request) {
    let mut database = simulated_database(vfs.clone());
    database
        .configure_logical_outbox(&[93; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"raw-fault-conversation","user_id":11,
                "command_id":"raw-fault-pair","input_projection":{"content":"capture"},
                "conversation_defaults":{"allowCreate":true},"now":1_000
            }),
            Some("raw-fault-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id,"task_id":"raw-fault-task","user_id":11}),
            Some("raw-fault-bind"),
        ),
        1_001,
    )
    .unwrap();
    let body = b"data: fault-safe\n\n";
    let command = request(
        "raw_archive.put",
        11,
        json!({
            "archive_id":"raw-fault","conversation_id":"raw-fault-conversation",
            "turn_id":turn_id,"attempt_id":attempt_id,"task_id":"raw-fault-task",
            "user_id":11,"round_num":1,"transport_attempt":0,
            "request_blob_b64":zlib_base64(b"request"),
            "response_blob_b64":zlib_base64(body),
            "request_bytes":7,"response_bytes":body.len(),
            "request_sha256":format!("{:x}",Sha256::digest(b"request")),
            "response_sha256":format!("{:x}",Sha256::digest(body)),
            "integrity":"complete","truncation_reason":"","summary":{},
            "budget_bytes":1_048_576,"min_free_bytes":0,"available_free_bytes":0
        }),
        Some("raw-fault-put"),
    );
    vfs.arm_fault(None).unwrap();
    (database, command)
}

fn assert_raw_archive_fault_replay(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[93; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let listed = execute(
        &mut recovered,
        &request(
            "raw_archive.list",
            11,
            json!({"user_id":11,"task_id":"raw-fault-task"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(listed["archives"].as_array().unwrap().len(), 1);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        3
    );
}

#[test]
fn every_raw_archive_put_fault_recovers_document_indexes_usage_and_outbox_atomically() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, command) = seeded_raw_archive_fault_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_raw_archive_fault_replay(baseline_vfs, &command);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, command) = seeded_raw_archive_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_raw_archive_fault_replay(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, command) = seeded_raw_archive_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_raw_archive_fault_replay(vfs, &command);
    }
}

fn seeded_raw_archive_delete_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, Request) {
    let (mut database, put) = seeded_raw_archive_fault_database(vfs.clone());
    execute(&mut database, &put, 2_000).unwrap();
    let delete = request(
        "conversation.delete",
        11,
        json!({"conv_id":"raw-fault-conversation","user_id":11}),
        Some("raw-fault-delete"),
    );
    vfs.arm_fault(None).unwrap();
    (database, delete)
}

fn assert_raw_archive_delete_fault_replay(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[93; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let listed = execute(
        &mut recovered,
        &request(
            "raw_archive.list",
            11,
            json!({"user_id":11,"task_id":"raw-fault-task"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(listed, json!({"archives":[]}));
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        4
    );
}

#[test]
fn every_raw_archive_delete_fault_recovers_indexes_usage_and_lifecycle_atomically() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, command) = seeded_raw_archive_delete_fault_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_raw_archive_delete_fault_replay(baseline_vfs, &command);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, command) = seeded_raw_archive_delete_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_100);
        drop(database);
        assert_raw_archive_delete_fault_replay(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, command) = seeded_raw_archive_delete_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_100);
        drop(database);
        assert_raw_archive_delete_fault_replay(vfs, &command);
    }
}

fn research_artifact_command(command_id: &str) -> Request {
    request(
        "research.artifact.upsert",
        11,
        json!({
            "user_id": 11,
            "paper_hash": "research-paper",
            "lang_key": "survey:en",
            "report": "x".repeat(300_000),
            "model": "research-model",
            "meta": {
                "kind": "survey",
                "direction": "bounded storage",
                "open_gaps": {"open_gaps": []}
            },
            "created_at": 1_000
        }),
        Some(command_id),
    )
}

fn research_workspace_command(command_id: &str) -> Request {
    request(
        "research.workspace.put",
        11,
        json!({
            "user_id": 11,
            "paper_hash": "research-paper",
            "lang": "en",
            "expected_revision": 0,
            "updated_at": 0,
            "workspace": {"direction": "bounded storage", "notes": "y".repeat(300_000)}
        }),
        Some(command_id),
    )
}

#[test]
fn research_artifacts_and_workspaces_are_blob_bounded_indexed_and_owner_scoped() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[91; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let survey = research_artifact_command("research-survey");
    assert_eq!(
        execute(&mut database, &survey, 2_000).unwrap(),
        json!({"saved": true})
    );
    assert_eq!(
        execute(&mut database, &survey, 2_001).unwrap(),
        json!({"saved": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "research.artifact.upsert",
                11,
                json!({
                    "user_id": 11,
                    "paper_hash": "research-paper",
                    "lang_key": "ideate:en",
                    "report": "ideas",
                    "model": "research-model",
                    "meta": {
                        "kind": "ideate",
                        "direction": "bounded storage",
                        "accepted": [{"id": "accepted"}],
                        "rejected": [{"id": "rejected"}],
                        "gate_reached": "accepted",
                        "degraded": true
                    },
                    "created_at": 1_001
                }),
                Some("research-ideate"),
            ),
            2_002,
        )
        .unwrap(),
        json!({"saved": true})
    );
    let artifacts = execute(
        &mut database,
        &request(
            "research.artifacts.get",
            11,
            json!({"user_id": 11, "paper_hash": "research-paper", "lang": "en"}),
            None,
        ),
        2_003,
    )
    .unwrap();
    assert_eq!(artifacts.as_array().unwrap().len(), 2);
    assert_eq!(artifacts[0]["lang_key"], "ideate:en");
    assert_eq!(artifacts[1]["report"].as_str().unwrap().len(), 300_000);
    let directions = execute(
        &mut database,
        &request(
            "research.directions.list",
            11,
            json!({"user_id": 11, "limit": 50}),
            None,
        ),
        2_004,
    )
    .unwrap();
    assert_eq!(directions.as_array().unwrap().len(), 1);
    assert_eq!(directions[0]["direction"], "bounded storage");
    assert_eq!(directions[0]["accepted"], 1);
    assert_eq!(directions[0]["rejected"], 1);
    assert_eq!(directions[0]["has_survey"], true);
    assert_eq!(directions[0]["has_ideas"], true);

    let workspace = research_workspace_command("research-workspace-1");
    let first = execute(&mut database, &workspace, 3_000).unwrap();
    assert_eq!(first["revision"], 1);
    assert_eq!(first["updated_at_ms"], 0);
    assert_eq!(first["workspace"]["notes"].as_str().unwrap().len(), 300_000);
    assert_eq!(execute(&mut database, &workspace, 3_001).unwrap(), first);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "research.workspace.put",
                11,
                json!({
                    "user_id": 11, "paper_hash": "research-paper", "lang": "en",
                    "expected_revision": 0, "updated_at": 2, "workspace": {}
                }),
                Some("research-workspace-stale"),
            ),
            3_002,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "research.workspace.get",
                12,
                json!({"user_id": 12, "paper_hash": "research-paper", "lang": "en"}),
                None,
            ),
            3_003,
        )
        .unwrap(),
        Value::Null
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[91; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let persisted = execute(
        &mut reopened,
        &request(
            "research.workspace.get",
            11,
            json!({"user_id": 11, "paper_hash": "research-paper", "lang": "en"}),
            None,
        ),
        4_000,
    )
    .unwrap();
    assert_eq!(persisted, first);
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        3
    );
}

fn assert_research_fault_replay(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
    read: &Request,
    expected_field: &str,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let stored = execute(&mut recovered, read, 3_001).unwrap();
    if expected_field.is_empty() {
        assert!(!stored.as_array().unwrap().is_empty());
    } else {
        assert!(!stored[expected_field].is_null());
    }
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1 | 2
    ));
}

fn run_research_fault_matrix(command: &Request, read: &Request, expected_field: &str) {
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, command, 2_000);
        drop(database);
        assert_research_fault_replay(vfs, command, read, expected_field);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, command, 2_000);
        drop(database);
        assert_research_fault_replay(vfs, command, read, expected_field);
    }
}

#[test]
fn every_research_artifact_and_workspace_fault_recovers_one_atomic_prefix() {
    run_research_fault_matrix(
        &research_artifact_command("research-artifact-fault"),
        &request(
            "research.artifacts.get",
            11,
            json!({"user_id": 11, "paper_hash": "research-paper", "lang": "en"}),
            None,
        ),
        "",
    );
    run_research_fault_matrix(
        &research_workspace_command("research-workspace-fault"),
        &request(
            "research.workspace.get",
            11,
            json!({"user_id": 11, "paper_hash": "research-paper", "lang": "en"}),
            None,
        ),
        "workspace",
    );
}
