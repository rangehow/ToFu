use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde_json::{json, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::server::{Server, MAX_FRAME_BYTES, PROTOCOL_VERSION};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const TOKEN: &str = "sql-sidecar-transport-isolated-fixture-token";

struct Sidecar {
    server: Arc<Server>,
    backend: Arc<Backend>,
    accept: Option<JoinHandle<()>>,
    directory: tempfile::TempDir,
    port: u16,
}

impl Sidecar {
    fn start() -> Self {
        Self::start_with_preview(false)
    }

    fn start_with_preview(read_only_preview: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let backend =
            Arc::new(Backend::start(Config::for_data_dir(directory.path().into())).unwrap());
        let server = Server::new(backend.clone(), TOKEN.into(), read_only_preview);
        let listener = Server::bind().unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = server.clone();
        let accept = Some(thread::spawn(move || worker.serve(listener)));
        Self {
            server,
            backend,
            accept,
            directory,
            port,
        }
    }

    fn client(&self, backend: &str, token: &str, owner: u64) -> StorageV2Client {
        let path = self
            .directory
            .path()
            .join(format!("connection-{owner}.json"));
        std::fs::write(
            &path,
            json!({
                "backend":backend,"protocol":PROTOCOL_VERSION,"host":"127.0.0.1",
                "port":self.port,"ownerId":owner,"token":token,
            })
            .to_string(),
        )
        .unwrap();
        let client = StorageV2Client::new(read_connection_file(&path).unwrap()).unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.server.stop();
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.accept.take() {
            thread.join().unwrap();
        }
        self.backend.close();
    }
}

fn query(client: &StorageV2Client, operation: &str, body: Value) -> Value {
    client
        .query(operation, body.as_object(), None, None)
        .unwrap()
}

fn command(client: &StorageV2Client, operation: &str, id: &str, body: Value) -> Value {
    client
        .command(operation, body.as_object(), Some(id), None)
        .unwrap()
}

#[test]
fn sqlite_bootstraps_only_the_configured_owners_first_personal_admin_key() {
    const BOOTSTRAP: &str = "credential.create_if_owner_empty";
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 1);
    let other = sidecar.client("sqlite", TOKEN, 2);
    let first = json!({
        "owner_user_id": 1,
        "tenant_id": "",
        "credential_id": "k_sqlite_bootstrap",
        "name": "personal",
        "prefix": "tofu_admin_aaaaa",
        "secret_hash": "a".repeat(64),
        "scopes": ["admin"],
        "rate_limit_rpm": 0,
        "rate_limit_tpd": 0,
        "created_at": 1,
        "metadata": {"origin": "bootstrap_personal_key"},
    });
    let created = command(&owner, BOOTSTRAP, "bootstrap-first", first.clone());
    assert_eq!(created["id"], first["credential_id"]);
    assert_eq!(created["scopes"], json!(["admin"]));
    let lookup = json!({"secret_hash": first["secret_hash"], "now": 2});
    assert_eq!(
        query(&owner, "credential.validate", lookup.clone())["id"],
        created["id"]
    );
    assert!(query(&other, "credential.validate", lookup).is_null());

    let mut next = first;
    next["credential_id"] = json!("k_sqlite_bootstrap_second");
    next["secret_hash"] = json!("b".repeat(64));
    assert!(command(&owner, BOOTSTRAP, "bootstrap-second", next.clone()).is_null());
    for (client, field, value) in [
        (&other, "owner_user_id", json!(1)),
        (&owner, "user_id", json!(2)),
        (&owner, "tenant_id", json!("foreign")),
        (&owner, "account_user_id", json!("delegated")),
        (&owner, "scopes", json!(["admin", "agents:bridge"])),
    ] {
        let mut foreign = next.clone();
        foreign[field] = value;
        let error = client
            .command(
                BOOTSTRAP,
                foreign.as_object(),
                Some("bootstrap-refused"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden", "{field}");
    }
    let credentials = query(
        &owner,
        "credential.list",
        json!({"owner_user_id": 1, "tenant_id": ""}),
    );
    assert_eq!(credentials.as_array().unwrap().len(), 1);
    assert_eq!(credentials[0]["id"], created["id"]);
}

#[test]
fn workspace_write_tickets_use_owner_scoped_sidecar_cas() {
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let other = sidecar.client("sqlite", TOKEN, 12);
    let fabric: Value = serde_json::from_str(include_str!(
        "../../../contracts/resource_fabric_v1.schema.json"
    ))
    .unwrap();
    let namespace = &fabric["x-tofu-storage-records"]["workspace_write"];
    let key = "11:project:files";
    let scope = json!({"namespace":namespace,"key":key,"user_id":11});
    assert!(query(&owner, "record.get", scope.clone()).is_null());

    let mut reserve = scope.clone();
    reserve["expected_version"] = json!(0);
    reserve["value"] = json!({
        "stream":"a".repeat(32),"sequence":1,
        "pending":{"transport":"native","node":"paired","tenant":"","credential_id":"bridge"},
    });
    assert_eq!(
        command(&owner, "record.put", "workspace-reserve", reserve.clone())["version"],
        1
    );
    assert_eq!(
        query(&owner, "record.get", scope.clone())["value"],
        reserve["value"]
    );

    let mut clear = reserve.clone();
    clear["expected_version"] = json!(1);
    clear["value"]["pending"] = Value::Null;
    let mut spoof = clear.clone();
    spoof["user_id"] = json!(12);
    let error = other
        .command(
            "record.put",
            spoof.as_object(),
            Some("workspace-spoof"),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "database_forbidden");
    assert_eq!(
        command(&owner, "record.put", "workspace-clear", clear.clone())["version"],
        2
    );
    let stale = owner
        .command(
            "record.put",
            reserve.as_object(),
            Some("workspace-stale"),
            None,
        )
        .unwrap_err();
    assert_eq!(stale.code, "database_conflict");
    assert_eq!(query(&owner, "record.get", scope)["value"], clear["value"]);
}

#[test]
fn authenticates_a_real_sidecar_and_reuses_typed_owner_commands() {
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let other = sidecar.client("sqlite", TOKEN, 12);
    let health = owner.health(None);
    assert_eq!(health["ready"], true, "{health}");
    assert_eq!(health["backend"], "sqlite");
    assert_eq!(owner.metrics(None)["protocol"], PROTOCOL_VERSION);
    let rpc: Value =
        serde_json::from_str(include_str!("../../../contracts/storage_v1_rpc.json")).unwrap();
    assert_eq!(rpc["protocol"], PROTOCOL_VERSION);
    assert_eq!(rpc["maximumFrameBytes"], MAX_FRAME_BYTES);
    let schema = query(&owner, "system.schema_version", json!({}));
    assert_eq!(schema["projectConsultationDispatch"], 1);
    assert_eq!(schema["projectConsultationOwnerOnly"], true);

    let project = "/owned/project";
    let conversation = json!({"conv_id":"one","settings":{"projectPath":project}});
    let created = command(
        &owner,
        "conversation.create",
        "new-conversation",
        conversation.clone(),
    );
    assert_eq!(
        command(
            &owner,
            "conversation.create",
            "new-conversation",
            conversation
        ),
        created
    );
    assert_eq!(
        query(&owner, "conversation.get", json!({"conv_id":"one"}))["metadata"]["settings"]
            ["projectPath"],
        project
    );
    assert!(query(&other, "conversation.get", json!({"conv_id":"one"})).is_null());
    let spoof = other
        .query(
            "conversation.get",
            json!({"conv_id":"one","user_id":11}).as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(spoof.code, "database_forbidden");
    command(
        &other,
        "conversation.create",
        "new-conversation",
        json!({"conv_id":"two"}),
    );

    let head = json!({"project_path":project,"expected_revision":0,"head":{},"changes":[]});
    let wrote = command(
        &owner,
        "project.dispatch.commit",
        "first-head",
        head.clone(),
    );
    assert_eq!(
        command(&owner, "project.dispatch.commit", "first-head", head),
        wrote
    );
    assert_eq!(
        query(
            &owner,
            "project.dispatch.get",
            json!({"project_path":project,"collection":"head","id":"root"})
        )["version"],
        wrote["version"]
    );
    assert!(query(
        &other,
        "project.dispatch.get",
        json!({"project_path":project,"collection":"head","id":"root"})
    )
    .is_null());
    let statuses = owner.query_many(
        &[
            (
                "conversation.get".into(),
                json!({"conv_id":"one"}).as_object().cloned(),
            ),
            (
                "conversation.get".into(),
                json!({"conv_id":"two"}).as_object().cloned(),
            ),
        ],
        None,
    );
    assert!(statuses[0].as_ref().unwrap().is_object());
    assert!(statuses[1].as_ref().unwrap().is_null());

    assert_eq!(health["ownerScopedWorkerClaims"], 1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let enqueue = |client, task, priority| {
        command(
            client,
            "worker_job.enqueue",
            task,
            json!({
                "task_id":task,"task_kind":"sql-scope-proof","idempotency_key":task,"payload":{},
                "now_ms":now,"available_at_ms":now,"priority":priority,
            }),
        )
    };
    enqueue(&other, "earlier-foreign", 0);
    enqueue(&owner, "first-owned", 1);
    enqueue(&owner, "second-owned", 2);
    let claim = json!({
        "worker_id":"owner-sql-worker","task_kinds":["sql-scope-proof"],"now_ms":now,"lease_ms":60_000,
    });
    let acquired = command(
        &owner,
        "worker_job.claim_next",
        "owner-claim",
        claim.clone(),
    );
    assert_eq!(acquired["taskId"], "first-owned");
    assert_eq!(
        command(
            &owner,
            "worker_job.claim_next",
            "owner-claim",
            claim.clone()
        ),
        acquired
    );
    assert_eq!(
        query(&owner, "worker_job.get", json!({"task_id":"second-owned"}))["status"],
        "queued"
    );
    let foreign_proof = json!({
        "task_id":"first-owned","worker_id":"owner-sql-worker","fencing_token":acquired["fencingToken"],
        "now_ms":now,
    });
    assert_eq!(
        query(&other, "worker_job.claim_state", foreign_proof.clone())["ok"],
        false
    );
    assert_eq!(
        query(&owner, "worker_job.claim_state", foreign_proof)["ok"],
        true
    );
    assert_eq!(
        command(&other, "worker_job.claim_next", "owner-claim", claim)["taskId"],
        "earlier-foreign"
    );
    let wrong_key = owner.query("record.get", json!({
        "namespace":"project.coordination.binding.v1","key":format!("12:{}", "a".repeat(64)),
    }).as_object(), None, None).unwrap_err();
    assert_eq!(wrong_key.code, "database_forbidden");
}

#[test]
fn refuses_wrong_sidecar_credentials_or_backend() {
    let sidecar = Sidecar::start();
    let invalid = sidecar.client("sqlite", "incorrect-secret-for-sql-sidecar-fixture", 11);
    let forged = sidecar.client("postgres", TOKEN, 11);
    let auth = invalid
        .query("system.schema_version", None, None, None)
        .unwrap_err();
    assert_eq!(auth.code, "database_protocol_error");
    assert_eq!(auth.message, "Storage authentication failed");
    let backend = forged
        .query("system.schema_version", None, None, None)
        .unwrap_err();
    assert_eq!(backend.code, "database_protocol_error");
    assert!(backend.message.contains("backend does not match"));
}

#[test]
fn sqlite_turn_recovery_settles_older_orphans_for_one_owner_only() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let neighbor = sidecar.client("sqlite", TOKEN, 12);
    let birth = |client: &StorageV2Client, conversation: &str| {
        command(
            client,
            "conversation.create",
            conversation,
            json!({"conv_id":conversation}),
        );
        let id = format!("birth:{conversation}");
        command(
            client,
            "turn.create_pair",
            &id,
            json!({
                "conversation_id":conversation, "command_id":id,
                "expected_conversation_revision":0, "input_projection":{"content":"Run"},
            }),
        )
    };
    let old = birth(&owner, "owned-orphan");
    let other = birth(&neighbor, "neighbor-orphan");
    let worker = birth(&owner, "queued-worker");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let queued = command(
        &owner,
        "turn.attempt.dispatch_worker",
        "queue-active-worker",
        json!({
            "attempt_id":worker["attempt"]["attemptId"], "now_ms":now,
            "principal":{"kind":"user","subject_id":"fixture","owner_user_id":11,"tenant_id":null,"scopes":[]},
        }),
    );
    let task_id = &queued["attempt"]["taskId"];
    assert!(task_id
        .as_str()
        .unwrap()
        .starts_with("conversation-attempt:"));
    let status = |client: &StorageV2Client, conversation: &str, turn: &Value| {
        query(
            client,
            "turn.get",
            json!({"conversation_id":conversation,"turn_id":turn["turn"]["turnId"]}),
        )["status"]
            .clone()
    };
    assert_eq!(status(&owner, "owned-orphan", &old), "pending");

    let early = command(
        &owner,
        "turn.recover",
        "recover-before-fixtures",
        json!({"user_id":11,"created_before_ms":1}),
    );
    assert_eq!(early["recovered"], 0);
    let recovered = command(
        &owner,
        "turn.recover",
        "recover-owned-orphan",
        json!({"user_id":11,"created_before_ms":now + 1,"exclude_task_ids":[]}),
    );
    assert_eq!(recovered["recovered"], 1);
    assert_eq!(recovered["remaining"], 0);
    assert_eq!(status(&owner, "owned-orphan", &old), "interrupted");
    assert_eq!(status(&neighbor, "neighbor-orphan", &other), "pending");
    assert_eq!(status(&owner, "queued-worker", &worker), "pending");
    assert_eq!(
        query(&owner, "worker_job.get", json!({"task_id":task_id}))["status"],
        "queued"
    );

    let default_owner = command(&owner, "turn.recover", "recover-again", json!({}));
    assert_eq!(default_owner["recovered"], 0);
    assert_eq!(status(&neighbor, "neighbor-orphan", &other), "pending");
    let wrong_owner = owner
        .command(
            "turn.recover",
            json!({"user_id":12}).as_object(),
            Some("invalid-recovery-scope"),
            None,
        )
        .unwrap_err();
    assert_eq!(wrong_owner.code, "database_forbidden");
}

#[test]
fn sqlite_worker_assignment_records_scope_legacy_rows_before_paging_and_preserve_cas() {
    const NS: &str = "project.worker.assignment.v1";
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let neighbor = sidecar.client("sqlite", TOKEN, 12);
    let put = |client: &StorageV2Client, key: &str, expected_version, status| {
        let assignment = key.rsplit(':').next().unwrap();
        let value = json!({"owner":client.owner_id(),"assignment_id":assignment,"status":status});
        let body =
            json!({"namespace":NS,"key":key,"value":value,"expected_version":expected_version});
        client.command(
            "record.put",
            body.as_object(),
            Some(&format!("assignment:{}:{key}:{status}", client.owner_id())),
            None,
        )
    };
    let read = |client: &StorageV2Client, key: &str| {
        query(client, "record.get", json!({"namespace":NS,"key":key}))
    };
    for (client, key) in [
        (&neighbor, "asgn-00-neighbor"),
        (&neighbor, "12:asgn-modern"),
        (&owner, "asgn-10-owner"),
        (&owner, "asgn-11-owner"),
        (&owner, "11:asgn-modern"),
    ] {
        assert_eq!(put(client, key, 0, "pending").unwrap()["version"], 1);
    }
    let page = |prefix: &str, after: &str| {
        query(
            &owner,
            "record.list",
            json!({"namespace":NS,"prefix":prefix,"after_key":after,"limit":1}),
        )
    };
    assert_eq!(page("asgn-", "")[0]["key"], "asgn-10-owner");
    assert_eq!(page("asgn-", "asgn-10-owner")[0]["key"], "asgn-11-owner");
    assert_eq!(page("asgn-", "asgn-11-owner"), json!([]));
    let all = query(&owner, "record.list", json!({"namespace":NS}));
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert!(read(&owner, "asgn-00-neighbor").is_null());
    assert!(read(&owner, "12:asgn-modern").is_null());
    assert_eq!(
        put(&owner, "asgn-00-neighbor", 1, "failed")
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    assert_eq!(
        put(&owner, "asgn-10-owner", 1, "failed").unwrap()["version"],
        2
    );
    assert_eq!(
        put(&owner, "asgn-10-owner", 1, "cancelled")
            .unwrap_err()
            .code,
        "database_conflict"
    );
    let removed = command(
        &owner,
        "record.delete",
        "delete-own-legacy-assignment",
        json!({"namespace":NS,"key":"asgn-10-owner","expected_version":2}),
    );
    assert_eq!(removed["deleted"], true);
    let denied = command(
        &owner,
        "record.delete",
        "delete-absent-assignment",
        json!({"namespace":NS,"key":"asgn-00-neighbor"}),
    );
    assert_eq!(denied["deleted"], false);
    assert_eq!(
        read(&neighbor, "asgn-00-neighbor")["value"]["status"],
        "pending"
    );
}

#[test]
fn sqlite_dispatchable_turns_are_owner_scoped_before_the_limit() {
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let neighbor = sidecar.client("sqlite", TOKEN, 12);
    let seed = |client: &StorageV2Client, conversation: &str| {
        command(
            client,
            "conversation.create",
            conversation,
            json!({"conv_id":conversation}),
        );
        command(
            client,
            "turn.create_pair",
            &format!("birth:{conversation}"),
            json!({
                "conversation_id":conversation,"command_id":format!("birth:{conversation}"),
                "expected_conversation_revision":0,"input_projection":{"content":"Run"},
                "dispatch_mode":"conversation_executor",
            }),
        )
    };
    seed(&neighbor, "neighbor-dispatch");
    let pending = seed(&owner, "owned-dispatch");
    let page = query(
        &owner,
        "turn.attempt.dispatchable.list",
        json!({"created_before_ms":i64::MAX,"limit":1}),
    );
    assert_eq!(page.as_array().unwrap().len(), 1);
    assert_eq!(page[0]["userId"], 11);
    assert_eq!(
        page[0]["attempt"]["attemptId"],
        pending["attempt"]["attemptId"]
    );
}

#[test]
fn sqlite_turn_recovery_requires_a_writable_sidecar_capability() {
    let sidecar = Sidecar::start_with_preview(true);
    let owner = sidecar.client("sqlite", TOKEN, 11);
    assert!(owner.health(None)
        [tofu_contracts::conversation_dispatch::OWNER_SCOPED_TURN_RECOVERY_CAPABILITY]
        .is_null());
    let error = owner
        .command(
            "turn.recover",
            json!({"user_id":11}).as_object(),
            Some("preview-recovery"),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "database_unsupported");
}

#[test]
fn real_sql_turn_events_bind_carriers_and_rollback_whole_batches() {
    use sha2::{Digest, Sha256};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let foreign = sidecar.client("sqlite", TOKEN, 12);
    assert_eq!(owner.health(None)["ownerScopedTurnEvents"], 1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let queue = |client: &StorageV2Client, conversation: &str, tenant: Value| {
        command(
            client,
            "conversation.create",
            conversation,
            json!({"conv_id":conversation}),
        );
        let birth = command(
            client,
            "turn.create_pair",
            &format!("birth:{conversation}"),
            json!({
                "conversation_id":conversation,"command_id":format!("birth:{conversation}"),
                "expected_conversation_revision":0,"input_projection":{"content":"Run"},
            }),
        );
        let attempt = birth["attempt"]["attemptId"].as_str().unwrap();
        let queued = command(
            client,
            "turn.attempt.dispatch_worker",
            &format!("queue:{conversation}"),
            json!({
                "attempt_id":attempt,"now_ms":now,
                "principal":{"kind":"user","subject_id":"test","owner_user_id":client.owner_id(),"tenant_id":tenant,"scopes":[]},
            }),
        );
        (
            birth["turn"]["turnId"].clone(),
            birth["attempt"]["attemptId"].clone(),
            queued["attempt"]["taskId"].clone(),
        )
    };
    let (_foreign_turn, foreign_attempt, foreign_task) =
        queue(&foreign, "foreign-events", Value::Null);
    let (turn, attempt, task) = queue(&owner, "owned-events", Value::Null);
    let claim = |key| {
        command(
            &owner,
            "worker_job.claim_next",
            key,
            json!({
                "worker_id":"event-worker","task_kinds":["conversation-attempt"],"now_ms":now,"lease_ms":60_000,
            }),
        )
    };
    let job = claim("claim-owned-event-stream");
    assert_eq!(job["taskId"], task);
    let proof = json!({"worker_id":"event-worker","fencing_token":job["fencingToken"]});
    command(
        &owner,
        "turn.attempt.start",
        "enter-owned-event-stream",
        json!({
            "attempt_id":attempt,"task_id":task,"worker_claim":proof,
        }),
    );
    let marker = |id: &str| {
        json!({
            "owner":11,"conversationId":"owned-events","requestId":id,"requestedAt":now,
            "reason":"compaction_conversation_busy",
        })
    };
    let selector = json!({
        "namespace":"conversation.working_view_compaction.v1",
        "key":format!("11:{:x}", Sha256::digest(b"owned-events")),
        "conversation_id":"owned-events","user_id":11,
    });
    let schedule = |id: &str| {
        let mut body = selector.clone();
        body["expected_version"] = json!(0);
        body["value"] = marker(id);
        command(&owner, "record.put", id, body)
    };
    assert_eq!(schedule("before-replacement")["version"], 1);
    let mut cancel = selector.clone();
    cancel["expected_version"] = json!(1);
    cancel["expected_value"] = marker("before-replacement");
    assert_eq!(
        command(&owner, "record.delete", "replace-schedule", cancel)["deleted"],
        true
    );
    assert_eq!(schedule("after-replacement")["version"], 1);

    let mut claim_marker = selector.clone();
    claim_marker["expected_version"] = json!(1);
    claim_marker["expected_value"] = marker("before-replacement");
    claim_marker["scheduled_compaction_claim"] = json!({
        "turn_id":turn,"attempt_id":attempt,"worker_claim":proof,
    });
    let refuse_claim = |client: &StorageV2Client, payload: &Value, id: &str| {
        client
            .command("record.put", payload.as_object(), Some(id), None)
            .unwrap_err()
            .code
    };
    let mut generic_claim = selector.clone();
    generic_claim["expected_version"] = json!(0);
    generic_claim["value"] = marker("unfenced-create-marker");
    generic_claim["value"]["claim"] = json!({
        "turnId":turn, "attemptId":attempt, "workerId":"event-worker",
        "fencingToken":job["fencingToken"],
    });
    assert_eq!(
        refuse_claim(&owner, &generic_claim, "unfenced-create-marker"),
        "database_forbidden"
    );
    generic_claim["expected_version"] = json!(1);
    generic_claim["value"] = marker("unfenced-replace-marker");
    assert_eq!(
        refuse_claim(&owner, &generic_claim, "unfenced-replace-marker"),
        "database_forbidden"
    );
    assert_eq!(
        refuse_claim(&owner, &claim_marker, "stale-marker"),
        "database_conflict"
    );
    claim_marker["expected_value"] = marker("after-replacement");
    assert_eq!(
        refuse_claim(&foreign, &claim_marker, "foreign-marker"),
        "database_forbidden"
    );
    let mut expired = claim_marker.clone();
    expired["scheduled_compaction_claim"]["worker_claim"]["fencing_token"] =
        json!(job["fencingToken"].as_u64().unwrap() + 100);
    assert_eq!(
        refuse_claim(&owner, &expired, "stale-marker-worker"),
        "database_conflict"
    );
    assert_eq!(
        query(&owner, "record.get", selector.clone())["value"],
        marker("after-replacement")
    );
    let stored = command(
        &owner,
        "record.put",
        "claim-scheduled",
        claim_marker.clone(),
    );
    assert_eq!(stored["version"], 2);
    assert_eq!(
        command(
            &owner,
            "record.put",
            "claim-scheduled",
            claim_marker.clone()
        ),
        stored
    );
    let stored = query(&owner, "record.get", selector.clone());
    assert_eq!(stored["value"]["requestId"], "after-replacement");
    assert_eq!(stored["value"]["claim"]["attemptId"], attempt);
    assert_eq!(stored["value"]["claim"]["turnId"], turn);
    assert_eq!(
        stored["value"]["claim"]["fencingToken"],
        job["fencingToken"]
    );
    claim_marker["expected_version"] = stored["version"].clone();
    claim_marker["expected_value"] = stored["value"].clone();
    assert_eq!(
        refuse_claim(&owner, &claim_marker, "duplicate-applying-worker"),
        "database_conflict"
    );
    let mut cancel_claim = selector;
    cancel_claim["expected_version"] = stored["version"].clone();
    cancel_claim["expected_value"] = stored["value"].clone();
    assert_eq!(
        command(
            &owner,
            "record.delete",
            "cancel-applying",
            cancel_claim.clone()
        ),
        json!({"deleted":false,"applying":true}),
    );
    let read_owned_turn = || {
        query(
            &owner,
            "turn.get",
            json!({
                "conversation_id":"owned-events","turn_id":turn,
            }),
        )
    };
    // Read the journal via the Sidecar backend fixture only. The generic
    // legacy event.list has no owner predicate and is deliberately unwired.
    let read_events = |task: &Value| {
        let handler = tofu_sql_authority::ops::registry()["event.list"].handler;
        sidecar
            .backend
            .query(
                |session| handler(session, json!({"task_id":task}).as_object().unwrap()),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap()
    };
    let base = read_owned_turn()["projectionRevision"].as_u64().unwrap();
    let event = |revision, sequence, content: &str| {
        json!({
            "attempt_id":attempt,"task_id":task,"user_id":11,"terminal":false,
            "status":"running","event_type":"projection_updated","event_payload":{"updateKind":"delta"},
            "now":now,"worker_claim":proof,
            "projection_patch":{
                "version":1,"baseRevision":revision,"targetRevision":revision+1,
                "operations":[{"op":"set","path":[],"value":{"content":content}}],
            },
            "task_event":{
                "task_id":task,"sequence":sequence,"user_id":11,"event":{"type":"delta","content":content},
            },
        })
    };
    let write = |client: &StorageV2Client, operation, receipt, payload: &Value| {
        client.command(operation, payload.as_object(), Some(receipt), None)
    };
    let good = event(base, 1, "first");
    let mut escaped = good.clone();
    escaped["task_event"]["task_id"] = foreign_task.clone();
    assert_eq!(
        write(&owner, "turn.event.record", "escape-carrier", &escaped)
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    let mut spoofed = good.clone();
    spoofed["task_event"]["user_id"] = json!(12);
    assert_eq!(
        write(&owner, "turn.event.record", "escape-owner", &spoofed)
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    let mut witness = good.clone();
    witness["task_event"]["require_attempts_live"] = json!([foreign_attempt]);
    assert_eq!(
        write(
            &owner,
            "turn.event.record",
            "escape-attempt-witness",
            &witness
        )
        .unwrap_err()
        .code,
        "database_forbidden"
    );
    let mut data = good.clone();
    data["task_event"]["event"]["taskId"] = foreign_task.clone();
    assert_eq!(
        write(&owner, "turn.event.record", "escape-embedded-task", &data)
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    let mut preceding = good.clone();
    preceding["task_event"]["preceding_events"] = json!([{
        "task_id":foreign_task,"sequence":0,"event":{"type":"delta","content":"ignored"},
    }]);
    assert_eq!(
        write(
            &owner,
            "turn.event.record",
            "escape-preceding-task",
            &preceding
        )
        .unwrap_err()
        .code,
        "database_forbidden"
    );
    let mut wrong_owner = good.clone();
    wrong_owner["user_id"] = json!(12);
    assert_eq!(
        write(&foreign, "turn.event.record", "foreign-turn", &wrong_owner).unwrap()["applied"],
        false
    );
    assert_eq!(read_owned_turn()["projectionRevision"], base);
    assert_eq!(read_events(&foreign_task), json!([]));
    assert_eq!(read_events(&task), json!([]));

    let ack = write(&owner, "turn.event.record", "first-event", &good).unwrap();
    assert_eq!(ack["projection_revision"], base + 1);
    assert_eq!(
        write(&owner, "turn.event.record", "first-event", &good).unwrap(),
        ack
    );
    assert_eq!(read_events(&task).as_array().unwrap().len(), 1);

    let first = event(base + 1, 2, "second");
    let second = event(base + 2, 3, "third");
    let mut invalid = second.clone();
    invalid["worker_claim"]["fencing_token"] = json!(job["fencingToken"].as_u64().unwrap() + 100);
    let divergent = json!({"entries":[first,invalid]});
    assert_eq!(
        write(&owner, "turn.event.record_batch", "stale-batch", &divergent)
            .unwrap_err()
            .code,
        "database_conflict"
    );
    assert_eq!(read_owned_turn()["projectionRevision"], base + 1);
    assert_eq!(read_events(&task).as_array().unwrap().len(), 1);
    let valid = json!({"entries":[first,second]});
    let ack = write(&owner, "turn.event.record_batch", "exact-batch", &valid).unwrap();
    assert_eq!(ack[1]["projection_revision"], base + 3);
    assert_eq!(
        write(&owner, "turn.event.record_batch", "exact-batch", &valid).unwrap(),
        ack
    );

    let mut terminal = event(base + 3, 4, "answer");
    terminal["terminal"] = json!(true);
    terminal["status"] = json!("completed");
    terminal["event_type"] = json!("terminal_settlement");
    terminal["task_event"]["event"]["type"] = json!("done");
    let continuation = json!({"user_id":11,"conversation_id":"owned-events","lane_id":"main"});
    let proof = query(
        &owner,
        "turn.context.read",
        json!({
            "user_id":11,"conversation_id":"owned-events","turn_id":turn,"replay":false,
        }),
    )["historyProof"]
        .clone();
    assert_eq!(proof["version"], 2);
    terminal["model_continuation"] = json!({
        "content":"answer",
        "projection":{
            "messages":[{"role":"assistant","content":"answer"}],
            "turns":[[turn,"0".repeat(64)]],
            "historyProof":proof,
        },
    });
    let mut stale_terminal = terminal.clone();
    stale_terminal["worker_claim"]["fencing_token"] =
        json!(job["fencingToken"].as_u64().unwrap() + 100);
    assert_eq!(
        write(
            &owner,
            "turn.event.record",
            "stale-terminal",
            &stale_terminal
        )
        .unwrap_err()
        .code,
        "database_conflict"
    );
    assert!(query(&owner, "model_continuation.get", continuation.clone()).is_null());
    let done = write(&owner, "turn.event.record", "finish-events", &terminal).unwrap();
    assert_eq!(done["status"], "completed");
    assert_eq!(done["model_continuation_status"], "stored");
    assert_eq!(
        command(&owner, "record.delete", "cancel-settled", cancel_claim)["deleted"],
        true,
    );
    assert_eq!(
        write(&owner, "turn.event.record", "finish-events", &terminal).unwrap(),
        done
    );
    assert_eq!(read_events(&task).as_array().unwrap().len(), 4);
    assert_eq!(read_owned_turn()["projection"]["content"], "answer");
    let stored = query(&owner, "model_continuation.get", continuation.clone());
    assert_eq!(
        stored["messages"],
        terminal["model_continuation"]["projection"]["messages"]
    );
    assert_eq!(stored["turns"][0][0], turn);
    let digest = stored["turns"][0][1].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert_ne!(digest, "0".repeat(64));
    let unauthorized = |client: &StorageV2Client, payload: Value| {
        client
            .query("model_continuation.get", payload.as_object(), None, None)
            .unwrap_err()
            .code
    };
    assert_eq!(
        unauthorized(&foreign, continuation.clone()),
        "database_forbidden"
    );
    let mut cross_tenant = continuation.clone();
    cross_tenant["tenant_id"] = json!("other-tenant");
    assert_eq!(unauthorized(&owner, cross_tenant), "database_forbidden");
    assert!(query(
        &foreign,
        "model_continuation.get",
        json!({"user_id":12,"conversation_id":"owned-events","lane_id":"main"}),
    )
    .is_null());
    let revision = query(
        &owner,
        "conversation.get",
        json!({
            "conv_id":"owned-events",
        }),
    )["metadata"]["rev"]
        .as_u64()
        .unwrap();
    let next = command(
        &owner,
        "turn.create_pair",
        "next-owner-events",
        json!({
            "conversation_id":"owned-events","command_id":"next-owner-events",
            "expected_conversation_revision":revision,"parent_turn_id":turn,
            "input_projection":{"content":"Next"},
        }),
    );
    let next_turn = &next["turn"]["turnId"];
    let request = json!({"user_id":11,"conversation_id":"owned-events","turn_id":next_turn});
    let context = query(&owner, "turn.context.read", request.clone());
    assert_eq!(context["continuationStatus"], "available", "{context}");
    assert_eq!(context["continuation"], stored);
    assert_eq!(context["covered"], proof["count"].as_u64().unwrap() + 1);
    assert_eq!(context["turns"].as_array().unwrap().len(), 2);
    assert_eq!(context["turns"][1]["turnId"], *next_turn);
    assert_eq!(
        foreign
            .query("turn.context.read", request.as_object(), None, None)
            .unwrap_err()
            .code,
        "database_forbidden",
    );

    let (tenant_turn, tenant_attempt, tenant_task) =
        queue(&owner, "tenant-bound-events", json!("tenant-scope"));
    let tenant_job = claim("claim-tenant-fixture");
    assert_eq!(tenant_job["taskId"], tenant_task);
    let tenant_proof =
        json!({"worker_id":"event-worker","fencing_token":tenant_job["fencingToken"]});
    command(
        &owner,
        "turn.attempt.start",
        "enter-tenant-fixture",
        json!({
            "attempt_id":tenant_attempt,"task_id":tenant_task,"worker_claim":tenant_proof,
        }),
    );
    let tenant_base = query(
        &owner,
        "turn.get",
        json!({"conversation_id":"tenant-bound-events","turn_id":tenant_turn}),
    )["projectionRevision"]
        .as_u64()
        .unwrap();
    let mut tenant = event(tenant_base, 1, "cross-tenant");
    tenant["attempt_id"] = tenant_attempt;
    tenant["task_id"] = tenant_task.clone();
    tenant["worker_claim"] = tenant_proof;
    tenant["task_event"]["task_id"] = tenant_task.clone();
    assert_eq!(
        write(&owner, "turn.event.record", "tenant-event", &tenant)
            .unwrap_err()
            .code,
        "database_conflict"
    );
    assert_eq!(read_events(&tenant_task), json!([]));
}

#[test]
fn paper_build_task_checkpoints_are_owner_scoped_and_compare_and_set() {
    use tofu_storage_client::contract::PAPER_BUILD_TASK_NAMESPACE;
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let other = sidecar.client("sqlite", TOKEN, 12);
    let key = json!({"namespace":PAPER_BUILD_TASK_NAMESPACE,"key":"11:pb-1"});
    let mut write = key.clone();
    write["expected_version"] = json!(0);
    write["value"] = json!({"owner_user_id":11,"task_id":"pb-1","status":"queued"});
    let invalid = other
        .query("record.get", key.as_object(), None, None)
        .unwrap_err();
    assert_eq!(invalid.code, "database_forbidden");
    let invalid = other
        .command(
            "record.put",
            write.as_object(),
            Some("cross-owner-paper"),
            None,
        )
        .unwrap_err();
    assert_eq!(invalid.code, "database_forbidden");

    let mut mismatched = write.clone();
    mismatched["value"]["task_id"] = json!("pb-2");
    let invalid = owner
        .command(
            "record.put",
            mismatched.as_object(),
            Some("mismatched-paper"),
            None,
        )
        .unwrap_err();
    assert_eq!(invalid.code, "database_forbidden");
    assert!(query(&owner, "record.get", key.clone()).is_null());
    assert_eq!(
        command(&owner, "record.put", "paper-initial", write.clone())["version"],
        1
    );
    let stale = owner
        .command("record.put", write.as_object(), Some("paper-stale"), None)
        .unwrap_err();
    assert_eq!(stale.code, "database_conflict");
    assert_eq!(query(&owner, "record.get", key)["value"], write["value"]);
}

#[test]
fn sqlite_trading_manifest_lookup_is_read_only_and_bound_to_the_configured_owner() {
    use tofu_storage_client::contract::{trading_storage_manifest, TRADING_MANIFEST_GET};
    let sidecar = Sidecar::start();
    let storage = sidecar.client("sqlite", TOKEN, 11);
    let manifest = trading_storage_manifest();
    let scope = json!({"namespace":manifest["namespace"]});
    assert!(query(&storage, TRADING_MANIFEST_GET, scope.clone()).is_null());
    let wrong_owner = json!({"namespace":manifest["namespace"],"user_id":12});
    let error = storage
        .query(TRADING_MANIFEST_GET, wrong_owner.as_object(), None, None)
        .unwrap_err();
    assert_eq!(error.code, "database_forbidden");
    command(
        &storage,
        "plugin.register",
        "register-trading-manifest-fixture",
        json!({"manifest":manifest}),
    );
    assert_eq!(
        query(&storage, TRADING_MANIFEST_GET, scope)["namespace"],
        manifest["namespace"]
    );
}

#[test]
fn sqlite_trading_only_deletes_canonical_owned_holdings_and_keeps_the_sale_atomic() {
    use tofu_storage_client::contract::{
        trading_owner_prefix, trading_row_key, trading_storage_manifest, TRADING_BATCH,
        TRADING_GET, TRADING_PUT,
    };

    let sidecar = Sidecar::start();
    let storage = sidecar.client("sqlite", TOKEN, 11);
    command(
        &storage,
        "plugin.register",
        "register-trading-holding-removal",
        json!({"manifest":trading_storage_manifest()}),
    );
    let owner = 11;
    let holding_key = trading_row_key(owner, "trading_holdings", &[json!(2)]).unwrap();
    let transaction_key = trading_row_key(owner, "trading_transactions", &[json!(3)]).unwrap();
    let other_key = trading_row_key(12, "trading_holdings", &[json!(2)]).unwrap();
    let document = |table: &str, key: &str, id| {
        json!({
            "key":key, "logical_table":table, "owner_user_id":owner, "row":{"id":id,"user_id":owner},
            "source":"runtime", "schema_version":1,
        })
    };
    command(
        &storage,
        TRADING_PUT,
        "seed-trading-holding-removal",
        json!({"expected_version":0,"document":document("trading_holdings", &holding_key, 2)}),
    );
    for unsafe_mutation in [
        json!({"action":"delete","key":other_key,"expected_version":1}),
        json!({"action":"delete","key":transaction_key,"expected_version":1}),
        json!({"action":"delete","key":holding_key,"expected_version":0}),
        json!({"action":"delete","key":format!("{}eyJpZCI6Mn0",trading_owner_prefix(owner, "trading_holdings").unwrap()),"expected_version":1}),
    ] {
        let body = json!({"mutations":[unsafe_mutation]});
        let error = storage
            .command(
                TRADING_BATCH,
                body.as_object(),
                Some("rejected-delete"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }

    let put_sale = json!({"action":"put","expected_version":0,
        "document":document("trading_transactions", &transaction_key, 3)});
    let body =
        json!({"mutations":[put_sale, {"action":"delete","key":holding_key,"expected_version":2}]});
    let error = storage
        .command(TRADING_BATCH, body.as_object(), Some("stale-delete"), None)
        .unwrap_err();
    assert_eq!(error.code, "database_conflict");
    assert!(query(&storage, TRADING_GET, json!({"key":transaction_key})).is_null());
    assert_eq!(
        query(&storage, TRADING_GET, json!({"key":holding_key}))["version"],
        1
    );

    let body =
        json!({"mutations":[put_sale, {"action":"delete","key":holding_key,"expected_version":1}]});
    let committed = command(&storage, TRADING_BATCH, "accepted-delete", body.clone());
    assert_eq!(
        committed["results"][1],
        json!({"key":holding_key,"deleted":true})
    );
    let reopened = sidecar.client("sqlite", TOKEN, owner);
    assert_eq!(
        command(&reopened, TRADING_BATCH, "accepted-delete", body),
        committed
    );
    assert!(query(&reopened, TRADING_GET, json!({"key":holding_key})).is_null());
    assert_eq!(
        query(&reopened, TRADING_GET, json!({"key":transaction_key}))["version"],
        1
    );
}

#[test]
fn sql_sidecar_backup_command_and_maintenance_operations_work_and_check_kind() {
    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);

    // system.backup works via command kind (matching contracts/storage_v2.json).
    let backup = owner
        .command("system.backup", None, Some("sql-backup-cmd-1"), None)
        .unwrap();
    assert_eq!(backup["ok"], true, "{backup}");
    let project_root = sidecar.directory.path().parent().unwrap();
    assert!(
        project_root
            .join(backup["backup"].as_str().unwrap())
            .is_file(),
        "backup file missing: {backup}"
    );
    assert!(
        project_root
            .join(backup["manifest"].as_str().unwrap())
            .is_file(),
        "backup manifest missing: {backup}"
    );
    assert_eq!(backup["sha256"].as_str().unwrap().len(), 64);

    // Maintenance kind works for system.backup, system.integrity_check, system.preflight, system.baseline.
    let maintenance_backup = owner.maintenance("system.backup", None, None).unwrap();
    assert_eq!(maintenance_backup["ok"], true, "{maintenance_backup}");
    let integrity = owner
        .maintenance("system.integrity_check", None, None)
        .unwrap();
    assert_eq!(integrity["ok"], true, "{integrity}");
    let preflight = owner.maintenance("system.preflight", None, None).unwrap();
    assert!(preflight.is_object(), "{preflight}");
    let baseline = owner.maintenance("system.baseline", None, None).unwrap();
    assert_eq!(baseline["backend"], "sqlite", "{baseline}");

    // Owner-scoped catalog maintenance operation routes through maintenance kind and enforces owner isolation.
    let missing_stream = owner
        .maintenance(
            "project_brain.rebuild",
            json!({"owner_user_id": 11, "project_key": "absent-project"}).as_object(),
            None,
        )
        .unwrap_err();
    assert_eq!(missing_stream.code, "database_not_found");
    let foreign_rebuild = owner
        .maintenance(
            "project_brain.rebuild",
            json!({"owner_user_id": 12, "project_key": "absent-project"}).as_object(),
            None,
        )
        .unwrap_err();
    assert_eq!(foreign_rebuild.code, "database_forbidden");

    // Wrong kind (query on command or maintenance operations) is refused with kind mismatch.
    for op in [
        "system.backup",
        "system.integrity_check",
        "project_brain.rebuild",
    ] {
        let mismatch = owner.query(op, None, None, None).unwrap_err();
        assert_eq!(mismatch.code, "database_protocol_error", "{op}");
    }
}

#[test]
fn contract_driven_sql_sidecar_operations_round_trip_with_owner_isolation() {
    use tofu_contracts::storage_protocol::NATIVE_ONLY_STORAGE_OPERATIONS;

    let sidecar = Sidecar::start();
    let owner = sidecar.client("sqlite", TOKEN, 11);
    let other = sidecar.client("sqlite", TOKEN, 12);

    // 1. desktop.egress_agent.* (owner_user_id injected & enforced).
    let set = command(
        &owner,
        "desktop.egress_agent.set",
        "egress-set-11",
        json!({"agent_id": "agent-home-11"}),
    );
    assert_eq!(set["present"], true);
    assert_eq!(set["agent_id"], "agent-home-11");
    assert_eq!(
        query(&owner, "desktop.egress_agent.get", json!({}))["agent_id"],
        "agent-home-11"
    );
    assert_eq!(
        query(&other, "desktop.egress_agent.get", json!({}))["present"],
        false
    );
    let spoof_owner = other
        .query(
            "desktop.egress_agent.get",
            json!({"owner_user_id": 11}).as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(spoof_owner.code, "database_forbidden");
    let spoof_tenant = owner
        .query(
            "desktop.egress_agent.get",
            json!({"tenant_id": "foreign-tenant"}).as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(spoof_tenant.code, "database_forbidden");

    // 2. provider.* (owner_user_id injected & owner-isolated).
    let created_provider = command(
        &owner,
        "provider.create",
        "prov-create-11",
        json!({
            "provider_id": "prov-11",
            "name": "Local Provider",
            "base_url": "http://127.0.0.1:8000/v1",
            "api_key_ciphertext": "enc:fixture",
            "key_hint": "sk-...11",
            "models": ["model-a"],
            "extra_headers": {},
            "thinking_format": "",
            "disabled": false,
            "created_at": 1_700_000_000.0,
        }),
    );
    assert_eq!(created_provider["id"], "prov-11");
    assert_eq!(
        query(&owner, "provider.list", json!({}))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        query(&other, "provider.list", json!({}))
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(query(&other, "provider.get", json!({"provider_id": "prov-11"})).is_null());
    assert_eq!(
        command(
            &owner,
            "provider.delete",
            "prov-del-11",
            json!({"provider_id": "prov-11"})
        )["deleted"],
        true
    );

    // 3. paper.note.* (user_id injected & owner-isolated).
    let note = command(
        &owner,
        "paper.note.create",
        "note-create-11",
        json!({
            "id": "note-1",
            "paper_hash": "a".repeat(32),
            "lang": "en",
            "anchor": {"section": "intro"},
            "note": "Owner 11 note",
            "created_at": 1_700_000_000,
            "updated_at": 1_700_000_000,
        }),
    );
    assert_eq!(note["saved"], true);
    assert_eq!(
        query(
            &owner,
            "paper.note.list",
            json!({"paper_hash": "a".repeat(32), "lang": "en"})
        )
        .as_array()
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        query(
            &other,
            "paper.note.list",
            json!({"paper_hash": "a".repeat(32), "lang": "en"})
        )
        .as_array()
        .unwrap()
        .len(),
        0
    );
    assert_eq!(
        command(
            &owner,
            "paper.note.delete",
            "note-del-11",
            json!({"id": "note-1"})
        )["deleted"],
        true
    );

    // 4. project.recent.* (owner-isolated).
    command(
        &owner,
        "project.recent.touch",
        "recent-touch-11",
        json!({"project_path": "/owned/workspace", "last_used": 1_700_000_000}),
    );
    assert_eq!(
        query(&owner, "project.recent.list", json!({}))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        query(&other, "project.recent.list", json!({}))
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        command(&owner, "project.recent.clear", "recent-clear-11", json!({}))["deleted"],
        1
    );

    // 5. daily_cost.* (owner-isolated).
    command(
        &owner,
        "daily_cost.upsert",
        "daily-cost-11",
        json!({
            "date": "2026-12-13",
            "cost": 1.25,
            "conversations": {"c1": 1.25},
            "computed_at": 1_700_000_000,
        }),
    );
    assert_eq!(
        query(
            &owner,
            "daily_cost.month",
            json!({"year": 2026, "month": 12})
        )
        .as_array()
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        query(
            &other,
            "daily_cost.month",
            json!({"year": 2026, "month": 12})
        )
        .as_array()
        .unwrap()
        .len(),
        0
    );
    command(
        &owner,
        "daily_cost.delete",
        "daily-cost-del-11",
        json!({"date": "2026-12-13"}),
    );

    // 6. system.reclaim via command.
    let reclaimed = owner
        .command("system.reclaim", None, Some("sql-reclaim-1"), None)
        .unwrap();
    assert!(reclaimed.get("reclaimed").is_some(), "{reclaimed}");

    // 7. Unified context ledger operations run end-to-end with SQL Sidecar parity & owner isolation.
    assert!(
        NATIVE_ONLY_STORAGE_OPERATIONS.is_empty(),
        "context ledger operations now run across TofuDB and SQL authority"
    );
    let appended = command(
        &owner,
        "turn.ledger.append_group",
        "ledger-append-11",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "created_at_ms": 1_000,
            "b_hist_tokens": 20_000,
            "spans": [
                {"role": "user", "content_text": "Verify SQL sidecar unified context ledger transport."},
                {"role": "assistant", "content_text": "Ledger parity verified across all eight operations."}
            ]
        }),
    );
    assert_eq!(appended["seq_start"], 1);
    assert_eq!(appended["seq_end"], 2);

    let owner_view = query(
        &owner,
        "turn.ledger.compile_view",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "system_prompt": "Be concise."
        }),
    );
    assert!(owner_view["messages"].as_array().unwrap().len() >= 3);
    let other_view = query(
        &other,
        "turn.ledger.compile_view",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "system_prompt": "Foreign."
        }),
    );
    assert_eq!(other_view["messages"].as_array().unwrap().len(), 1);
    let spoof_ledger = other
        .query(
            "turn.ledger.compile_view",
            json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sidecar-ledger",
                "frame_id": 0
            })
            .as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(spoof_ledger.code, "database_forbidden");

    let mutated_rule = command(
        &owner,
        "turn.rule_board.mutate",
        "ledger-rule-11",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "op": "set",
            "key": "backend",
            "value": "sqlite-parity",
            "updated_by_seq": 2
        }),
    );
    assert_eq!(mutated_rule["changed"], true);

    let recalled = query(
        &owner,
        "turn.ledger.recall_span",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "seq_start": 1,
            "seq_end": 2
        }),
    );
    assert!(recalled["page_text"]
        .as_str()
        .unwrap()
        .contains("SQL sidecar unified context ledger"));

    let slice = query(
        &owner,
        "turn.compaction.load_slice",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "kind": "episode_spans",
            "seq_start": 1,
            "seq_end": 2
        }),
    );
    assert_eq!(slice["items"].as_array().unwrap().len(), 2);

    let ep = command(
        &owner,
        "turn.compaction.seal_episode",
        "ledger-seal-ep-11",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 2],
            "fallback_deterministic": true,
            "created_at_ms": 2_000,
            "b_hist_tokens": 20_000
        }),
    );
    assert_eq!(ep["episode_id"], 1);

    let era = command(
        &owner,
        "turn.compaction.seal_era",
        "ledger-seal-era-11",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [1, 1],
            "fallback_deterministic": true,
            "created_at_ms": 3_000,
            "b_hist_tokens": 20_000
        }),
    );
    assert_eq!(era["era_id"], 1);

    let entered = command(
        &owner,
        "turn.frame.fold",
        "ledger-fold-enter-11",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "op": "enter",
            "parent_frame_id": 0,
            "created_at_ms": 4_000,
            "b_hist_tokens": 20_000
        }),
    );
    let child_frame_id = entered["frame_id"].as_u64().unwrap();
    let folded = command(
        &owner,
        "turn.frame.fold",
        "ledger-fold-commit-11",
        json!({
            "conversation_id": "conv-sidecar-ledger",
            "frame_id": 0,
            "op": "fold",
            "child_frame_id": child_frame_id,
            "receipt_text": "Child frame folded cleanly over SQL Sidecar.",
            "created_at_ms": 4_100,
            "b_hist_tokens": 20_000
        }),
    );
    assert_eq!(folded["child_frame_id"], child_frame_id);

    // 8. Unknown and retired operations are rejected cleanly.
    for op in ["tofusql.query", "unknown.storage.op"] {
        let err = owner.query(op, None, None, None).unwrap_err();
        assert_eq!(err.code, "database_unsupported", "{op}");
    }

    // 9. Preserved security boundaries remain refused without their specialized proofs.
    for (op, is_cmd, payload) in [
        (
            "credential.update",
            true,
            json!({"owner_user_id": 11, "credential_id": "c1", "updates": {"name": "x"}}),
        ),
        (
            "scheduler.task.delete",
            true,
            json!({"task_id": "t1", "user_id": 11}),
        ),
        (
            "scheduler.task.update",
            true,
            json!({"task_id": "t1", "user_id": 11, "enabled": false}),
        ),
        (
            "artifact.delete",
            true,
            json!({"artifact_id": "a1", "deleted_at": 1}),
        ),
        ("queue.autopilot.list_all", false, json!({})),
        ("event.list", false, json!({"task_id": "t1"})),
    ] {
        let err = if is_cmd {
            owner
                .command(op, payload.as_object(), Some("refused-cmd"), None)
                .unwrap_err()
        } else {
            owner
                .query(op, payload.as_object(), None, None)
                .unwrap_err()
        };
        assert_eq!(err.code, "database_unsupported", "{op}");
    }
}
