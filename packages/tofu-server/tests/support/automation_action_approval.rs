//! Approval uses the action descriptor frozen with a durable run.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};

const APPROVER: &str = "tofu_live_automation_action_fixture_approver";
const LIMITED: &str = "tofu_live_automation_action_fixture_limited";
const ACTION: &str = "custom.reviewed-write";
const DEFINITION: &str = "custom-review";
const DEFINITION_NAMESPACE: &str = "automation.definitions.v1";
const RUN_NAMESPACE: &str = "automation.runs.v1";

#[test]
fn sqlite_approves_using_the_frozen_custom_schema() {
    let root = scratch("sqlite-automation-action-approval");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let key = definition_key();
    let value = frozen_definition().to_string().replace('\'', "''");
    sidecar.execute_fixture_sql(&format!(
        "INSERT INTO storage_records(namespace, record_key, value_json, version, updated_at_ms) \
         VALUES ('{DEFINITION_NAMESPACE}', '{key}', '{value}', 1, 100)"
    ));
    seed_credentials(|operation, payload, id| sidecar.seed(operation, payload, id));
    verify(
        root,
        json!({
            "backend": "sqlite", "protocol": "storage.v1", "host": "127.0.0.1",
            "port": sidecar.authority.port, "token": TOKEN, "ownerId": 1,
        }),
    );
}

#[test]
fn tofudb_approves_using_the_frozen_custom_schema() {
    let root = scratch("tofudb-automation-action-approval");
    let data_dir = root.join("authority");
    AuthorityDatabase::initialize(&data_dir).unwrap();
    let authority_uuid = tofu_db::engine::Engine::open(&data_dir)
        .unwrap()
        .state()
        .authority_uuid;
    let mut database = AuthorityDatabase::open(&data_dir).unwrap();
    // Restore the frozen contract as an existing record via the native snapshot codec.
    // Current publication admits only the built-in action registry.
    let logical_key = definition_key();
    let mut composite = (DEFINITION_NAMESPACE.len() as u16).to_be_bytes().to_vec();
    composite.extend_from_slice(DEFINITION_NAMESPACE.as_bytes());
    composite.extend_from_slice(logical_key.as_bytes());
    let mut transaction = database.begin(1, 1).unwrap();
    tofu_db::migration::restore_document(
        &database,
        &mut transaction,
        authority_uuid,
        tofu_db::migration::SnapshotDocument {
            key: tofu_db::entity::EntityKey::new(
                1,
                1,
                tofu_db::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE,
                &composite,
            )
            .unwrap(),
            namespace: DEFINITION_NAMESPACE.into(),
            logical_key,
            version: 1,
            updated_at_ms: 100,
            value_json: serde_json::to_vec(&frozen_definition()).unwrap(),
            blob_owner_user_id: 1,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();

    let authority = authority_with_database(Some(Arc::new(Mutex::new(database))));
    let client = tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(
        tofu_storage_client::KnownCredentialRedactor::default(),
    ));
    seed_credentials(|operation, payload, id| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    });
    verify(
        root,
        json!({
            "host": "127.0.0.1", "port": authority.port, "token": TOKEN,
            "ownerId": 1, "tenantId": 1,
        }),
    );
}

fn owner_prefix() -> String {
    format!("1:{}:", &format!("{:x}", Sha256::digest(b""))[..32])
}

fn definition_key() -> String {
    format!("{}{DEFINITION}", owner_prefix())
}

fn seed_credentials(command: impl Fn(&str, Value, &str) -> Value) {
    let mut scopes = vec![
        "automations:execute",
        "automations:manage",
        "automations:read",
    ];
    for (id, token, has_action_scope) in [
        ("action-limited", LIMITED, false),
        ("action-approver", APPROVER, true),
    ] {
        if has_action_scope {
            scopes.push("skills:read");
        }
        command(
            "credential.create",
            json!({
                "owner_user_id":1,"credential_id":id,"account_user_id":"",
                "tenant_id":"","name":id,"prefix":"tofu_live_","scopes":scopes,
                "secret_hash":format!("{:x}", Sha256::digest(token)),
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            id,
        );
    }
}

fn frozen_definition() -> Value {
    let descriptor = json!({
        "id": ACTION, "version": 1, "effect": "write", "recovery": "reconcile",
        "requiredScopes": ["skills:read"], "output": {"type":"object"},
        "input": {
            "type":"object", "required":["amount"], "additionalProperties":false,
            "properties":{"amount":{"type":"integer","minimum":1,"maximum":5}},
        },
    });
    let definition = json!({
        "id":DEFINITION,"enabled":false,"trigger":{"kind":"manual"},
        "steps":[{"id":"review","action":ACTION,"after":[],"arguments":{"amount":3}}],
        "policy":{"permissionMode":"manual","maxRuntimeSeconds":120},
    });
    let actions = json!({(ACTION):descriptor});
    let digest = Sha256::digest(format!("{definition}\n{actions}"));
    json!({
        "id":DEFINITION,"ownerId":1,"tenantId":null,"updatedAt":100.0,
        "definition":definition,
        "compiled":{"digest":format!("{digest:x}"),"actions":actions,"stepOrder":["review"]},
        "grant":{"principal":{
            "kind":"system","owner_user_id":1,"tenant_id":null,
            "subject_id":format!("automation:1:{DEFINITION}"),
            "scopes":["automations:execute","automations:read","skills:read"],
        },"approvedBy":"fixture-author"},
    })
}

fn verify(root: PathBuf, connection: Value) {
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command.env("TOFU_AUTH_MODE", "multi-user");
    });
    let storage = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        1,
    )
    .unwrap();
    let command = |operation: &str, payload: Value, id: &str| {
        storage
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap_or_else(|error| panic!("{operation} ({id}): {error:?}"))
    };
    let query = |operation: &str, payload: Value| {
        storage
            .query(operation, payload.as_object(), None, None)
            .unwrap()
    };
    let prefix = owner_prefix();

    for (request_id, amount, expected_status) in
        [("valid-review", 3, 200), ("out-of-schema-review", 6, 400)]
    {
        let created = json_response(
            &request_with_body(
                server.address,
                "POST",
                &format!("/api/v4/automations/definitions/{DEFINITION}/runs"),
                Some(APPROVER),
                &json!({"expectedRevision":1,"requestId":request_id}).to_string(),
            ),
            200,
        );
        let run_id = created["data"]["id"].as_str().unwrap();
        let key = format!("{prefix}{run_id}");
        let read_run = || {
            query(
                "record.get",
                json!({
                    "namespace":RUN_NAMESPACE,"user_id":1,"automation_tenant":"","key":key,
                }),
            )
        };
        let row = read_run();
        let mut run = row["value"].clone();
        let job_id = run["jobId"].as_str().unwrap().to_owned();
        let read_job = || query("worker_job.get", json!({"user_id":1,"task_id":job_id}));
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        let claim = command(
            "worker_job.claim_next",
            json!({
                "user_id":1,"worker_id":"approval-fixture","now_ms":now_ms(),
                "task_kinds":["automation-run"],
            }),
            &format!("claim-{request_id}"),
        );
        assert_eq!(claim["taskId"], job_id);
        let fence = claim["fencingToken"].as_u64().unwrap();
        run["fence"] = json!({"jobId":job_id,"workerId":"approval-fixture","token":fence});
        run["status"] = json!("waiting_permission");
        run["steps"]["review"]["status"] = json!("waiting_permission");
        run["steps"]["review"]["arguments"] = json!({"amount":amount});
        let waiting = command(
            "automation.run.advance",
            json!({
                "user_id":1,"tenant_id":"","run_key":key,"run":run,
                "expected_version":row["version"],"worker_id":"approval-fixture",
                "fencing_token":fence,"now_ms":now_ms(),
            }),
            &format!("waiting-{request_id}"),
        );
        assert_eq!(waiting["version"], 2);
        let waiting = read_run();
        assert_eq!(waiting["version"], 2);
        assert_eq!(read_job()["wakeSequence"], 0);

        let approve = |token, id: &str, status| {
            json_response(
                &request_with_body(
                    server.address,
                    "POST",
                    &format!("/api/v4/automations/runs/{run_id}/approve"),
                    token,
                    &json!({"stepId":"review","expectedRevision":2,"requestId":id}).to_string(),
                ),
                status,
            )
        };
        approve(None, request_id, 401);
        approve(Some(LIMITED), request_id, 403);
        let response = approve(Some(APPROVER), request_id, expected_status);
        if expected_status == 200 {
            assert_eq!(response["data"]["revision"], 3);
            assert_eq!(response["data"]["steps"]["review"]["status"], "pending");
            let approval = &response["data"]["steps"]["review"]["approval"];
            assert_eq!(approval["requestId"], request_id);
            assert_eq!(approval.as_object().unwrap().len(), 2);
            let saved = read_run();
            assert_eq!(saved["version"], 3);
            assert!(saved["value"]["steps"]["review"]["approval"]["actionDigest"].is_string());
            assert_eq!(
                approve(Some(APPROVER), request_id, 200)["data"],
                response["data"]
            );
            approve(Some(APPROVER), "changed-review", 409);
            assert_eq!(read_run(), saved);
            assert_eq!(read_job()["wakeSequence"], 1);
        } else {
            assert_eq!(response["code"], "invalid_action_arguments");
            assert_eq!(read_run(), waiting);
            assert_eq!(read_job()["wakeSequence"], 0);
        }
    }
}
