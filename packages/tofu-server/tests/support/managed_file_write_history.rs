//! Live managed write receipt through HTTP, a resident, and the selected authority.
use super::checkpoint_continue::wait_for_resident_attempt;
use super::knowledge_batch_upload::json_response;
use super::plan_execution::{start_plan_resident, start_plan_resident_with};
use super::swarm_dispatch::{connect_authority, read_request, send};
use super::*;
use sha2::{Digest, Sha256};
use std::net::Shutdown;
use std::os::unix::fs::MetadataExt;
use tofu_core_rs::engine::serve::WORKER_LEASE_MS;
use tofu_core_rs::engine::storage_v2::{read_all_task_events, read_attempt, read_turn_record};

#[test]
fn sqlite_managed_write_requires_ack_before_publication() {
    verify(true, Confirmation::Normal);
}

#[test]
fn tofudb_managed_write_requires_ack_before_publication() {
    verify(false, Confirmation::Normal);
}

#[test]
fn sqlite_managed_write_cancelled_before_ack_keeps_original() {
    verify(true, Confirmation::Cancelled);
}

#[test]
fn tofudb_managed_write_cancelled_before_ack_keeps_original() {
    verify(false, Confirmation::Cancelled);
}

#[test]
fn sqlite_managed_write_lost_ack_replays_only_confirmation() {
    verify(true, Confirmation::Lost);
}

#[test]
fn tofudb_managed_write_lost_ack_replays_only_confirmation() {
    verify(false, Confirmation::Lost);
}

#[test]
fn sqlite_managed_single_file_undo_restores_exact_image() {
    verify(true, Confirmation::Undo);
}

#[test]
fn tofudb_managed_single_file_undo_restores_exact_image() {
    verify(false, Confirmation::Undo);
}

#[test]
fn sqlite_managed_single_file_undo_reconciles_after_api_restart() {
    verify(true, Confirmation::UndoRestart);
}

#[test]
fn tofudb_managed_single_file_undo_reconciles_after_api_restart() {
    verify(false, Confirmation::UndoRestart);
}

#[test]
fn sqlite_managed_single_file_redo_restores_exact_image() {
    verify(true, Confirmation::Redo);
}

#[test]
fn tofudb_managed_single_file_redo_restores_exact_image() {
    verify(false, Confirmation::Redo);
}

#[test]
fn sqlite_managed_single_file_redo_reconciles_after_api_restart() {
    verify(true, Confirmation::RedoRestart);
}

#[test]
fn tofudb_managed_single_file_redo_reconciles_after_api_restart() {
    verify(false, Confirmation::RedoRestart);
}

#[test]
fn sqlite_managed_create_requires_ack_before_publication() {
    verify(true, Confirmation::Create);
}

#[test]
fn tofudb_managed_create_requires_ack_before_publication() {
    verify(false, Confirmation::Create);
}

#[test]
fn sqlite_managed_create_preserves_concurrent_target() {
    verify(true, Confirmation::CreateConflict);
}

#[test]
fn tofudb_managed_create_preserves_concurrent_target() {
    verify(false, Confirmation::CreateConflict);
}

#[test]
fn sqlite_managed_create_cancelled_before_ack_stays_absent() {
    verify(true, Confirmation::CreateCancelled);
}

#[test]
fn tofudb_managed_create_cancelled_before_ack_stays_absent() {
    verify(false, Confirmation::CreateCancelled);
}

#[test]
fn sqlite_managed_create_releases_acknowledged_intent_on_late_conflict() {
    verify(true, Confirmation::CreatePreparedConflict);
}

#[test]
fn tofudb_managed_create_releases_acknowledged_intent_on_late_conflict() {
    verify(false, Confirmation::CreatePreparedConflict);
}

#[test]
#[ignore = "requires the pre-upgrade server"]
fn sqlite_managed_single_file_undo_recovers_pre_upgrade_pending_request() {
    verify(true, Confirmation::UndoUpgrade);
}

#[test]
#[ignore = "requires the pre-upgrade server and standalone TofuDB"]
fn tofudb_managed_single_file_undo_recovers_pre_upgrade_pending_request() {
    verify(false, Confirmation::UndoUpgrade);
}

#[test]
#[ignore = "requires the pre-upgrade server"]
fn sqlite_managed_single_file_redo_recovers_pre_upgrade_pending_request() {
    verify(true, Confirmation::RedoUpgrade);
}

#[test]
#[ignore = "requires the pre-upgrade server and standalone TofuDB"]
fn tofudb_managed_single_file_redo_recovers_pre_upgrade_pending_request() {
    verify(false, Confirmation::RedoUpgrade);
}

#[test]
fn sqlite_managed_single_file_edit_undoes_an_acknowledged_replacement() {
    verify(true, Confirmation::EditUndo);
}

#[test]
fn tofudb_managed_single_file_edit_undoes_an_acknowledged_replacement() {
    verify(false, Confirmation::EditUndo);
}

#[test]
fn sqlite_managed_single_file_edit_abort_preserves_the_original_image() {
    verify(true, Confirmation::EditCancelled);
}

#[test]
fn tofudb_managed_single_file_edit_abort_preserves_the_original_image() {
    verify(false, Confirmation::EditCancelled);
}

#[test]
fn sqlite_managed_single_file_edit_recovers_the_exact_lost_receipt() {
    verify(true, Confirmation::EditLost);
}

#[test]
fn tofudb_managed_single_file_edit_recovers_the_exact_lost_receipt() {
    verify(false, Confirmation::EditLost);
}

#[test]
fn sqlite_managed_single_file_edit_interruption_keeps_the_original_and_effect() {
    verify(true, Confirmation::EditInterrupted);
}

#[test]
fn tofudb_managed_single_file_edit_interruption_keeps_the_original_and_effect() {
    verify(false, Confirmation::EditInterrupted);
}

#[test]
fn sqlite_managed_file_effect_reports_committed_evidence() {
    verify(true, Confirmation::InspectCommitted);
}

#[test]
fn tofudb_managed_file_effect_reports_committed_evidence() {
    verify(false, Confirmation::InspectCommitted);
}

#[test]
fn sqlite_managed_file_effect_reports_known_unpublished_creation() {
    verify(true, Confirmation::InspectUnpublished);
}

#[test]
fn tofudb_managed_file_effect_reports_known_unpublished_creation() {
    verify(false, Confirmation::InspectUnpublished);
}

#[test]
fn sqlite_model_inspects_committed_file_publication() {
    verify(true, Confirmation::ModelInspectCommitted);
}

#[test]
fn tofudb_model_inspects_committed_file_publication() {
    verify(false, Confirmation::ModelInspectCommitted);
}

#[test]
fn sqlite_model_inspects_known_unpublished_file_creation() {
    verify(true, Confirmation::ModelInspectUnpublished);
}

#[test]
fn tofudb_model_inspects_known_unpublished_file_creation() {
    verify(false, Confirmation::ModelInspectUnpublished);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    Normal,
    Cancelled,
    Lost,
    Undo,
    UndoRestart,
    UndoUpgrade,
    EditUndo,
    EditCancelled,
    EditLost,
    EditInterrupted,
    Redo,
    RedoRestart,
    RedoUpgrade,
    Create,
    CreateConflict,
    CreatePreparedConflict,
    CreateCancelled,
    InspectCommitted,
    InspectUnpublished,
    ModelInspectCommitted,
    ModelInspectUnpublished,
}

fn verify(sqlite: bool, confirmation: Confirmation) {
    let interrupt_edit = confirmation == Confirmation::EditInterrupted;
    let edit = matches!(
        confirmation,
        Confirmation::EditUndo
            | Confirmation::EditCancelled
            | Confirmation::EditLost
            | Confirmation::EditInterrupted
    );
    let lose_ack = matches!(confirmation, Confirmation::Lost | Confirmation::EditLost);
    let legacy = matches!(
        confirmation,
        Confirmation::UndoUpgrade | Confirmation::RedoUpgrade
    );
    let cancel_before_ack = matches!(
        confirmation,
        Confirmation::Cancelled | Confirmation::CreateCancelled | Confirmation::EditCancelled
    );
    let creates = matches!(
        confirmation,
        Confirmation::Create
            | Confirmation::CreateConflict
            | Confirmation::CreatePreparedConflict
            | Confirmation::InspectUnpublished
            | Confirmation::ModelInspectUnpublished
            | Confirmation::CreateCancelled
    );
    let prepared_conflict = matches!(
        confirmation,
        Confirmation::CreatePreparedConflict
            | Confirmation::InspectUnpublished
            | Confirmation::ModelInspectUnpublished
    );
    let create_conflict = confirmation == Confirmation::CreateConflict || prepared_conflict;
    let root = scratch("managed-file-write-history");
    let sql = sqlite.then(|| {
        if lose_ack {
            manual_compaction_sql::Sidecar::start_losing_managed_file_ack(&root)
        } else {
            manual_compaction_sql::Sidecar::start(&root)
        }
    });
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let relay = native
        .as_ref()
        .map(|server| relay_native_authority(server.address, lose_ack));
    let authority = sql
        .as_ref()
        .map(|sql| &sql.authority)
        .or(relay.as_ref())
        .unwrap();
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(authority.port);
        connection["tenantId"] = json!(1);
    }
    let client = connect_authority(&root, &connection);
    let token = "tofu_live_managed_project_file_write_fixture";
    let credential = json!({
        "credential_id":"managed-project-file-fixture","owner_user_id":1,
        "name":"Managed project file write fixture","prefix":"tofu_live_",
        "secret_hash":format!("{:x}", Sha256::digest(token)), "scopes":["chat"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
    });
    if let Some(sql) = &sql {
        sql.seed(
            "credential.create",
            credential,
            "managed-project-file-fixture",
        );
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("managed-project-file-fixture"),
                None,
            )
            .unwrap();
    }
    let start_api = |old| {
        let executable = if old {
            PathBuf::from(
                std::env::var_os("TOFU_MANAGED_FILE_PRE_UPGRADE_API_BIN")
                    .expect("the pre-upgrade API fixture binary"),
            )
        } else {
            binary()
        };
        start_server_at_connection_using(
            executable,
            root.clone(),
            connection.clone(),
            |_, command| {
                command
                    .env("TOFU_PROCESS_ROLE", "api")
                    .env("TOFU_AUTH_MODE", "private")
                    .env_remove("TOFU_PROJECT_PATH");
            },
        )
    };
    let mut server = start_api(legacy);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let model_inspector = matches!(
        confirmation,
        Confirmation::ModelInspectCommitted
            | Confirmation::ModelInspectUnpublished
            | Confirmation::EditUndo
    )
    .then(|| listener.try_clone().unwrap());
    let (proceed, started) = mpsc::channel();
    let (reported, result) = mpsc::channel();
    let provider = thread::spawn(move || {
        let (wire, _) = listener.accept().unwrap();
        wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(wire);
        let _request = read_request(&mut wire);
        started.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
        let (tool, args) = if edit {
            (
                "edit_file",
                json!({
                    "path":"synthetic-notes.txt",
                    "edits":[{"anchor":"original fixture line","content":"updated fixture line"}],
                }),
            )
        } else {
            (
                "write_file",
                json!({
                    "path":"synthetic-notes.txt","overwrite":!creates || create_conflict,"content":"updated fixture line\n"
                }),
            )
        };
        send(
            &mut wire,
            json!({"tool_calls":[{"index":0,"id":"synthetic-file-edit","type":"function",
                "function":{"name":tool,"arguments":args.to_string()}}]}),
            "tool_calls",
        );
        if cancel_before_ack || interrupt_edit {
            return;
        }
        let (wire, _) = listener.accept().unwrap();
        wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(wire);
        let result = read_request(&mut wire);
        let content = if create_conflict {
            "The name was taken, so I preserved the other file. [END_TURN: blocked]"
        } else {
            "Updated the synthetic note."
        };
        send(&mut wire, json!({"content":content}), "stop");
        reported.send(result).unwrap();
    });
    let (mut resident, log) = if let Some(executable) =
        std::env::var_os("TOFU_MANAGED_FILE_RESIDENT_CERTIFICATION_BIN")
    {
        start_plan_resident_with(&PathBuf::from(executable), &root, address, "resident")
    } else {
        start_plan_resident(&root, address)
    };
    let conversation = "managed-file-history";
    let reply = request_with_body(
        server.address, "POST", &format!("/api/v4/conversations/{conversation}/turns"), Some(token),
        &json!({
            "commandId":"request-synthetic-edit","message":"Edit the synthetic note in the managed workspace.",
            "conversation":{"allowCreate":true,"title":"Synthetic file write"},
            "config":{"model":"fixture"},
        }).to_string(),
    );
    let accepted = json_response(&reply, 200);
    let attempt_id = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = accepted["data"]["turn"]["turnId"].as_str().unwrap();
    let task_id = accepted["data"]["attempt"]["taskId"].as_str().unwrap();
    let saved = read_attempt(&client, 1, attempt_id, true).unwrap();
    let workspace = PathBuf::from(saved["config"]["projectPath"].as_str().unwrap())
        .canonicalize()
        .unwrap();
    assert!(workspace.starts_with(root.join("data")), "{workspace:?}");
    let file = workspace.join("synthetic-notes.txt");
    let session =
        tofu_project::modifications_cmd_core::md5_hex(workspace.to_str().unwrap().as_bytes());
    let journal = root.join("data/project_sessions").join(&session[..12]);
    let mut unpublished_intent = None;
    let mut interrupted_change = None;
    if creates {
        assert!(!file.exists());
    } else {
        std::fs::write(&file, b"original fixture line\n").unwrap();
    }
    let (observed, waiting) = mpsc::channel();
    let (release, permit) = mpsc::channel();
    *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
        operation: "turn.event.record",
        kind: Some("project_file_write"),
        disconnect: false,
        arrived: observed,
        release: permit,
    });
    proceed.send(()).unwrap();

    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let (ack_preceded_write, model) = loop {
        if let Ok(command) = waiting.try_recv() {
            assert!(command.is_some());
            if creates {
                assert!(!file.exists());
            } else {
                assert_eq!(std::fs::read(&file).unwrap(), b"original fixture line\n");
            }
            if cancel_before_ack {
                let stopped = request_with_body(
                    server.address,
                    "POST",
                    &format!("/api/v4/attempts/{attempt_id}/abort"),
                    Some(token),
                    "{}",
                );
                json_response(&stopped, 200);
            }
            if prepared_conflict || interrupt_edit {
                let pause_claim = || {
                    let (arrived, awaiting) = mpsc::channel();
                    let (release, permit) = mpsc::channel();
                    *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
                        operation: "worker_job.claim_state",
                        kind: None,
                        disconnect: false,
                        arrived,
                        release: permit,
                    });
                    (awaiting, release)
                };
                let (mut awaiting, mut permit) = pause_claim();
                release.send(()).unwrap();
                loop {
                    awaiting.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
                    let intents = journal.join("write-intents-v1");
                    let prepared = std::fs::read_dir(&intents).ok().and_then(|entries| {
                        entries.filter_map(Result::ok).find(|entry| {
                            entry.path().extension().and_then(|ext| ext.to_str()) == Some("json")
                        })
                    });
                    if let Some(prepared) = prepared {
                        let bytes = std::fs::read(prepared.path()).unwrap();
                        let record: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(record["state"], "prepared");
                        assert_eq!(record["taskId"], task_id);
                        if interrupt_edit {
                            assert_eq!(
                                record["original"], "b3JpZ2luYWwgZml4dHVyZSBsaW5lCg==",
                                "{record}"
                            );
                            assert_eq!(std::fs::read(&file).unwrap(), b"original fixture line\n");
                            let stage = workspace.join(record["stageName"].as_str().unwrap());
                            assert_eq!(std::fs::read(stage).unwrap(), b"updated fixture line\n");
                            interrupted_change =
                                Some(record["changeId"].as_str().unwrap().to_owned());
                            resident.child.kill().unwrap();
                            assert!(!resident.child.wait().unwrap().success());
                            let _ = permit.send(());
                            break;
                        }
                        assert!(record["original"].is_null());
                        assert!(workspace
                            .join(record["stageName"].as_str().unwrap())
                            .is_file());
                        assert!(!file.exists());
                        std::fs::write(&file, b"concurrent synthetic file\n").unwrap();
                        unpublished_intent =
                            Some((record["changeId"].as_str().unwrap().to_owned(), bytes));
                        permit.send(()).unwrap();
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    let next = pause_claim();
                    permit.send(()).unwrap();
                    (awaiting, permit) = next;
                }
            } else {
                if create_conflict {
                    std::fs::write(&file, b"concurrent synthetic file\n").unwrap();
                }
                release.send(()).unwrap();
            }
            if cancel_before_ack || interrupt_edit {
                break (true, Value::Null);
            }
            break (true, result.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap());
        }
        if cancel_before_ack || interrupt_edit {
            if confirmation == Confirmation::EditCancelled || interrupt_edit {
                assert_eq!(
                    std::fs::read(&file).unwrap(),
                    b"original fixture line\n",
                    "An edit became visible before its durable intent was acknowledged"
                );
            }
            assert!(
                Instant::now() < deadline,
                "waiting for the file publication gate"
            );
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        match result.recv_timeout(Duration::from_millis(20)) {
            Ok(model) => break (false, model),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(error) => panic!("waiting for file publication gate or tool result: {error}"),
        }
    };
    if interrupt_edit {
        provider.join().unwrap();
        let operation = interrupted_change.expect("durable prepared edit before resident death");
        let (mut recovered, log) = if let Some(executable) =
            std::env::var_os("TOFU_MANAGED_FILE_RESIDENT_CERTIFICATION_BIN")
        {
            start_plan_resident_with(&PathBuf::from(executable), &root, address, "recovered-edit")
        } else {
            start_plan_resident(&root, address)
        };
        let deadline =
            Instant::now() + Duration::from_millis(WORKER_LEASE_MS) + FIXTURE_STARTUP_TIMEOUT;
        loop {
            let attempt = read_attempt(&client, 1, attempt_id, false).unwrap();
            if attempt["status"] == "interrupted" {
                break;
            }
            assert!(
                Instant::now() < deadline && recovered.child.try_wait().unwrap().is_none(),
                "waiting for actual resident lease recovery: {attempt}\n{}",
                std::fs::read_to_string(&log).unwrap()
            );
            thread::sleep(Duration::from_millis(50));
        }
        let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        assert!(turn["projection"]["fileChanges"].is_null(), "{turn}");
        let rounds = turn["projection"]["toolRounds"].as_array().unwrap();
        let matching = rounds
            .iter()
            .filter(|round| round["executionEffect"]["operationId"] == operation)
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "{turn}");
        let effect = matching[0];
        assert_eq!(effect["toolName"], "edit_file");
        assert_eq!(effect["executionEffect"]["state"], "unknown", "{effect}");
        let action: Value = serde_json::from_str(effect["toolContent"].as_str().unwrap()).unwrap();
        assert_eq!(action["code"], "tool_effect_unknown");
        assert_eq!(action["retryable"], false);
        let next = action["nextAction"].as_str().unwrap();
        assert!(
            next.contains("inspect_tool_effect")
                && next.contains(&operation)
                && next.contains(turn_id)
        );
        let inspection = inspect_file_effect(&server, token, conversation, turn_id, &operation);
        assert_eq!(inspection["outcome"], "unknown", "{inspection}");
        assert_eq!(std::fs::read(&file).unwrap(), b"original fixture line\n");
        assert_eq!(
            std::fs::read_dir(journal.join("records")).unwrap().count(),
            0
        );
        return;
    }
    if cancel_before_ack {
        provider.join().unwrap();
        let task = json!({"task_id":task_id,"user_id":1});
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        loop {
            let job = client
                .query("worker_job.get", task.as_object(), None, None)
                .unwrap();
            if job["status"] == "cancelled" && job["terminalAtMs"].is_number() {
                assert_eq!(job["cancelReason"], "attempt_stopped_by_user");
                break;
            }
            assert!(
                Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
                "{job}"
            );
            thread::sleep(Duration::from_millis(25));
        }
        if creates {
            assert!(!file.exists());
        } else {
            assert_eq!(std::fs::read(&file).unwrap(), b"original fixture line\n");
        }
        let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        assert!(turn["projection"]["fileChanges"].is_null(), "{turn}");
        return;
    }
    if lose_ack && std::fs::read(&file).unwrap() != b"updated fixture line\n" {
        let events = read_all_task_events(&client, task_id).unwrap();
        let prepared = events
            .iter()
            .filter(|entry| {
                entry["event"]["executionEffect"]["state"] == "entered"
                    && entry["event"]["executionEffect"]["reconciliation"]["kind"]
                        == "project_file_write"
            })
            .collect::<Vec<_>>();
        let seen = authority.seen.lock().unwrap();
        let wire = seen
            .iter()
            .filter(|(operation, payload)| {
                operation == "project_file_write.ack"
                    || (operation == "turn.event.record"
                        && payload["task_event"]["event"]["executionEffect"]["reconciliation"]
                            ["kind"]
                            == "project_file_write")
            })
            .map(|(operation, payload)| {
                json!([
                    operation,
                    payload["task_event"]["sequence"],
                    payload["projection_patch"]["baseRevision"],
                    payload["reply"]
                ])
            })
            .collect::<Vec<_>>();
        panic!("The acknowledged write did not reach disk: model={model}; committed prepared rows={}; wire={wire:?}", prepared.len());
    }
    wait_for_resident_attempt(&client, attempt_id, &mut resident, &log);
    provider.join().unwrap();
    if create_conflict {
        assert!(
            ack_preceded_write,
            "The creation did not acknowledge the absent target"
        );
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"concurrent synthetic file\n"
        );
        let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        assert!(turn["projection"]["fileChanges"].is_null(), "{turn}");
        assert!(public_file_changes(&server, token, conversation, turn_id).is_null());
        assert!(std::fs::read_dir(journal.join("records"))
            .unwrap()
            .next()
            .is_none());
        let intents = journal.join("write-intents-v1");
        if let Some((change, bytes)) = unpublished_intent {
            assert!(
                !intents.join(format!("{change}.json")).exists(),
                "Known-unpublished creation remains in the recovery queue"
            );
            assert_eq!(
                std::fs::read(intents.join(format!("{change}.unpublished"))).unwrap(),
                bytes
            );
            let events = read_all_task_events(&client, task_id).unwrap();
            assert!(events.iter().any(|row| {
                let effect = &row["event"]["executionEffect"];
                effect["operationId"] == change && effect["state"] == "not_started"
            }));
            if confirmation == Confirmation::InspectUnpublished {
                let read = || inspect_file_effect(&server, token, conversation, turn_id, &change);
                let result = read();
                assert_eq!(result["outcome"], "file_not_published", "{result}");
                assert_eq!(result["reason"], "prepared_file_unpublished", "{result}");
                let evidence = intents.join(format!("{change}.unpublished"));
                let withheld = intents.join("withheld-publication-evidence");
                std::fs::rename(&evidence, &withheld).unwrap();
                let missing = read();
                assert_eq!(missing["outcome"], "unknown", "{missing}");
                assert_eq!(missing["reason"], "missing_evidence", "{missing}");
                std::fs::rename(&withheld, &evidence).unwrap();
                assert_eq!(
                    std::fs::read(&file).unwrap(),
                    b"concurrent synthetic file\n"
                );
            }
            if let Some(listener) = model_inspector {
                let expected = inspect_file_effect(&server, token, conversation, turn_id, &change);
                assert_eq!(expected["outcome"], "file_not_published", "{expected}");
                let evidence = intents.join(format!("{change}.unpublished"));
                let before = std::fs::read(&evidence).unwrap();
                verify_model_file_effect(
                    listener,
                    &server,
                    token,
                    conversation,
                    turn_id,
                    &change,
                    Some(expected),
                    &client,
                    &mut resident,
                    &log,
                );
                assert_eq!(std::fs::read(evidence).unwrap(), before);
                assert_eq!(
                    std::fs::read(&file).unwrap(),
                    b"concurrent synthetic file\n"
                );
                assert_eq!(
                    read_turn_record(&client, 1, conversation, turn_id).unwrap(),
                    turn
                );
            }
            let root_identity = std::fs::metadata(&workspace).unwrap();
            let later = tofu_project::file_write_journal::Replacement {
                change_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                root: workspace.to_str().unwrap(),
                root_identity: [root_identity.dev(), root_identity.ino()],
                path: "synthetic-notes.txt",
                conversation,
                task: task_id,
                previous: Some(b"concurrent synthetic file\n"),
                content: b"a different write",
            };
            let data = root.join("data");
            assert!(later.lock(&data).is_ok());
            assert!(
                tofu_project::file_write_journal::Replacement {
                    change_id: &change,
                    ..later
                }
                .lock(&data)
                .is_err(),
                "The same archived operation was readmitted"
            );
        } else {
            assert!(std::fs::read_dir(intents).unwrap().next().is_none());
        }
        return;
    }
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"updated fixture line\n",
        "{model}"
    );
    let events = read_all_task_events(&client, task_id).unwrap();
    let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
    let block = &turn["projection"]["fileChanges"];
    assert!(
        ack_preceded_write,
        "Managed write reached disk before the exact reconciliation ACK. File changes: {block}"
    );
    let prepared = events
        .iter()
        .find_map(|entry| {
            let effect = &entry["event"]["executionEffect"];
            (effect["state"] == "entered"
                && effect["reconciliation"]["kind"] == "project_file_write")
                .then_some(&effect["reconciliation"])
        })
        .expect("durable prepared file reconciliation");
    assert_eq!(prepared["taskId"], task_id);
    assert_eq!(prepared["path"], "synthetic-notes.txt");
    assert_eq!(prepared["basePath"], workspace.to_str().unwrap());
    assert_eq!(prepared["postBytes"], b"updated fixture line\n".len());
    assert_eq!(
        prepared["postDigest"],
        tofu_project::undo_intents_core::blake2b_256_hex(b"updated fixture line\n")
    );
    assert_eq!(block["taskId"], task_id, "{turn}");
    assert_eq!(block["count"], 1, "{block}");
    let file = &block["files"][0];
    assert_eq!(file["path"], "synthetic-notes.txt", "{block}");
    assert_eq!(file["rootPath"], workspace.to_str().unwrap(), "{block}");
    assert_eq!(file["changeId"], prepared["changeId"], "{block}");
    let identity = std::fs::metadata(&workspace).unwrap();
    assert_eq!(
        prepared["rootIdentity"],
        json!([identity.dev(), identity.ino()])
    );
    let session =
        tofu_project::modifications_cmd_core::md5_hex(workspace.to_str().unwrap().as_bytes());
    let journal = root.join("data/project_sessions").join(&session[..12]);
    let records = std::fs::read_dir(journal.join("records"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(records.len(), 1);
    let record: Value =
        serde_json::from_reader(std::fs::File::open(records[0].path()).unwrap()).unwrap();
    assert_eq!(record["taskId"], task_id);
    assert_eq!(record["convId"], conversation);
    assert_eq!(record["changeId"], prepared["changeId"]);
    assert_eq!(record["postImage"]["digest"], prepared["postDigest"]);
    if edit {
        assert!(
            turn["projection"]["toolRounds"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| {
                    row["toolName"] == "edit_file"
                        && row["executionEffect"]["operationId"] == prepared["changeId"]
                        && row["executionEffect"]["recovery"] == "reconcile"
                }),
            "The original edit occurrence must own its publication evidence: {turn}"
        );
    }
    if let Some(listener) = model_inspector {
        let change = prepared["changeId"].as_str().unwrap();
        let expected = inspect_file_effect(&server, token, conversation, turn_id, change);
        assert_eq!(expected["outcome"], "file_published", "{expected}");
        let evidence = records[0].path();
        let before = std::fs::read(&evidence).unwrap();
        verify_model_file_effect(
            listener.try_clone().unwrap(),
            &server,
            token,
            conversation,
            turn_id,
            change,
            Some(expected),
            &client,
            &mut resident,
            &log,
        );
        verify_model_file_effect(
            listener,
            &server,
            token,
            "other-managed-inspection-conversation",
            turn_id,
            change,
            None,
            &client,
            &mut resident,
            &log,
        );
        assert_eq!(std::fs::read(evidence).unwrap(), before);
        assert_eq!(
            std::fs::read(workspace.join("synthetic-notes.txt")).unwrap(),
            b"updated fixture line\n"
        );
        assert_eq!(
            read_turn_record(&client, 1, conversation, turn_id).unwrap(),
            turn
        );
    }
    if confirmation == Confirmation::InspectCommitted {
        let change = prepared["changeId"].as_str().unwrap();
        let read = |server: &RunningServer| {
            inspect_file_effect(server, token, conversation, turn_id, change)
        };
        let result = read(&server);
        assert_eq!(result["outcome"], "file_published", "{result}");
        assert_eq!(result["reason"], "undo_committed", "{result}");
        let competing = tofu_project::file_write_journal::Replacement {
            change_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            root: workspace.to_str().unwrap(),
            root_identity: [identity.dev(), identity.ino()],
            path: "synthetic-notes.txt",
            conversation,
            task: "conversation-attempt:competing-write",
            previous: Some(b"updated fixture line\n"),
            content: b"planned later write",
        }
        .lock(&root.join("data"))
        .unwrap();
        let busy = read(&server);
        assert_eq!(busy["outcome"], "unknown", "{busy}");
        assert_eq!(busy["reason"], "writer_active", "{busy}");
        drop(competing);
        server.child.kill().unwrap();
        server.child.wait().unwrap();
        server = start_api(false);
        let file = workspace.join("synthetic-notes.txt");
        std::fs::write(&file, b"later independent edit\n").unwrap();
        assert_eq!(read(&server), result);
        assert_eq!(std::fs::read(&file).unwrap(), b"later independent edit\n");
        let evidence = records[0].path();
        let withheld = evidence.with_extension("withheld");
        std::fs::rename(&evidence, &withheld).unwrap();
        let missing = read(&server);
        assert_eq!(missing["outcome"], "unknown", "{missing}");
        assert_eq!(missing["reason"], "missing_evidence", "{missing}");
        let mut wrong: Value = serde_json::from_slice(&std::fs::read(&withheld).unwrap()).unwrap();
        wrong["postImage"]["digest"] = json!("0".repeat(64));
        std::fs::write(&evidence, wrong.to_string()).unwrap();
        let mismatch = read(&server);
        assert_eq!(mismatch["outcome"], "unknown", "{mismatch}");
        assert_eq!(mismatch["reason"], "evidence_conflict", "{mismatch}");
        std::fs::remove_file(&evidence).unwrap();
        std::fs::rename(&withheld, evidence).unwrap();
    }
    let undo_endpoint =
        || format!("/api/v4/conversations/{conversation}/turns/{turn_id}/file-changes/undo");
    let post = move |address, endpoint: &str, request: &Value| {
        request_with_body(address, "POST", endpoint, Some(token), &request.to_string())
    };
    if creates {
        assert_eq!(record["existed"], false, "{record}");
        assert!(record["originalContent"].is_null(), "{record}");
        assert_eq!(file["action"], "created", "{block}");
        assert_eq!(block["undoAvailable"], true, "{block}");
        assert_eq!(
            public_file_changes(&server, token, conversation, turn_id)["undoAvailable"],
            true
        );
        let request = json!({
            "commandId":"undo-synthetic-file-creation", "expectedProjectionRevision":turn["projectionRevision"],
        });
        let undone = json_response(&post(server.address, &undo_endpoint(), &request), 200);
        assert_eq!(undone["effect"]["undone"], 1, "{undone}");
        assert_eq!(
            undone["turn"]["projection"]["fileChanges"]["state"],
            "undone"
        );
        assert_eq!(
            public_file_changes(&server, token, conversation, turn_id)["state"],
            "undone"
        );
        assert_eq!(
            std::fs::symlink_metadata(workspace.join("synthetic-notes.txt"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound,
        );
        let local_file = workspace.join("synthetic-notes.txt");
        let task_request = json!({"taskId":task_id,"projectPath":workspace});
        let newer = b"an edit after the settled command\n";
        std::fs::write(&local_file, newer).unwrap();
        let undo_replay = json_response(
            &post(server.address, "/api/v4/project/undo", &task_request),
            200,
        );
        assert_eq!(undo_replay["data"]["idempotentReplay"], true);
        assert_eq!(undo_replay["data"]["undone"], undone["effect"]["undone"]);
        assert_eq!(
            undo_replay["data"]["undoReceipt"],
            undone["effect"]["undoReceipt"]
        );
        assert_eq!(std::fs::read(&local_file).unwrap(), newer);
        std::fs::remove_file(&local_file).unwrap();

        let endpoint =
            format!("/api/v4/conversations/{conversation}/turns/{turn_id}/file-changes/redo");
        let request = json!({
            "commandId":"redo-synthetic-file-creation",
            "expectedProjectionRevision":undone["turn"]["projectionRevision"],
        });
        let redone = json_response(&post(server.address, &endpoint, &request), 200);
        assert_eq!(redone["effect"]["redone"], 1, "{redone}");
        assert_eq!(
            redone["turn"]["projection"]["fileChanges"]["state"],
            "applied"
        );
        assert_eq!(
            std::fs::read(workspace.join("synthetic-notes.txt")).unwrap(),
            b"updated fixture line\n"
        );
        std::fs::write(&local_file, newer).unwrap();
        let redo_replay = json_response(
            &post(server.address, "/api/v4/project/redo", &task_request),
            200,
        );
        assert_eq!(redo_replay["data"]["idempotentReplay"], true);
        assert_eq!(redo_replay["data"]["redone"], redone["effect"]["redone"]);
        assert_eq!(std::fs::read(&local_file).unwrap(), newer);
    }
    if matches!(
        confirmation,
        Confirmation::Undo
            | Confirmation::UndoRestart
            | Confirmation::UndoUpgrade
            | Confirmation::EditUndo
            | Confirmation::Redo
            | Confirmation::RedoRestart
            | Confirmation::RedoUpgrade
    ) {
        let endpoint = undo_endpoint();
        let request = json!({
            "commandId":"undo-synthetic-file-write", "expectedProjectionRevision":turn["projectionRevision"],
        });
        let local_file = workspace.join("synthetic-notes.txt");
        let next_write = |previous| tofu_project::file_write_journal::Replacement {
            change_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            root: workspace.to_str().unwrap(),
            root_identity: [identity.dev(), identity.ino()],
            path: "synthetic-notes.txt",
            conversation,
            task: "conversation-attempt:competing-file-write",
            previous: Some(previous),
            content: b"next planned synthetic write",
        };
        let busy_write = next_write(b"updated fixture line\n")
            .lock(&root.join("data"))
            .unwrap();
        assert_eq!(
            public_file_changes(&server, token, conversation, turn_id)["undoAvailable"],
            true
        );
        let busy = json_response(&post(server.address, &endpoint, &request), 409);
        assert_eq!(busy["code"], "file_history_busy", "{busy}");
        assert_eq!(
            std::fs::read(&local_file).unwrap(),
            b"updated fixture line\n"
        );
        drop(busy_write);
        let mut stale = request.clone();
        stale["expectedProjectionRevision"] =
            json!(turn["projectionRevision"].as_u64().unwrap() - 1);
        let stale = post(server.address, &endpoint, &stale);
        assert!(
            stale.starts_with("HTTP/1.1 409") && stale.contains("stale_projection"),
            "{stale}"
        );
        let foreign = format!(
            "/api/v4/conversations/another-owner-context/turns/{turn_id}/file-changes/undo"
        );
        let foreign = post(server.address, &foreign, &request);
        assert!(foreign.starts_with("HTTP/1.1 404"), "{foreign}");
        let outside = root.join("foreign-file.txt");
        std::fs::write(&outside, b"updated fixture line\n").unwrap();
        let saved_original = workspace.join("saved-synthetic-notes.txt");
        std::fs::rename(&local_file, &saved_original).unwrap();
        std::os::unix::fs::symlink(&outside, &local_file).unwrap();
        let confined = post(server.address, &endpoint, &request);
        assert!(
            confined.starts_with("HTTP/1.1 409") && confined.contains("file_history_image_changed"),
            "{confined}"
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"updated fixture line\n");
        std::fs::remove_file(&local_file).unwrap();
        std::fs::rename(saved_original, &local_file).unwrap();
        std::fs::write(&local_file, b"an unrelated local edit\n").unwrap();
        let changed = post(server.address, &endpoint, &request);
        assert!(
            changed.starts_with("HTTP/1.1 409") && changed.contains("file_history_image_changed"),
            "{changed}"
        );
        assert_eq!(
            std::fs::read(&local_file).unwrap(),
            b"an unrelated local edit\n"
        );
        std::fs::write(&local_file, b"updated fixture line\n").unwrap();

        let restart_before_settlement =
            |server: &mut RunningServer,
             endpoint: &str,
             request: &Value,
             settling_state: &'static str,
             pending_state: &str,
             pending_content: &[u8]| {
                let (arrived, waiting) = mpsc::channel();
                let (release, permit) = mpsc::channel();
                *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
                    operation: "turn.projection.update",
                    kind: Some(settling_state),
                    disconnect: true,
                    arrived,
                    release: permit,
                });
                let mut disconnected = TcpStream::connect(server.address).unwrap();
                let body = request.to_string();
                write!(
                disconnected,
                "POST {endpoint} HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            ).unwrap();
                let command = waiting
                    .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
                    .unwrap()
                    .unwrap();
                assert!(!command.is_empty());
                assert_eq!(std::fs::read(&local_file).unwrap(), pending_content);
                let stored = read_turn_record(&client, 1, conversation, turn_id).unwrap();
                let stored_pending = &stored["projection"]["fileChanges"];
                assert_eq!(stored_pending["state"], pending_state);
                if legacy {
                    assert!(
                        stored_pending["effect"]["resumeRequest"].is_null(),
                        "{stored_pending}"
                    );
                }
                server.child.kill().unwrap();
                server.child.wait().unwrap();
                release.send(()).unwrap();
                drop(disconnected);
                *server = start_api(false);
                let pending = public_file_changes(server, token, conversation, turn_id);
                if legacy {
                    let journal_commands = journal.join("undo-commands-v1");
                    let reservation = std::fs::read_dir(&journal_commands)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| {
                            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                                return false;
                            };
                            name.len() == 37
                                && name.ends_with(".json")
                                && serde_json::from_slice::<Value>(&std::fs::read(path).unwrap())
                                    .is_ok_and(|value| value["pending"] == *stored_pending)
                        })
                        .expect("exact original private reservation");
                    let withheld = journal_commands.join("withheld-reservation");
                    std::fs::rename(&reservation, &withheld).unwrap();
                    assert!(
                        public_file_changes(server, token, conversation, turn_id)["effect"]
                            ["resumeRequest"]
                            .is_null()
                    );
                    let mut different: Value =
                        serde_json::from_slice(&std::fs::read(&withheld).unwrap()).unwrap();
                    different["pending"]["count"] = json!(2);
                    std::fs::write(&reservation, different.to_string()).unwrap();
                    assert!(
                        public_file_changes(server, token, conversation, turn_id)["effect"]
                            ["resumeRequest"]
                            .is_null()
                    );
                    std::fs::remove_file(&reservation).unwrap();
                    std::fs::rename(&withheld, &reservation).unwrap();
                    let still_pending =
                        read_turn_record(&client, 1, conversation, turn_id).unwrap();
                    assert_eq!(still_pending["projection"]["fileChanges"], *stored_pending);
                    assert_eq!(std::fs::read(&local_file).unwrap(), pending_content);
                }
                assert_eq!(pending["state"], pending_state, "{pending}");
                assert_eq!(pending["undoAvailable"], false, "{pending}");
                assert_eq!(pending["effect"]["resumeRequest"], *request, "{pending}");
                if legacy {
                    let get = |path: &str| {
                        json_response(
                            &request_with_body(server.address, "GET", path, Some(token), ""),
                            200,
                        )
                    };
                    let conv_path = format!("/api/v4/conversations/{conversation}");
                    let point = get(&format!("{conv_path}/turns/{turn_id}"));
                    assert_eq!(
                        point["turn"]["projection"]["fileChanges"]["effect"]["resumeRequest"],
                        *request
                    );
                    let snapshot = get(&format!("{conv_path}/sync"));
                    let seq = snapshot["syncSeq"].as_u64().unwrap();
                    let cursor = snapshot["cursor"].as_str().unwrap();
                    let history = get(&format!(
                        "{conv_path}/turns/history?laneId=main&syncSeq={seq}&cursor={cursor}"
                    ));
                    let archived = history["turns"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|turn| turn["turnId"] == turn_id)
                        .unwrap();
                    assert_eq!(
                        archived["projection"]["fileChanges"]["effect"]["resumeRequest"],
                        *request
                    );
                }
                pending["effect"]["resumeRequest"].clone()
            };
        let request = if matches!(
            confirmation,
            Confirmation::UndoRestart | Confirmation::UndoUpgrade
        ) {
            restart_before_settlement(
                &mut server,
                &endpoint,
                &request,
                "undone",
                "undoing",
                b"original fixture line\n",
            )
        } else {
            request
        };
        let restored = json_response(&post(server.address, &endpoint, &request), 200);
        assert_eq!(block["undoAvailable"], true, "{block}");
        assert_eq!(restored["effect"]["undone"], 1, "{restored}");
        assert!(restored["turn"]["projection"]["fileChanges"]["effect"]["resumeRequest"].is_null());
        assert_eq!(
            restored["turn"]["projection"]["fileChanges"]["state"], "undone",
            "{restored}"
        );
        assert_eq!(
            std::fs::read(&local_file).unwrap(),
            b"original fixture line\n"
        );

        if matches!(
            confirmation,
            Confirmation::Redo
                | Confirmation::RedoRestart
                | Confirmation::RedoUpgrade
                | Confirmation::EditUndo
        ) {
            let endpoint =
                format!("/api/v4/conversations/{conversation}/turns/{turn_id}/file-changes/redo");
            let request = json!({
                "commandId":"redo-synthetic-file-write",
                "expectedProjectionRevision":restored["turn"]["projectionRevision"],
            });
            let request = if matches!(
                confirmation,
                Confirmation::RedoRestart | Confirmation::RedoUpgrade
            ) {
                let images = journal.join("undo-commands-v1");
                let witness = images.join(format!(
                    "{}.redo-image.json",
                    prepared["changeId"].as_str().unwrap()
                ));
                let withheld = images.join("withheld-redo-evidence");
                std::fs::rename(&witness, &withheld).unwrap();
                let unavailable = json_response(&post(server.address, &endpoint, &request), 501);
                assert_eq!(unavailable["code"], "file_history_mutation_unsupported");
                assert_eq!(
                    std::fs::read(&local_file).unwrap(),
                    b"original fixture line\n"
                );
                std::fs::rename(&withheld, &witness).unwrap();

                let mut stale = request.clone();
                stale["expectedProjectionRevision"] =
                    json!(restored["turn"]["projectionRevision"].as_u64().unwrap() - 1);
                json_response(&post(server.address, &endpoint, &stale), 409);
                std::fs::write(&local_file, b"edited after undo\n").unwrap();
                let conflict = json_response(&post(server.address, &endpoint, &request), 409);
                assert_eq!(conflict["code"], "file_history_image_changed");
                assert_eq!(std::fs::read(&local_file).unwrap(), b"edited after undo\n");
                std::fs::write(&local_file, b"original fixture line\n").unwrap();
                restart_before_settlement(
                    &mut server,
                    &endpoint,
                    &request,
                    "applied",
                    "redoing",
                    b"updated fixture line\n",
                )
            } else {
                request
            };
            let redone = json_response(&post(server.address, &endpoint, &request), 200);
            assert_eq!(redone["effect"]["redone"], 1, "{redone}");
            assert!(
                redone["turn"]["projection"]["fileChanges"]["effect"]["resumeRequest"].is_null()
            );
            assert_eq!(
                redone["turn"]["projection"]["fileChanges"]["state"], "applied",
                "{redone}"
            );
            assert_eq!(
                std::fs::read(&local_file).unwrap(),
                b"updated fixture line\n"
            );

            std::fs::write(&local_file, b"the next synthetic edit\n").unwrap();
            let busy_write = next_write(b"the next synthetic edit\n")
                .lock(&root.join("data"))
                .unwrap();
            assert_eq!(
                public_file_changes(&server, token, conversation, turn_id)["state"],
                "applied"
            );
            let replay = json_response(&post(server.address, &endpoint, &request), 200);
            drop(busy_write);
            assert_eq!(replay["idempotentReplay"], true, "{replay}");
            assert_eq!(replay["effect"], redone["effect"]);
            let inverse_commands = std::fs::read_dir(journal.join("undo-commands-v1"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|row| row.file_name().to_string_lossy().ends_with(".applied.json"))
                .count();
            assert_eq!(inverse_commands, 2);
            assert_eq!(
                std::fs::read(&local_file).unwrap(),
                b"the next synthetic edit\n"
            );
            if confirmation == Confirmation::Redo {
                let project_undo = "/api/v4/project/undo";
                let project_redo = "/api/v4/project/redo";
                let task_request = json!({"taskId":task_id,"projectPath":workspace});
                let mut elsewhere = task_request.clone();
                elsewhere["convId"] = json!("unrelated-file-history-conversation");
                json_response(&post(server.address, project_undo, &elsewhere), 404);
                elsewhere = task_request.clone();
                elsewhere["projectPath"] = json!(root);
                json_response(&post(server.address, project_undo, &elsewhere), 404);
                let changed =
                    json_response(&post(server.address, project_undo, &task_request), 409);
                assert_eq!(changed["code"], "file_history_image_changed");
                assert_eq!(
                    std::fs::read(&local_file).unwrap(),
                    b"the next synthetic edit\n"
                );
                std::fs::write(&local_file, b"updated fixture line\n").unwrap();

                let undo = json_response(&post(server.address, project_undo, &task_request), 200);
                assert_eq!(undo["data"]["undone"], 1, "{undo}");
                assert_eq!(undo["data"]["idempotentReplay"], false, "{undo}");
                assert_eq!(
                    std::fs::read(&local_file).unwrap(),
                    b"original fixture line\n"
                );
                let retry = json_response(&post(server.address, project_undo, &task_request), 200);
                assert_eq!(retry["data"]["idempotentReplay"], true, "{retry}");

                let redo = json_response(&post(server.address, project_redo, &task_request), 200);
                assert_eq!(redo["data"]["redone"], 1, "{redo}");
                assert_eq!(redo["data"]["idempotentReplay"], false, "{redo}");
                assert_eq!(
                    std::fs::read(&local_file).unwrap(),
                    b"updated fixture line\n"
                );
                let retry = json_response(&post(server.address, project_redo, &task_request), 200);
                assert_eq!(retry["data"]["idempotentReplay"], true, "{retry}");
            }
            return;
        }

        // A retry should return the historical outcome without touching a later edit.
        std::fs::write(&local_file, b"later synthetic user edit\n").unwrap();
        let busy_write = next_write(b"later synthetic user edit\n")
            .lock(&root.join("data"))
            .unwrap();
        assert_eq!(
            public_file_changes(&server, token, conversation, turn_id)["state"],
            "undone"
        );
        let stale_quote = json_response(
            &post(
                server.address,
                &endpoint,
                &json!({
                    "commandId": request["commandId"],
                    "expectedProjectionRevision": restored["turn"]["projectionRevision"],
                }),
            ),
            409,
        );
        assert_eq!(stale_quote["code"], "file_history_busy", "{stale_quote}");
        let replay = json_response(&post(server.address, &endpoint, &request), 200);
        drop(busy_write);
        assert_eq!(replay["idempotentReplay"], true, "{replay}");
        assert_eq!(replay["effect"], restored["effect"], "{replay}");
        assert_eq!(
            std::fs::read(&local_file).unwrap(),
            b"later synthetic user edit\n"
        );
        let committed = std::fs::read_dir(journal.join("undo-commands-v1"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|row| row.file_name().to_string_lossy().ends_with(".applied.json"))
            .count();
        assert_eq!(committed, 1);
    }
    if lose_ack {
        let seen = authority.seen.lock().unwrap();
        let commands = seen
            .iter()
            .filter(|(operation, payload)| {
                operation == "turn.event.record"
                    && payload["task_event"]["event"]["executionEffect"]["state"] == "entered"
                    && payload["task_event"]["event"]["executionEffect"]["reconciliation"]
                        == *prepared
            })
            .collect::<Vec<_>>();
        assert_eq!(
            commands.len(),
            2,
            "Exact confirmation requests: {commands:?}"
        );
        assert_eq!(commands[0], commands[1]);
    }
    assert!(std::fs::read_dir(journal.join("write-intents-v1"))
        .unwrap()
        .next()
        .is_none());
}

fn relay_native_authority(address: SocketAddr, drop_commit_ack: bool) -> FakeAuthority {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pause = Arc::new(Mutex::new(None));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stopping = Arc::new(AtomicBool::new(false));
    let lost_ack = Arc::new(AtomicBool::new(false));
    let accept = {
        let pause = pause.clone();
        let seen = seen.clone();
        let stopping = stopping.clone();
        thread::spawn(move || {
            for socket in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                let Ok(socket) = socket else { break };
                let pause = pause.clone();
                let seen = seen.clone();
                let lost_ack = lost_ack.clone();
                thread::spawn(move || {
                    let mut upstream = TcpStream::connect(address).unwrap();
                    let mut upstream_read = BufReader::new(upstream.try_clone().unwrap());
                    let mut downstream = socket.try_clone().unwrap();
                    let lose_reply = Arc::new(Mutex::new(None));
                    let replies = {
                        let lose_reply = lose_reply.clone();
                        let lost_ack = lost_ack.clone();
                        let seen = seen.clone();
                        thread::spawn(move || {
                            while let Ok(message) = read_frame(&mut upstream_read) {
                                if let Message::Response(response) = &message {
                                    if *lose_reply.lock().unwrap() == Some(response.correlation_id)
                                    {
                                        let payload: Value =
                                            serde_json::from_slice(&response.payload)
                                                .unwrap_or_default();
                                        seen.lock().unwrap().push(("project_file_write.ack".into(),json!({
                                            "reply":{"status":response.status,"errorCode":response.error_code,
                                                "error":response.error_message,"result":payload}
                                        })));
                                    }
                                    if response.status == 0
                                        && *lose_reply.lock().unwrap()
                                            == Some(response.correlation_id)
                                        && !lost_ack.swap(true, Ordering::AcqRel)
                                    {
                                        break;
                                    }
                                }
                                if write_frame(&mut downstream, &message).is_err() {
                                    break;
                                }
                            }
                            let _ = downstream.shutdown(Shutdown::Both);
                        })
                    };
                    let mut reader = BufReader::new(socket);
                    while let Ok(message) = read_frame(&mut reader) {
                        if let Message::Request(request) = &message {
                            let payload: Value = serde_json::from_slice(&request.payload).unwrap();
                            if drop_commit_ack
                                && request.operation == "turn.event.record"
                                && payload["task_event"]["event"]["executionEffect"]["state"]
                                    == "entered"
                                && payload["task_event"]["event"]["executionEffect"]
                                    ["reconciliation"]["kind"]
                                    == "project_file_write"
                            {
                                *lose_reply.lock().unwrap() = Some(request.correlation_id);
                            }
                            seen.lock()
                                .unwrap()
                                .push((request.operation.clone(), payload.clone()));
                            if pause_before_command(
                                &pause,
                                &request.operation,
                                &payload,
                                request.command_id.clone(),
                            ) {
                                break;
                            }
                        }
                        if write_frame(&mut upstream, &message).is_err() {
                            break;
                        }
                    }
                    let _ = upstream.shutdown(Shutdown::Both);
                    replies.join().unwrap();
                });
            }
        })
    };
    FakeAuthority {
        port,
        seen,
        pause,
        listener: Some((stopping, accept)),
    }
}

fn public_file_changes(
    server: &RunningServer,
    token: &str,
    conversation: &str,
    turn_id: &str,
) -> Value {
    let path = format!("/api/v4/conversations/{conversation}/sync");
    let response = request_with_body(server.address, "GET", &path, Some(token), "");
    let snapshot = json_response(&response, 200);
    let turn = snapshot["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["turnId"] == turn_id)
        .unwrap_or_else(|| panic!("Missing Turn {turn_id} in snapshot: {snapshot}"));
    turn["projection"]["fileChanges"].clone()
}

fn inspect_file_effect(
    server: &RunningServer,
    token: &str,
    conversation: &str,
    turn_id: &str,
    operation: &str,
) -> Value {
    let endpoint =
        format!("/api/v4/conversations/{conversation}/turns/{turn_id}/tool-effects/{operation}",);
    let request = |scope| {
        request_with_body(
            server.address,
            "GET",
            &format!("{endpoint}?ownerScope={scope}"),
            Some(token),
            "",
        )
    };
    let outside_scope = request("000000000000000000000000");
    assert!(outside_scope.starts_with("HTTP/1.1 404"), "{outside_scope}");
    // BLAKE2s owner-scope binding of user 1 and this fixed fixture conversation.
    let response = request("97cbc6eb39dbfa540d58fd97");
    let result = json_response(&response, 200);
    assert_eq!(
        result["contract"],
        "tofu.conversation-sync.tool-effect-inspection/v1"
    );
    assert_eq!(result["conversationId"], conversation);
    assert_eq!(result["turnId"], turn_id);
    assert_eq!(result["operationId"], operation);
    assert!(response
        .to_ascii_lowercase()
        .contains("cache-control: private, no-store"));
    result
}

fn verify_model_file_effect(
    listener: TcpListener,
    server: &RunningServer,
    token: &str,
    conversation: &str,
    source_turn: &str,
    operation: &str,
    expected: Option<Value>,
    client: &tofu_storage_client::StorageV2Client,
    resident: &mut RunningServer,
    log: &Path,
) {
    let normal = json!({"operation_id":operation,"turn_id":source_turn});
    let default_turn = json!({"operation_id":operation});
    let with_path =
        json!({"operation_id":operation,"turn_id":source_turn,"path":"outside-probe.txt"});
    let provider = thread::spawn(move || {
        let receive = || {
            let (wire, _) = listener.accept().unwrap();
            wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(wire);
            let request = read_request(&mut wire);
            (wire, request)
        };
        let (mut wire, request) = receive();
        let eager_schema = request["tools"].as_array().and_then(|tools| {
            tools
                .iter()
                .find(|tool| tool["function"]["name"] == "inspect_tool_effect")
                .map(|tool| tool["function"]["parameters"].clone())
        });
        let parameters = if let Some(params) = eager_schema {
            Some(params)
        } else {
            let has_gateway = request["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|t| t["function"]["name"] == "search_tools")
                    && tools.iter().any(|t| t["function"]["name"] == "execute")
            });
            if !has_gateway {
                send(
                    &mut wire,
                    json!({"content":"The inspection tool is unavailable."}),
                    "stop",
                );
                return (None, Value::Null);
            }
            send(
                &mut wire,
                json!({"tool_calls":[{
                    "index":0,"id":"search-inspect-effect","type":"function",
                    "function":{"name":"search_tools","arguments":"{\"query\":\"inspect_tool_effect\"}"}
                }]}),
                "tool_calls",
            );
            let (next_wire, after_search) = receive();
            wire = next_wire;
            after_search["messages"]
                .as_array()
                .and_then(|msgs| {
                    msgs.iter().find(|m| {
                        m["role"] == "tool" && m["tool_call_id"] == "search-inspect-effect"
                    })
                })
                .and_then(|m| m["content"].as_str())
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|doc| {
                    doc["items"]
                        .as_array()?
                        .iter()
                        .find(|item| item["name"] == "inspect_tool_effect")
                        .and_then(|item| item.get("arguments_schema").cloned())
                })
        };
        let Some(parameters) = parameters else {
            send(
                &mut wire,
                json!({"content":"The inspection tool is unavailable."}),
                "stop",
            );
            return (None, Value::Null);
        };
        let calls = [
            ("inspect-exact", normal),
            ("inspect-path", with_path),
            ("inspect-current", default_turn),
        ];
        let tool_calls = calls
            .into_iter()
            .enumerate()
            .map(|(index, (id, arguments))| {
                json!({"index":index,"id":id,"type":"function","function":{
                    "name":"inspect_tool_effect","arguments":arguments.to_string(),
                }})
            })
            .collect::<Vec<_>>();
        send(&mut wire, json!({"tool_calls":tool_calls}), "tool_calls");
        let (mut wire, returned) = receive();
        send(
            &mut wire,
            json!({"content":"File publication evidence checked.\n[END_TURN: done]"}),
            "stop",
        );
        (Some(parameters), returned)
    });
    let request = json!({
        "commandId":format!("inspect-file-publication-{conversation}"),
        "message":"Check the prior file publication evidence.",
        "conversation":{"allowCreate":true,"title":"Inspect file effect"},
        "config":{"model":"fixture"},
    });
    let response = request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/conversations/{conversation}/turns"),
        Some(token),
        &request.to_string(),
    );
    let accepted = json_response(&response, 200);
    let attempt = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
    wait_for_resident_attempt(client, attempt, resident, log);
    let (parameters, returned) = provider.join().unwrap();
    let parameters =
        parameters.expect("registered inspect_tool_effect on an ordinary managed Turn");
    assert_eq!(parameters["required"], json!(["operation_id"]));
    assert_eq!(parameters["additionalProperties"], false);
    assert_eq!(
        parameters["properties"]["operation_id"]["pattern"],
        "^[a-f0-9]{32}$"
    );
    assert!(parameters["properties"]["path"].is_null());
    let response = |id| {
        returned["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .unwrap_or_else(|| panic!("Missing result for {id}: {returned}"))["content"]
            .as_str()
            .unwrap()
    };
    let actual = response("inspect-exact");
    if let Some(expected) = expected {
        assert_eq!(serde_json::from_str::<Value>(actual).unwrap(), expected);
    } else {
        assert!(actual.contains("Tool occurrence not found"), "{actual}");
        assert!(!actual.contains("file_published"), "{actual}");
    }
    let default = response("inspect-current");
    assert!(default.contains("Tool occurrence not found"), "{default}");
    let malformed = response("inspect-path");
    assert!(malformed.contains("path"), "{malformed}");
    assert!(!malformed.contains("file_published"), "{malformed}");
    assert!(!malformed.contains("file_not_published"), "{malformed}");
}
