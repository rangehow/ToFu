//! Project registration, replay, and ownership through Rust HTTP and storage.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PATH: &str = "/api/v4/automations/projects";
const MANAGER: &str = "tofu_live_automation_project_fixture_manager";
const READER: &str = "tofu_live_automation_project_fixture_reader";

#[test]
fn sqlite_automation_project_put_has_owned_cas_and_replay() {
    let root = scratch("sqlite-automation-project-put");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed(|op, body, id| sidecar.seed(op, body, id));
    let project = verify(
        root.clone(),
        json!({
            "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":1,
        }),
    );
    let client = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        1,
    )
    .unwrap();
    let owner_key = |owner, tenant: &str| {
        format!(
            "{owner}:{}:project_{:x}",
            &format!("{:x}", Sha256::digest(tenant))[..32],
            Sha256::digest(project.as_bytes())
        )
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for (owner, tenant, key) in [
        (2, "", owner_key(2, "")),
        (1, "other-tenant", owner_key(1, "other-tenant")),
        (
            1,
            "",
            format!(
                "1:{}:project_{}",
                &format!("{:x}", Sha256::digest(b""))[..32],
                "0".repeat(64)
            ),
        ),
    ] {
        let payload = json!({
            "user_id":owner,"tenant_id":tenant,"project_key":key,"expected_version":0,
            "request_id":"invalid-scope","actor_subject_id":"fixture","root":project,
            "label":"Invalid binding","active":true,"now_ms":now,
        });
        let error = client
            .command("automation.project.update", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
        let record = sidecar.query_fixture(
            "record.get",
            json!({"namespace":tofu_db::generated_tofudb_ir::AUTOMATION_TARGET_NAMESPACE,"key":key}),
        );
        assert!(record.is_null());
    }
    let canonical = owner_key(1, "");
    let record = sidecar.query_fixture(
        "record.get",
        json!({
            "namespace":tofu_db::generated_tofudb_ir::AUTOMATION_TARGET_NAMESPACE,"key":canonical,
        }),
    );
    assert_eq!(record["version"], 2);
    assert_eq!(record["value"]["label"], "Updated");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_automation_project_put_has_owned_cas_and_replay() {
    let root = scratch("tofudb-automation-project-put");
    let daemon = start_native_authority(&root, false);
    let port = daemon.address.port();
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed(|op, body, id| {
        client
            .command(op, body.as_object(), Some(id), None)
            .unwrap()
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1,"tenantId":1}),
    );
}

fn seed(command: impl Fn(&str, Value, &str) -> Value) {
    for (id, token, scopes) in [
        (
            "automation-project-manager",
            MANAGER,
            json!(["automations:read", "automations:manage"]),
        ),
        (
            "automation-project-reader",
            READER,
            json!(["automations:read"]),
        ),
    ] {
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

fn verify(root: PathBuf, connection: Value) -> String {
    let workspace = root.join("registered workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let canonical = workspace
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_AUTH_MODE", "multi-user");
    });
    let put = |token, body: Value| {
        request_with_body(server.address, "PUT", PATH, token, &body.to_string())
    };
    let body = |revision, id, label| {
        json!({
            "expectedRevision":revision,"requestId":id,"root":workspace,"label":label,"active":true,
        })
    };
    json_response(&put(None, body(0, "initial", "Initial")), 401);
    json_response(&put(Some(READER), body(0, "initial", "Initial")), 403);
    let mut forged = body(0, "initial", "Initial");
    forged["ownerId"] = json!(2);
    json_response(&put(Some(MANAGER), forged), 400);
    let mut unavailable = body(0, "initial", "Initial");
    unavailable["root"] = json!(workspace.join("absent"));
    json_response(&put(Some(MANAGER), unavailable), 400);

    let created =
        json_response(&put(Some(MANAGER), body(0, "initial", "Initial")), 200)["data"].clone();
    assert_eq!(
        created["id"],
        format!("project_{:x}", Sha256::digest(canonical.as_bytes()))
    );
    assert_eq!(created["root"], canonical);
    assert_eq!(created["revision"], 1);
    assert_eq!(created["label"], "Initial");
    assert_eq!(created["active"], true);
    let replay = json_response(&put(Some(MANAGER), body(0, "initial", "Initial")), 200);
    assert_eq!(replay["data"], created);
    json_response(
        &put(Some(MANAGER), body(0, "initial", "Changed replay")),
        409,
    );
    json_response(&put(Some(MANAGER), body(0, "stale", "Stale")), 409);

    let updated =
        json_response(&put(Some(MANAGER), body(1, "update", "Updated")), 200)["data"].clone();
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["id"], created["id"]);
    assert_eq!(updated["createdAt"], created["createdAt"]);
    assert_eq!(updated["label"], "Updated");
    let replay = json_response(&put(Some(MANAGER), body(1, "update", "Updated")), 200);
    assert_eq!(replay["data"], updated);
    canonical
}
