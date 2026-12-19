//! A live Worker publishes one exact report through the real storage transports.
#![cfg(target_os = "linux")]

use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority};
use super::*;
use sha2::{Digest, Sha256};
use tofu_db::coordinator_report::{
    self, Publication, ReportRequest, ReportScope, WorkerClaim, ATTEMPT_SCOPE,
    PUBLICATION_CAPABILITY, PUBLISH_OPERATION,
};
use tofu_db::router_report_notice::{Reservation, JOB_KIND};
use tofu_storage_client::{StorageObserver, StorageV2Client};

const CONVERSATION: &str = "coordinator-report-authority";
const PROJECT: &str = "/project/coordinator-report-authority";
const BINDINGS: &str = "project.coordination.binding.v1";

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn report_command(
    client: &StorageV2Client,
    report: &Publication,
) -> Result<Value, tofu_storage_client::StorageError> {
    client.command(
        PUBLISH_OPERATION,
        serde_json::to_value(report).unwrap().as_object(),
        Some(&report.command_id(digest)),
        None,
    )
}

fn sql_connection(root: &Path, sql: &Sidecar) -> StorageV2Client {
    connect_authority(
        root,
        &json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    )
}

#[test]
fn sqlite_coordinator_report_publishes_exact_turn_head_and_retry() {
    let root = scratch("sqlite-coordinator-report-authority");
    let sql = Sidecar::start(&root);
    let client = sql_connection(&root, &sql);
    let evidence = verify(&client, |op, body, id| sql.seed(op, body, id), Some(&sql));
    drop(client);
    drop(sql);
    let reopened = Sidecar::start(&root);
    evidence.verify_after_restart(&sql_connection(&root, &reopened));
}

#[test]
fn tofudb_coordinator_report_publishes_exact_turn_head_and_retry() {
    let root = scratch("tofudb-coordinator-report-authority");
    let authority = start_native_authority(&root, false);
    let (_, client) = connect(&root, &authority);
    let evidence = verify(
        &client,
        |op, body, id| {
            client
                .command(op, body.as_object(), Some(id), None)
                .unwrap()
        },
        None,
    );
    drop(client);
    drop(authority);
    let reopened = serve_native_authority_for_owner(&root, 1, false);
    let (_, client) = connect(&root, &reopened);
    evidence.verify_after_restart(&client);
}

#[test]
fn sqlite_report_resolves_router_destination_from_binding_without_config_key() {
    let root = scratch("sqlite-report-router-binding");
    let sql = Sidecar::start(&root);
    let client = sql_connection(&root, &sql);
    verify_router_binding_resolution(&client, |op, body, id| sql.seed(op, body, id), Value::Null);
}

#[test]
fn tofudb_report_resolves_router_destination_from_binding_without_config_key() {
    let root = scratch("tofudb-report-router-binding");
    let authority = start_native_authority(&root, false);
    let (_, client) = connect(&root, &authority);
    verify_router_binding_resolution(
        &client,
        |op, body, id| {
            client
                .command(op, body.as_object(), Some(id), None)
                .unwrap()
        },
        json!("1"),
    );
}

fn verify_router_binding_resolution(
    client: &StorageV2Client,
    seed: impl Fn(&str, Value, &str) -> Value,
    tenant_id: Value,
) {
    let source_conv = "relay-source";
    let router_conv = "relay-router";
    let source_path = "/project/relay-source";
    let router_path = "/relay-root/router/1";
    let scope = ReportScope {
        owner: 1,
        project_path: source_path.into(),
        coordinator_id: source_conv.into(),
        binding_revision: 1,
    };
    let router_scope = ReportScope {
        owner: 1,
        project_path: router_path.into(),
        coordinator_id: router_conv.into(),
        binding_revision: 1,
    };
    for (conv, path, settings) in [
        (
            source_conv,
            source_path,
            json!({"projectPath": source_path}),
        ),
        (
            router_conv,
            router_path,
            json!({"projectPath": router_path, "_globalRouter": true, "sessionRole": "global_router_l0"}),
        ),
    ] {
        seed(
            "conversation.create",
            json!({"conv_id": conv, "user_id": 1, "settings": settings}),
            &format!("{conv}-create"),
        );
        seed(
            "record.put",
            json!({
                "namespace": BINDINGS,
                "key": format!("1:{}", digest(path)),
                "expected_version": 0,
                "user_id": 1,
                "value": {"user_id": 1, "projectPath": path, "conversationId": conv},
            }),
            &format!("{conv}-binding"),
        );
    }
    let principal = json!({
        "kind": "user",
        "subject_id": "relay-binding-owner",
        "owner_user_id": 1,
        "tenant_id": tenant_id,
        "scopes": [],
    });
    let pair = seed(
        "turn.create_pair",
        json!({
            "conversation_id": source_conv,
            "user_id": 1,
            "command_id": "relay-binding-pair",
            "input_projection": {"content": "Publish a report."},
            "dispatch_mode": "conversation_executor",
            "dispatch_worker": true,
            "dispatch_principal": principal,
            "config": {
                "model": "fixture",
                ATTEMPT_SCOPE: scope,
                "_conversationExecutionIdentity": {"version": 1, "attended": true, "principal": principal},
            },
        }),
        "relay-binding-pair",
    );
    let attempt = &pair["attempt"];
    let report = Publication {
        scope,
        request: ReportRequest {
            kind: "progress".into(),
            title: "Relay without config key".into(),
            message: "Authoritative binding resolution".into(),
            idempotency_key: "binding-resolution".into(),
        },
        turn_id: pair["turn"]["turnId"].as_str().unwrap().to_owned(),
        attempt_id: attempt["attemptId"].as_str().unwrap().to_owned(),
        task_id: attempt["taskId"].as_str().unwrap().to_owned(),
        worker_claim: WorkerClaim {
            worker_id: "relay-binding-worker".into(),
            fencing_token: 1,
        },
        files: Vec::new(),
    };
    let job = seed(
        "worker_job.claim_next",
        json!({
            "user_id": 1,
            "task_kinds": ["conversation-attempt"],
            "worker_id": report.worker_claim.worker_id,
            "lease_ms": 60000,
            "now_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        }),
        "relay-binding-claim",
    );
    seed(
        "turn.attempt.start",
        json!({
            "user_id": 1,
            "attempt_id": report.attempt_id,
            "task_id": report.task_id,
            "worker_claim": report.worker_claim,
        }),
        "relay-binding-start",
    );
    let published = report_command(client, &report).unwrap();
    let report_turn_id = report.report_turn_id(digest);
    assert_eq!(published["turnId"], report_turn_id);
    let expected = Reservation::from_destination(&report.scope, &report_turn_id, router_scope)
        .unwrap()
        .task_id(digest);
    let notice_job = seed(
        "worker_job.claim_next",
        json!({
            "user_id": 1,
            "task_kinds": [JOB_KIND],
            "worker_id": "relay-binding-router-worker",
            "lease_ms": 60000,
            "now_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        }),
        "relay-binding-notice-claim",
    );
    assert_eq!(notice_job["taskId"], expected, "{notice_job}");
    assert_eq!(notice_job["taskKind"], JOB_KIND, "{notice_job}");
    assert_eq!(job["taskId"], report.task_id);

    // A bound Router binding that cannot produce a valid destination is an
    // observable typed refusal instead of a silent drop.
    seed(
        "conversation.settings.update",
        json!({
            "conv_id": router_conv,
            "user_id": 1,
            "updates": {"projectPath": router_path, "_globalRouter": true, "archived": true},
        }),
        "relay-router-archive",
    );
    let mut unavailable = report.clone();
    unavailable.request.idempotency_key = "binding-unavailable".into();
    assert_eq!(
        report_command(client, &unavailable).unwrap_err().code,
        "database_conflict",
    );
    // A malformed Router binding (missing destination conversation) is also a
    // typed integrity refusal.
    seed(
        "record.put",
        json!({
            "namespace": BINDINGS,
            "key": format!("1:{}", digest(router_path)),
            "expected_version": 1,
            "user_id": 1,
            "value": {"user_id": 1, "projectPath": router_path},
        }),
        "relay-router-missing-conversation",
    );
    let mut missing = report.clone();
    missing.request.idempotency_key = "binding-missing-destination".into();
    assert_eq!(
        report_command(client, &missing).unwrap_err().code,
        "database_integrity",
    );
}

fn read_head(client: &StorageV2Client) -> Value {
    client
        .query(
            "record.get",
            json!({
                "namespace":coordinator_report::head_namespace(),
                "key":coordinator_report::head_key(1, PROJECT, digest),"user_id":1,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()
}

fn read_turn(client: &StorageV2Client, report: &Publication) -> Value {
    client
        .query(
            "turn.get",
            json!({
                "conversation_id":CONVERSATION,"user_id":1,"turn_id":report.report_turn_id(digest),
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()
}

struct Evidence {
    report: Publication,
    receipt: Value,
    turn: Value,
    head: Value,
    attached_report: Value,
    attached_receipt: Value,
}

#[derive(Default)]
struct Notices(Mutex<Vec<Value>>);

impl StorageObserver for Notices {
    fn committed_events(&self, events: &[Value]) {
        self.0.lock().unwrap().extend_from_slice(events);
    }
}

impl Evidence {
    fn verify_after_restart(self, client: &StorageV2Client) {
        assert_eq!(read_head(client), self.head);
        assert_eq!(read_turn(client, &self.report), self.turn);
        assert_eq!(report_command(client, &self.report).unwrap(), self.receipt);
        let replay = client
            .command(
                PUBLISH_OPERATION,
                self.attached_report.as_object(),
                Some("attached-report-success"),
                None,
            )
            .unwrap();
        assert_eq!(replay, self.attached_receipt);
        let stale = client
            .command(
                PUBLISH_OPERATION,
                self.attached_report.as_object(),
                Some("attached-report-stale-worker"),
                None,
            )
            .unwrap_err();
        assert_eq!(stale.code, "database_conflict");
        let rows = read_report_artifacts(client);
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(read_head(client), self.head);
    }
}

fn report_attachment(path: &str, content: &str) -> Value {
    json!({
        "path":path, "format":"markdown", "content":content,
        "info":{"version":1,"kind":"document","filename":path,"mime":"text/markdown",
            "sizeBytes":content.len(),"sha256":digest(content),"scriptRisk":false},
    })
}

fn pdf_attachment() -> Value {
    const CONTENT: &str = "%PDF-1.4\n";
    let envelope = json!({
        "data":"JVBERi0xLjQK","encoding":"base64","kind":"response_file","version":1,
    });
    json!({
        "path":"decision.pdf", "format":"file", "content":envelope.to_string(),
        "info":{"version":1,"kind":"attachment","filename":"decision.pdf","mime":"application/pdf",
            "sizeBytes":CONTENT.len(),"sha256":digest(CONTENT),"scriptRisk":false},
    })
}

fn read_report_artifacts(client: &StorageV2Client) -> Value {
    client
        .query(
            "artifact.list",
            json!({"user_id":1,"conv_id":CONVERSATION}).as_object(),
            None,
            None,
        )
        .unwrap()
}

fn verify(
    client: &StorageV2Client,
    seed: impl Fn(&str, Value, &str) -> Value,
    sql: Option<&Sidecar>,
) -> Evidence {
    assert_eq!(client.health(None)[PUBLICATION_CAPABILITY], 1);
    let scope = ReportScope {
        owner: 1,
        project_path: PROJECT.into(),
        coordinator_id: CONVERSATION.into(),
        binding_revision: 1,
    };
    let binding_key = format!("1:{}", digest(PROJECT));
    let binding =
        json!({"user_id":1,"projectPath":PROJECT,"conversationId":CONVERSATION,"revision":1});
    let put_binding = |version, id| {
        seed(
            "record.put",
            json!({
                "namespace":BINDINGS,"key":binding_key,"expected_version":version,"value":binding,"user_id":1,
            }),
            id,
        )
    };
    seed(
        "conversation.create",
        json!({
            "conv_id":CONVERSATION,"user_id":1,"settings":{"projectPath":PROJECT},
        }),
        "report-conversation",
    );
    put_binding(0, "report-binding");
    let principal = json!({
        "kind":"user", "subject_id":"coordinator-report-fixture-owner", "owner_user_id":1,
        "tenant_id":if sql.is_some() { Value::Null } else { json!("1") }, "scopes":[],
    });
    let pair = seed(
        "turn.create_pair",
        json!({
            "conversation_id":CONVERSATION,"user_id":1,"command_id":"report-seed-pair",
            "input_projection":{"content":"Please post the project status."},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "dispatch_principal":principal,
            "config":{
                "model":"fixture", ATTEMPT_SCOPE:scope,
                "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal},
            },
        }),
        "report-seed-pair",
    );
    let attempt = &pair["attempt"];
    let report = Publication {
        scope,
        request: ReportRequest {
            kind: "progress".into(),
            title: "Real status".into(),
            message: "Verified work".into(),
            idempotency_key: "one-publication".into(),
        },
        turn_id: pair["turn"]["turnId"].as_str().unwrap().to_owned(),
        attempt_id: attempt["attemptId"].as_str().unwrap().to_owned(),
        task_id: attempt["taskId"].as_str().unwrap().to_owned(),
        worker_claim: WorkerClaim {
            worker_id: "coordinator-report-worker".into(),
            fencing_token: 1,
        },
        files: Vec::new(),
    };
    let job = seed(
        "worker_job.claim_next",
        json!({
            "user_id":1,"task_kinds":["conversation-attempt"],"worker_id":report.worker_claim.worker_id,
            "lease_ms":60000,
            "now_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64,
        }),
        "report-claim",
    );
    assert_eq!(job["taskId"], report.task_id, "{job}");
    assert_eq!(
        job["fencingToken"], report.worker_claim.fencing_token,
        "{job}"
    );
    let code = |publication: &Publication| report_command(client, publication).unwrap_err().code;
    assert_eq!(
        code(&report),
        "database_conflict",
        "a leased queued Turn is not yet running"
    );
    seed(
        "turn.attempt.start",
        json!({
            "user_id":1,"attempt_id":report.attempt_id,"task_id":report.task_id,"worker_claim":report.worker_claim,
        }),
        "report-start",
    );
    let mut foreign = report.clone();
    foreign.scope.owner = 2;
    assert_eq!(code(&foreign), "database_forbidden");
    let mut fence = report.clone();
    fence.worker_claim.fencing_token += 1;
    assert_eq!(code(&fence), "database_conflict");
    let mut wrong_turn = report.clone();
    wrong_turn.turn_id = "unrelated-turn".into();
    assert_eq!(code(&wrong_turn), "database_conflict");

    let head_key = coordinator_report::head_key(1, PROJECT, digest);
    let head = || read_head(client);
    let turn = |report: &Publication| read_turn(client, report);
    assert_eq!(head(), Value::Null);
    assert_eq!(turn(&report), Value::Null);
    let notices = Arc::new(Notices::default());
    client.set_observer(notices.clone());
    if let Some(sql) = sql {
        sql.execute_fixture_sql(
            "CREATE TRIGGER reject_report_head BEFORE INSERT ON storage_records
             WHEN NEW.namespace='project.coordinator.reports.v1'
             BEGIN SELECT RAISE(ABORT, 'fixture rejects Coordinator report head'); END;",
        );
        assert!(report_command(client, &report).is_err());
        assert_eq!(head(), Value::Null);
        assert_eq!(
            turn(&report),
            Value::Null,
            "a failed attention head write rolled back the append"
        );
        assert!(
            notices.0.lock().unwrap().is_empty(),
            "failed report emitted a commit notice"
        );
        sql.execute_fixture_sql("DROP TRIGGER reject_report_head");
    }
    let published = report_command(client, &report).unwrap();
    assert_eq!(published, report.receipt(&report.report_turn_id(digest)));
    let first_turn = turn(&report);
    assert_eq!(first_turn["parentTurnId"], report.turn_id);
    assert_eq!(
        first_turn["projection"]["content"],
        "Real status\n\nVerified work"
    );
    let first = head();
    assert_eq!(first["version"], 1);
    assert_eq!(
        first["value"]["latest"],
        report
            .pointer(&first_turn, &report.report_turn_id(digest))
            .unwrap()
    );
    assert_eq!(report_command(client, &report).unwrap(), published);
    let published_notices = notices.0.lock().unwrap();
    assert_eq!(
        published_notices.len(),
        1,
        "receipt replay emitted an extra commit notice"
    );
    assert_eq!(
        published_notices[0]["event"]["conversationId"],
        CONVERSATION
    );
    drop(published_notices);
    assert_eq!(head(), first);
    let mut changed = report.clone();
    changed.request.message = "Other bytes".into();
    assert_eq!(code(&changed), "database_conflict");
    assert_eq!(turn(&report), first_turn);
    assert_eq!(head(), first);
    let mut read_value = first["value"].clone();
    read_value["readOrdinal"] = read_value["latest"]["ordinal"].clone();
    seed(
        "record.put",
        json!({
            "namespace":coordinator_report::head_namespace(),"key":head_key,
            "expected_version":1,"value":read_value,"user_id":1,
        }),
        "report-read",
    );
    let mut second = report.clone();
    second.request.idempotency_key = "next-publication".into();
    second.request.kind = "decision".into();
    let second_receipt = report_command(client, &second).unwrap();
    assert_ne!(published["turnId"], second_receipt["turnId"]);
    let second_head = head();
    assert_eq!(second_head["version"], 3);
    assert_eq!(
        second_head["value"]["readOrdinal"],
        read_value["readOrdinal"]
    );
    assert_eq!(
        second_head["value"]["latest"]["turnId"],
        second_receipt["turnId"]
    );
    assert_eq!(
        client
            .command(
                PUBLISH_OPERATION,
                serde_json::to_value(&report).unwrap().as_object(),
                Some("report-repeat-without-outer-receipt"),
                None
            )
            .unwrap(),
        published,
    );
    assert_eq!(head(), second_head);
    let write_head = |version, value: &Value, id| {
        seed(
            "record.put",
            json!({
                "namespace":coordinator_report::head_namespace(),"key":head_key,"expected_version":version,
                "value":value,"user_id":1,
            }),
            id,
        )
    };
    let mut impossible = second_head["value"].clone();
    impossible["scope"]["bindingRevision"] = json!(8);
    let inconsistent = write_head(3, &impossible, "report-inconsistent-attention");
    let mut third = report.clone();
    third.request.idempotency_key = "rolled-back-report".into();
    let mut attached_report = serde_json::to_value(&third).unwrap();
    attached_report["files"] = json!([
        report_attachment("findings.md", "# Findings\nVerified evidence"),
        pdf_attachment(),
    ]);
    assert_eq!(
        client
            .command(
                PUBLISH_OPERATION,
                attached_report.as_object(),
                Some("attached-report-fault"),
                None
            )
            .unwrap_err()
            .code,
        "database_integrity",
    );
    assert_eq!(
        turn(&third),
        Value::Null,
        "an invalid attention witness rolled back the staged append"
    );
    assert_eq!(
        read_report_artifacts(client),
        json!([]),
        "failed report leaked an artifact"
    );
    assert_eq!(head()["version"], inconsistent["version"]);
    let restored = write_head(4, &second_head["value"], "report-restore-attention");
    let second_head = head();
    assert_eq!(second_head["version"], restored["version"]);
    let mut forged_file = attached_report.clone();
    forged_file["files"][1]["info"]["sha256"] = json!("0".repeat(64));
    assert!(client
        .command(
            PUBLISH_OPERATION,
            forged_file.as_object(),
            Some("attached-report-forged-digest"),
            None,
        )
        .is_err());
    assert_eq!(head(), second_head);
    assert_eq!(turn(&third), Value::Null);
    assert_eq!(read_report_artifacts(client), json!([]));
    let attached_receipt = client
        .command(
            PUBLISH_OPERATION,
            attached_report.as_object(),
            Some("attached-report-success"),
            None,
        )
        .unwrap();
    assert_eq!(attached_receipt["published"], true);
    assert_eq!(attached_receipt["turnId"], third.report_turn_id(digest));
    let files = attached_receipt["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let artifacts = read_report_artifacts(client);
    let artifacts = artifacts.as_array().unwrap();
    assert_eq!(artifacts.len(), 2);
    for (file, (filename, kind)) in files
        .iter()
        .zip([("findings.md", "document"), ("decision.pdf", "file")])
    {
        assert_eq!(file["filename"], filename);
        assert_eq!(file["kind"], kind);
        assert!(artifacts
            .iter()
            .any(|artifact| artifact["id"] == file["artifactId"]));
    }
    let attached_head = head();
    assert_eq!(
        client
            .command(
                PUBLISH_OPERATION,
                attached_report.as_object(),
                Some("attached-report-replay-without-outer-receipt"),
                None,
            )
            .unwrap(),
        attached_receipt,
    );
    let mut reordered_metadata = attached_report.clone();
    let info = reordered_metadata["files"][1]["info"]
        .as_object_mut()
        .unwrap();
    let mut entries: Vec<_> = std::mem::take(info).into_iter().collect();
    entries.reverse();
    info.extend(entries);
    assert_eq!(
        client
            .command(
                PUBLISH_OPERATION,
                reordered_metadata.as_object(),
                Some("attached-report-reordered-metadata"),
                None,
            )
            .unwrap(),
        attached_receipt,
    );
    let mut changed_files = attached_report.clone();
    changed_files["files"][0] = report_attachment("findings.md", "# Replacement");
    assert_eq!(
        client
            .command(
                PUBLISH_OPERATION,
                changed_files.as_object(),
                Some("attached-report-changed"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict",
    );
    assert_eq!(head(), attached_head);
    assert_eq!(read_report_artifacts(client).as_array().unwrap().len(), 2);
    // The envelope revision is authoritative even if an old projected field
    // still contains the previous value.
    put_binding(1, "report-binding-replaced");
    let mut stale = report.clone();
    stale.request.idempotency_key = "stale-publication".into();
    assert_eq!(code(&stale), "database_conflict");
    assert_eq!(turn(&stale), Value::Null);
    assert_eq!(head(), attached_head);
    Evidence {
        report,
        receipt: published,
        turn: first_turn,
        head: attached_head,
        attached_report,
        attached_receipt,
    }
}
