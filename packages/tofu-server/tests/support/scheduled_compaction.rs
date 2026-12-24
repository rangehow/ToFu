use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const NAMESPACE: &str = "conversation.working_view_compaction.v1";

#[test]
fn owned_worker_can_cancel_scheduled_compaction_over_http() {
    cancel_scheduled_compaction(false);
}

#[test]
fn sqlite_owned_worker_can_cancel_scheduled_compaction_over_http() {
    cancel_scheduled_compaction(true);
}

fn cancel_scheduled_compaction(sqlite: bool) {
    let directory = scratch(if sqlite {
        "sqlite-active-compaction"
    } else {
        "tofu-active-compaction"
    });
    let owner = 2u64;
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&directory));
    let tofu = (!sqlite).then(|| {
        let database = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
        ));
        authority_with_owner(Some(database), owner)
    });
    let authority = sidecar
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(tofu.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
               "port":authority.port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1})
    };
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        owner,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let seed = |operation: &str, payload: Value, command: &str| {
        if let Some(sidecar) = &sidecar {
            sidecar.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let read = |operation: &str, payload: Value| {
        if let Some(sidecar) = &sidecar {
            sidecar.query_fixture(operation, payload)
        } else {
            client
                .query(operation, payload.as_object(), None, None)
                .unwrap()
        }
    };
    let token = "tofu_live_active_compact_owner";
    let wallet = "scheduled-compact-owner";
    let account = seed(
        "tenant.user.create",
        json!({
            "user_id": wallet, "email": "scheduled-compact@example.test", "password_hash": "fixture",
            "display_name": "Scheduled compaction", "role": "user", "created_at": 100,
        }),
        "create-compaction-owner",
    );
    assert_eq!(account["owner_user_id"], owner);
    seed(
        "credential.create",
        json!({
            "owner_user_id": owner, "tenant_id": "", "credential_id": "scheduled-compact-key",
            "account_user_id": wallet, "name": "Scheduled compaction", "prefix": "tofu_live_",
            "secret_hash": format!("{:x}", Sha256::digest(token)), "scopes": ["conversations", "chat"],
            "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": 100.0,
        }),
        "create-compaction-credential",
    );
    let project = "/fixture/compaction/project";
    let conversation = "project-member";
    for id in ["owned-router", conversation] {
        seed(
            "conversation.create",
            json!({
                "conv_id": id, "user_id": owner, "settings": {"projectPath": project},
            }),
            id,
        );
    }
    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1",
            "key":format!("{owner}:{:x}", Sha256::digest(project.as_bytes())),
            "expected_version":0,
            "value":{"user_id":owner,"projectPath":project,"conversationId":"owned-router"},
        }),
        "bind-router-for-compaction",
    );

    let server = start_server_at_connection(directory, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", owner.to_string());
    });
    let schedule_path = format!("/api/v4/conversations/{conversation}/compact");
    let schedule = || {
        let response = request_with_body(server.address, "POST", &schedule_path, Some(token), "{}");
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["data"]["scheduled"], true);
        assert_eq!(body["data"]["protection"], "project");
        assert_eq!(body["data"]["appliesAt"], "next_reply");
        body["data"]["requestId"].as_str().unwrap().to_owned()
    };
    let cancel = |id: &str| {
        let response = request_with_token(
            server.address,
            "DELETE",
            &format!("{schedule_path}/scheduled/{id}"),
            Some(token),
        );
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["data"]["applying"], false);
        body["data"]["cancelled"].as_bool().unwrap()
    };
    let marker_key = format!("{owner}:{:x}", Sha256::digest(conversation.as_bytes()));
    let marker = || {
        read(
            "record.get",
            json!({"namespace":NAMESPACE,"key":marker_key}),
        )
    };
    let original = schedule();
    assert_eq!(marker()["version"], 1);
    let unauthenticated = request(
        server.address,
        "DELETE",
        &format!("{schedule_path}/scheduled/{original}"),
    );
    assert!(
        unauthenticated.starts_with("HTTP/1.1 401 "),
        "{unauthenticated}"
    );
    assert_eq!(marker()["value"]["requestId"], original);
    seed(
        "turn.create_pair",
        json!({
            "conversation_id":conversation,"user_id":owner,"command_id":"active-compaction-turn",
            "expected_conversation_revision":0,"input_projection":{"content":"Pending Worker"},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
        }),
        "active-compaction-turn",
    );
    let worker_jobs = || {
        read(
            "worker_job.active.list",
            json!({"user_id":owner,"task_kinds":["conversation-attempt"]}),
        )
    };
    let workers = worker_jobs();
    assert!(
        workers
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["conversationId"] == conversation || row["convId"] == conversation }),
        "{workers}"
    );
    assert!(!cancel("another-request"));
    assert_eq!(marker()["value"]["requestId"], original);

    let replacement = thread::scope(|scope| {
        let (arrived, arrival) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "record.delete",
            kind: None,
            disconnect: false,
            arrived,
            release: waiting,
        });
        let old_cancel = scope.spawn(|| cancel(&original));
        arrival.recv_timeout(Duration::from_secs(10)).unwrap();
        seed(
            "record.delete",
            json!({
                "namespace":NAMESPACE,"key":marker_key,"expected_version":1,
            }),
            "remove-marker-between-read-and-cancel",
        );
        let replacement = schedule();
        assert_ne!(replacement, original);
        assert_eq!(
            marker()["version"],
            1,
            "recreated marker reuses the version"
        );
        release.send(()).unwrap();
        assert!(!old_cancel.join().unwrap());
        assert_eq!(marker()["value"]["requestId"], replacement);
        replacement
    });
    assert!(cancel(&replacement));
    assert!(marker().is_null());
    assert!(!cancel(&replacement));
    assert_eq!(worker_jobs(), workers);
    seed(
        "record.put",
        json!({
            "namespace": NAMESPACE, "key": marker_key, "expected_version": 0,
            "value": {"owner": owner + 1, "conversationId": conversation, "requestId": "foreign-owner"},
        }),
        "seed-conflicting-marker-owner",
    );
    assert!(!cancel("foreign-owner"));
    assert_eq!(marker()["value"]["owner"], owner + 1);

    let ordinary = "ordinary-busy-compaction";
    seed(
        "conversation.create",
        json!({"conv_id":ordinary,"user_id":owner,"settings":{"model":"gpt-4.1"}}),
        "create-busy-compaction-conversation",
    );
    let submitted = request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/conversations/{ordinary}/turns"),
        Some(token),
        r#"{"commandId":"ordinary-compact-turn","message":"Keep the original","config":{"model":"gpt-4.1"}}"#,
    );
    let admitted = super::knowledge_batch_upload::json_response(&submitted, 200);
    assert!(
        admitted["data"]["attempt"]["attemptId"].is_string(),
        "{admitted}"
    );
    let read_turns = || {
        read(
            "turn.list",
            json!({"conversation_id":ordinary,"user_id":owner}),
        )
    };
    let original_turns = read_turns();
    let original_workers = worker_jobs();
    let compact = || {
        let response = request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/conversations/{ordinary}/compact"),
            Some(token),
            "{}",
        );
        super::knowledge_batch_upload::json_response(&response, 200)["data"].clone()
    };
    let first = compact();
    assert_eq!(first["scheduled"], true);
    assert_eq!(first["alreadyScheduled"], false);
    assert!(first["protection"].is_null());
    assert_eq!(first["appliesAt"], "next_reply");
    let marker_key = format!("{owner}:{:x}", Sha256::digest(ordinary.as_bytes()));
    let stored = read(
        "record.get",
        json!({"namespace":NAMESPACE,"key":marker_key}),
    );
    assert_eq!(stored["value"]["requestId"], first["requestId"]);
    assert_eq!(stored["value"]["owner"], owner);
    assert_eq!(stored["value"]["conversationId"], ordinary);
    let again = compact();
    assert_eq!(again["alreadyScheduled"], true);
    assert_eq!(again["requestId"], first["requestId"]);
    assert_eq!(read_turns(), original_turns);
    assert_eq!(worker_jobs(), original_workers);

    let attempt = &admitted["data"]["attempt"]["attemptId"];
    let turn = &admitted["data"]["turn"]["turnId"];
    let task = &admitted["data"]["attempt"]["taskId"];
    let worker_id = "scheduled-compaction-worker";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let claim_next = |id| {
        seed(
            "worker_job.claim_next",
            json!({
                "user_id":owner,"worker_id":worker_id,"task_kinds":["conversation-attempt"],
                "now_ms":now,"lease_ms":60_000,
            }),
            id,
        )
    };
    let first_job = claim_next("claim-active-compaction-worker");
    let job = if first_job["taskId"] == *task {
        first_job
    } else {
        claim_next("claim-ordinary-compaction-worker")
    };
    assert_eq!(job["taskId"], *task);
    let proof = json!({"worker_id":worker_id,"fencing_token":job["fencingToken"]});
    let started = seed(
        "turn.attempt.start",
        json!({
            "user_id":owner,"attempt_id":attempt,"task_id":task,"worker_claim":proof,
        }),
        "enter-ordinary-compaction-worker",
    );
    assert_eq!(started["status"], "running");
    let claimed = seed(
        "record.put",
        json!({
            "namespace":NAMESPACE,"key":marker_key,"conversation_id":ordinary,"user_id":owner,
            "expected_version":stored["version"],"expected_value":stored["value"],
            "scheduled_compaction_claim":{"turn_id":turn,"attempt_id":attempt,"worker_claim":proof},
        }),
        "claim-ordinary-schedule",
    );
    assert_eq!(claimed["version"], 2);
    let cancel_ordinary = || {
        let response = request_with_token(
            server.address,
            "DELETE",
            &format!(
                "/api/v4/conversations/{ordinary}/compact/scheduled/{}",
                first["requestId"].as_str().unwrap()
            ),
            Some(token),
        );
        super::knowledge_batch_upload::json_response(&response, 200)
    };
    let applying = cancel_ordinary();
    assert_eq!(applying["data"], json!({"cancelled":false,"applying":true}));
    assert_eq!(
        read(
            "record.get",
            json!({"namespace":NAMESPACE,"key":marker_key})
        )["version"],
        2
    );
    let stopped = seed(
        "worker_job.complete",
        json!({
            "user_id":owner,"task_id":task,"worker_id":worker_id,"fencing_token":job["fencingToken"],
            "now_ms":now,"terminal_status":"failed","result_ref":"","error":{"code":"fixture_failure"},
        }),
        "settle-ordinary-compaction-worker",
    );
    assert_eq!(stopped["ok"], true);
    assert_eq!(
        cancel_ordinary()["data"],
        json!({"cancelled":true,"applying":false})
    );
    assert!(read(
        "record.get",
        json!({"namespace":NAMESPACE,"key":marker_key})
    )
    .is_null());

    let seen = authority.seen.lock().unwrap();
    assert!(seen
        .iter()
        .any(|(operation, payload)| operation == "record.delete"
            && payload["expected_value"]["requestId"] == replacement));
    assert!(!seen.iter().any(|(operation, _)| {
        matches!(
            operation.as_str(),
            "turn.compact" | "compaction_archive.create" | "worker_job.request_cancel"
        )
    }));
}
