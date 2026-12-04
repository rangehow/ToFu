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
        let directory = tempfile::tempdir().unwrap();
        let backend =
            Arc::new(Backend::start(Config::for_data_dir(directory.path().into())).unwrap());
        let server = Server::new(backend.clone(), TOKEN.into(), false);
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
    assert!(
        query(&owner, "system.schema_version", json!({}))["projectConsultationDispatch"].is_null()
    );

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
