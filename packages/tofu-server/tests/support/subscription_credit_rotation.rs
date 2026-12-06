//! Signed Settings requests rotate the current owned companion credit link.

#![cfg(target_os = "linux")]

use super::{knowledge_batch_upload::json_response, *};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use tofu_storage_client::{ModelRoutingKnownSecrets, OwnerCredentialSource};

const ACTIONS: &str = "/api/v4/oauth/accounts/commands";
const INVENTORY: &str = "/api/v4/oauth/accounts?provider=codex";
const ADMIN: &str = "tofu_live_credit_rotation_admin_fixture";
const ACCOUNT: &str = "oa_ae5328e9a59e921e664c9ac69d1fa663";
const OLD_REFERENCE: &str = "mrs_credit_rotation_prior_fixture";
const NEW_KEY: &str = "credit-rotation-new-synthetic-only";
const ADD_KEY: &str = "credit-add-new-synthetic-only";
const FIRST_KEY: &str = "credit-first-link-synthetic-only";
const RACE_KEY: &str = "credit-rotation-race-synthetic-only";
const WRONG_WIRE_KEY: &str = "credit-rotation-wrong-wire-synthetic-only";
const BASE: &str = "https://api.openai.com/v1";
const WIRE: &str = "credit-rotation-fixture-wire";

#[test]
#[ignore = "requires Node, OpenSSL, and rustc for the offline loopback TLS catalog"]
fn sqlite_subscription_credit_rotation() {
    let root = scratch("sqlite-subscription-credit-rotation");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root.clone(),
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"}),
        "",
        |operation, payload, id| sidecar.seed(operation, payload, id),
        |operation, payload| sidecar.query_fixture(operation, payload),
    );
    let storage = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        1,
    )
    .unwrap();
    let opened = ModelRoutingKnownSecrets::new(&storage, &root.join("data/config"))
        .owner_credential_keys(1)
        .unwrap();
    assert!(opened
        .iter()
        .any(|(id, key)| id == "credit-credential" && key == NEW_KEY));
    assert!(opened
        .iter()
        .any(|(id, key)| id != "credit-credential" && key == ADD_KEY));
    let nonce = "a".repeat(32);
    let reference = format!("mrs_{nonce}");
    let rotation = format!(
        "{}{nonce}",
        tofu_storage_client::CREDIT_ROTATION_STAGE_PREFIX
    );
    for (owner, tenant, id, generation) in [
        (1, "", "generic-stage", reference.as_str()),
        (
            1,
            "",
            rotation.as_str(),
            "mrs_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ),
        (2, "", rotation.as_str(), reference.as_str()),
        (1, "foreign-tenant", rotation.as_str(), reference.as_str()),
    ] {
        let payload = json!({"owner_user_id":owner,"tenant_id":tenant,"secret_reference":generation,
            "ciphertext":"synthetic-wrong-scope","updated_at":1.0});
        let error = storage
            .command(
                "model_routing.secret.put",
                payload.as_object(),
                Some(id),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
    assert!(sidecar
        .query_fixture(
            "model_routing.secret.get",
            json!({"owner_user_id":1,"tenant_id":"",
        "secret_reference":reference})
        )
        .is_null());
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN, Node, OpenSSL, and rustc for the offline TLS catalog"]
fn tofudb_subscription_credit_rotation() {
    let root = scratch("tofudb-subscription-credit-rotation");
    let authority = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(
        root,
        connection,
        "1",
        |operation, payload, id| {
            client
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        },
        |operation, payload| {
            client
                .query(operation, payload.as_object(), None, None)
                .unwrap()
        },
    );
}

fn seed_operator(tenant: &str, command: &impl Fn(&str, Value, &str) -> Value) {
    command(
        "credential.create",
        json!({
            "credential_id":"credit-rotation-admin","owner_user_id":1,"tenant_id":tenant,
            "name":"credit-rotation-admin","prefix":"tofu_live_",
            "secret_hash":format!("{:x}", Sha256::digest(ADMIN)),
            "scopes":["admin"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1.0,
        }),
        "credit-rotation-admin",
    );
}

fn seed(tenant: &str, command: impl Fn(&str, Value, &str) -> Value) {
    seed_operator(tenant, &command);
    assert_eq!(
        command(
            "model_routing.secret.put",
            json!({
                "owner_user_id":1,"tenant_id":tenant,"secret_reference":OLD_REFERENCE,
                "ciphertext":"prior-opaque-credit-fixture","updated_at":1.0,
            }),
            "credit-rotation-old-secret"
        )["secret_reference"],
        OLD_REFERENCE
    );
    let model = json!({"creator_id":"openai","model_id":"credit-rotation-fixture"});
    assert_eq!(
        command(
            "model_routing.commit",
            json!({
                "owner_user_id":1,"tenant_id":tenant,"expected_revision":0,"updated_at":1.0,
                "document":{
                    "contract_version":"tofu.model-routing/v2","revision":1,
                    "creators":[{"creator_id":"openai","name":"OpenAI"}],
                    "models":[{"creator_id":"openai","model_id":"credit-rotation-fixture","display_name":"Fixture",
                        "capabilities":["text"], "context_window":8192}],
                    "providers":[{"provider_id":"sub_credit_codex","name":"Codex credits","scope":"owner","brand":"openai"}],
                    "provider_accesses":[{"provider_access_id":"credit-access","provider_id":"sub_credit_codex","enabled":true,"quota_policy":{}}],
                    "connections":[{"connection_id":"credit-connection","provider_access_id":"credit-access","base_url":BASE,
                        "protocol":"openai","priority":1,"enabled":true}],
                    "credentials":[{"credential_id":"credit-credential","provider_access_id":"credit-access","kind":"api_key",
                        "enabled":true,"secret_reference":OLD_REFERENCE,"key_hint":"old-fixture",
                        "authorization":{"connection_ids":["credit-connection"],"models":[model]},"quota_policy":{}}],
                    "offerings":[{"offering_id":"credit-offering","provider_access_id":"credit-access","identity_state":"confirmed",
                        "model":model,"capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":100}],
                    "deployments":[{"deployment_id":"credit-deployment","offering_id":"credit-offering","connection_id":"credit-connection",
                        "wire_model_id":WIRE,"priority":1,"max_output_tokens":256,"identity_confidence":"high","probe_status":"passed"}],
                    "subscription_accounts":[{"provider":"codex","account_id":ACCOUNT,"method":"api_credit","credential_id":"credit-credential",
                        "subject_fingerprint":"b".repeat(64),"alias":"Keep alias","is_default":true,"secret_reference":"","expires_at":0}],
                    "revocation_history":[],
                },
            }),
            "credit-rotation-link"
        )["revision"],
        1
    );
}

struct LocalCatalog {
    child: Child,
    root: PathBuf,
    proxy: String,
}

impl LocalCatalog {
    fn start(root: &Path) -> Self {
        let root = root.join("catalog");
        std::fs::create_dir(&root).unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/subscription_credit_tls");
        let compile = Command::new("rustc")
            .args(["--edition=2021", "--crate-type=cdylib"])
            .arg(fixture.join("offline_dns.rs"))
            .arg("-o")
            .arg(root.join("offline_dns.so"))
            .output()
            .unwrap();
        assert!(
            compile.status.success(),
            "{}",
            String::from_utf8_lossy(&compile.stderr)
        );
        let mut child = Command::new("node")
            .arg(fixture.join("catalog.mjs"))
            .arg(&root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line
            .trim()
            .parse::<u16>()
            .expect("local catalog proxy port");
        Self {
            child,
            root,
            proxy: format!("http://127.0.0.1:{port}"),
        }
    }

    fn configure(&self, command: &mut Command) {
        for name in [
            "http_proxy",
            "https_proxy",
            "HTTP_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NO_PROXY",
            "PROXY_BYPASS_DOMAINS",
        ] {
            command.env_remove(name);
        }
        command
            .env("HTTPS_PROXY", &self.proxy)
            .env("SSL_CERT_FILE", self.root.join("ca.pem"))
            .env_remove("TOFU_SECRET_ENCRYPTION_KEY")
            .env("LD_PRELOAD", self.root.join("offline_dns.so"));
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.root.join("calls")).unwrap_or_default()
    }
}

impl Drop for LocalCatalog {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn verify(
    root: PathBuf,
    connection: Value,
    tenant: &str,
    commit: impl Fn(&str, Value, &str) -> Value,
    query: impl Fn(&str, Value) -> Value,
) {
    seed(tenant, &commit);
    let catalog = LocalCatalog::start(&root);
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("server_config.json"), "{}").unwrap();
    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            catalog.configure(command);
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user");
        })
    };
    let server = start();
    let read = |server: &RunningServer| {
        json_response(
            &request_with_token(server.address, "GET", INVENTORY, Some(ADMIN)),
            200,
        )["data"]
            .clone()
    };
    let payload = |key: &str, revision: i64| {
        json!({"action":"reauth","provider":"codex","method":"api_credit","account_id":ACCOUNT,
        "api_key":key,"expected_revision":revision})
    };
    let send = |body: Value, token: Option<&str>| {
        let response = request_with_body(server.address, "POST", ACTIONS, token, &body.to_string());
        assert!(
            !response.contains(NEW_KEY)
                && !response.contains(RACE_KEY)
                && !response.contains(WRONG_WIRE_KEY)
                && !response.contains(ADD_KEY)
        );
        response
    };
    let boundary = || json!({"owner_user_id":1,"tenant_id":tenant});
    let raw = || query("model_routing.get", boundary())["document"].clone();
    let stored_secret = |reference: &str| {
        let mut scope = boundary();
        scope["secret_reference"] = json!(reference);
        query("model_routing.secret.get", scope)
    };
    let before = read(&server);
    assert_eq!(before["revision"], 1);
    assert_eq!(before["accounts"][0]["account_id"], ACCOUNT);
    assert_eq!(before["accounts"][0]["status"], "authorized");
    let original = raw();
    let retained_secret = stored_secret(OLD_REFERENCE);
    assert_eq!(retained_secret["secret_reference"], OLD_REFERENCE);
    json_response(&send(payload(NEW_KEY, 1), None), 401);
    json_response(&send(payload(NEW_KEY, 0), Some(ADMIN)), 409);
    let mut change_origin = payload(NEW_KEY, 1);
    change_origin["base_url"] = json!("https://fixture-invalid-origin.invalid/v1");
    json_response(&send(change_origin, Some(ADMIN)), 400);
    assert_eq!(catalog.calls(), "");
    json_response(&send(payload(WRONG_WIRE_KEY, 1), Some(ADMIN)), 400);
    assert_eq!(catalog.calls(), "unrelated\n");
    assert_eq!(raw(), original);

    let competing_write = std::thread::scope(|test| {
        let contender = test.spawn(|| send(payload(RACE_KEY, 1), Some(ADMIN)));
        let deadline = Instant::now() + Duration::from_secs(7);
        while !catalog.calls().contains("race\n") {
            assert!(
                Instant::now() < deadline,
                "catalog did not observe the racing verification"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut document = original.clone();
        document["revision"] = json!(2);
        document["subscription_accounts"][0]["alias"] = json!("Updated concurrently");
        let committed = commit(
            "model_routing.commit",
            json!({"owner_user_id":1,"tenant_id":tenant,
            "document":document,"expected_revision":1,"updated_at":2.0}),
            "credit-rotation-competing-write",
        );
        assert_eq!(committed["revision"], 2);
        std::fs::write(catalog.root.join("release"), []).unwrap();
        json_response(&contender.join().unwrap(), 409);
        document
    });
    assert_eq!(raw(), competing_write);
    assert_eq!(stored_secret(OLD_REFERENCE), retained_secret);
    let references = query("model_routing.secret.list", boundary());
    assert_eq!(references.as_array().unwrap().len(), 1);
    let rotated = send(payload(NEW_KEY, 2), Some(ADMIN));
    assert_eq!(json_response(&rotated, 200)["data"], json!({"revision":3}));
    assert_eq!(catalog.calls(), "unrelated\nrace\naccepted\n");
    let after = raw();
    let reference = after["credentials"][0]["secret_reference"]
        .as_str()
        .unwrap();
    assert!(reference.starts_with("mrs_") && reference != OLD_REFERENCE);
    let ciphertext = stored_secret(reference);
    assert!(ciphertext["ciphertext"]
        .as_str()
        .unwrap()
        .starts_with("gAAAA"));
    assert!(!ciphertext.to_string().contains(NEW_KEY));
    assert!(stored_secret(OLD_REFERENCE).is_null());
    let mut expected = competing_write;
    expected["revision"] = json!(3);
    expected["credentials"][0]["secret_reference"] = json!(reference);
    expected["credentials"][0]["key_hint"] = after["credentials"][0]["key_hint"].clone();
    expected["subscription_accounts"][0]["subject_fingerprint"] = json!(
        tofu_oauth::accounts::credit_subject_fingerprint("codex", NEW_KEY, BASE)
    );
    assert_eq!(after, expected);
    let attach = |api_key: &str, revision: i64| {
        json!({"action":"add","provider":"codex","method":"api_credit",
        "api_key":api_key,"alias":" Backup credit ","expected_revision":revision})
    };
    let added = send(attach(ADD_KEY, 3), Some(ADMIN));
    assert!(!added.contains(ADD_KEY));
    let receipt = json_response(&added, 200);
    assert_eq!(receipt["data"]["revision"], 4);
    let new_account = receipt["data"]["account_id"].as_str().unwrap();
    assert_ne!(new_account, ACCOUNT);
    let attached = raw();
    for field in [
        "providers",
        "provider_accesses",
        "connections",
        "offerings",
        "deployments",
        "models",
        "creators",
    ] {
        assert_eq!(attached[field], expected[field]);
    }
    assert_eq!(attached["credentials"][0], expected["credentials"][0]);
    assert_eq!(
        attached["subscription_accounts"][0],
        expected["subscription_accounts"][0]
    );
    assert_eq!(
        attached["subscription_accounts"][1]["account_id"],
        new_account
    );
    assert_eq!(
        attached["subscription_accounts"][1]["alias"],
        "Backup credit"
    );
    assert_eq!(attached["subscription_accounts"][1]["is_default"], false);
    let next_reference = attached["credentials"][1]["secret_reference"]
        .as_str()
        .unwrap();
    assert!(stored_secret(next_reference)["ciphertext"]
        .as_str()
        .unwrap()
        .starts_with("gAAAA"));
    assert_ne!(next_reference, reference);
    assert_eq!(catalog.calls(), "unrelated\nrace\naccepted\nadded\n");
    json_response(&send(attach(ADD_KEY, 4), Some(ADMIN)), 409);
    assert_eq!(catalog.calls(), "unrelated\nrace\naccepted\nadded\n");
    assert_eq!(raw(), attached);
    drop(server);

    let cold = start();
    let stored = read(&cold);
    assert_eq!(stored["revision"], 4);
    assert_eq!(stored["accounts"][0]["account_id"], ACCOUNT);
    assert_eq!(stored["accounts"][0]["alias"], "Updated concurrently");
    assert_eq!(stored["accounts"][0]["is_default"], true);
    assert_eq!(stored["accounts"][1]["account_id"], new_account);
    assert!(!stored.to_string().contains(reference));
    let mut multiple_wires = attached;
    let mut unverified_wire = multiple_wires["deployments"][0].clone();
    unverified_wire["deployment_id"] = json!("unverified-companion-deployment");
    unverified_wire["wire_model_id"] = json!("unverified-companion-wire");
    multiple_wires["deployments"]
        .as_array_mut()
        .unwrap()
        .push(unverified_wire);
    multiple_wires["revision"] = json!(5);
    let committed = commit(
        "model_routing.commit",
        json!({"owner_user_id":1,"tenant_id":tenant,
        "document":multiple_wires,"expected_revision":4,"updated_at":3.0}),
        "credit-add-multiple-wires",
    );
    assert_eq!(committed["revision"], 5);
    let refusal = request_with_body(
        cold.address,
        "POST",
        ACTIONS,
        Some(ADMIN),
        &attach("credit-add-unverified-synthetic-only", 5).to_string(),
    );
    json_response(&refusal, 400);
    assert_eq!(raw(), multiple_wires);
    assert_eq!(catalog.calls(), "unrelated\nrace\naccepted\nadded\n");
}

#[test]
#[ignore = "requires Node, OpenSSL, and rustc for the offline loopback TLS catalog"]
fn sqlite_subscription_credit_first_link() {
    let root = scratch("sqlite-subscription-credit-first-link");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify_first_link(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"}),
        "",
        |op, payload, id| sidecar.seed(op, payload, id),
        |op, payload| sidecar.query_fixture(op, payload),
    );
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN, Node, OpenSSL, and rustc for the offline TLS catalog"]
fn tofudb_subscription_credit_first_link() {
    let root = scratch("tofudb-subscription-credit-first-link");
    let authority = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_first_link(
        root,
        connection,
        "1",
        |op, payload, id| {
            client
                .command(op, payload.as_object(), Some(id), None)
                .unwrap()
        },
        |op, payload| client.query(op, payload.as_object(), None, None).unwrap(),
    );
}

fn verify_first_link(
    root: PathBuf,
    connection: Value,
    tenant: &str,
    commit: impl Fn(&str, Value, &str) -> Value,
    query: impl Fn(&str, Value) -> Value,
) {
    seed_operator(tenant, &commit);
    let mut input = json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"openai","name":"OpenAI"}],
        "models":[{"creator_id":"openai","model_id":"gpt-4.1-mini","display_name":"GPT-4.1 mini",
            "capabilities":["text","vision"],"context_window":1047576,"registration_state":"ready",
            "inference_profile":{"reasoning":{"support":"unsupported","wire_format":"none"}}}],
        "providers":[],"provider_accesses":[],"connections":[],"credentials":[],"offerings":[],
        "deployments":[],"subscription_accounts":[],"revocation_history":[],
    });
    assert_eq!(
        commit(
            "model_routing.commit",
            json!({"owner_user_id":1,"tenant_id":tenant,
        "expected_revision":0,"updated_at":1.0,"document":input}),
            "credit-first-registration"
        )["revision"],
        1
    );
    let catalog = LocalCatalog::start(&root);
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("server_config.json"), "{}").unwrap();
    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            catalog.configure(command);
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env(
                    "TOFU_PROJECT_PATH",
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../..")
                        .canonicalize()
                        .unwrap(),
                );
        })
    };
    let server = start();
    let inventory = |server: &RunningServer| {
        json_response(
            &request_with_token(server.address, "GET", INVENTORY, Some(ADMIN)),
            200,
        )["data"]
            .clone()
    };
    assert_eq!(inventory(&server)["accounts"], json!([]));
    let mut body = json!({"action":"add","provider":"codex","method":"api_credit","api_key":FIRST_KEY,
        "alias":"First official key","expected_revision":1});
    let incomplete = request_with_body(
        server.address,
        "POST",
        ACTIONS,
        Some(ADMIN),
        &body.to_string(),
    );
    assert_eq!(
        json_response(&incomplete, 400)["code"],
        "subscription_account_supply_unavailable"
    );
    assert_eq!(catalog.calls(), "");
    let references = query(
        "model_routing.secret.list",
        json!({"owner_user_id":1,"tenant_id":tenant}),
    );
    assert_eq!(references, json!([]));
    input["models"][0]["quality_rank"] = json!(30);
    input["revision"] = json!(2);
    assert_eq!(
        commit(
            "model_routing.commit",
            json!({"owner_user_id":1,"tenant_id":tenant,
        "expected_revision":1,"updated_at":2.0,"document":input}),
            "credit-first-complete-registration"
        )["revision"],
        2
    );
    body["expected_revision"] = json!(2);
    let reply = request_with_body(
        server.address,
        "POST",
        ACTIONS,
        Some(ADMIN),
        &body.to_string(),
    );
    assert!(!reply.contains(FIRST_KEY));
    let added = json_response(&reply, 200)["data"].clone();
    assert_eq!(added["revision"], 3);
    assert!(added["account_id"].as_str().is_some());
    assert_eq!(catalog.calls(), "first-link\n");
    let snapshot = query(
        "model_routing.get",
        json!({"owner_user_id":1,"tenant_id":tenant}),
    )["document"]
        .clone();
    assert_eq!(snapshot["models"], input["models"]);
    assert_eq!(snapshot["creators"], input["creators"]);
    assert_eq!(snapshot["providers"][0]["provider_id"], "sub_credit_codex");
    assert_eq!(snapshot["connections"][0]["base_url"], BASE);
    assert_eq!(snapshot["connections"][0]["protocol"], "openai_chat");
    assert_eq!(snapshot["offerings"][0]["identity_state"], "confirmed");
    assert_eq!(
        snapshot["offerings"][0]["model"]["model_id"],
        "gpt-4.1-mini"
    );
    assert_eq!(snapshot["deployments"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["deployments"][0]["wire_model_id"], "gpt-4.1-mini");
    assert_eq!(snapshot["deployments"][0]["probe_status"], "unprobed");
    assert_eq!(
        snapshot["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let secret = query(
        "model_routing.secret.get",
        json!({"owner_user_id":1,"tenant_id":tenant,
        "secret_reference":snapshot["credentials"][0]["secret_reference"]}),
    );
    assert!(secret["ciphertext"].as_str().unwrap().starts_with("gAAAA"));
    assert!(!secret.to_string().contains(FIRST_KEY));
    assert_eq!(
        snapshot["subscription_accounts"][0]["account_id"],
        added["account_id"]
    );
    assert_eq!(snapshot["subscription_accounts"][0]["is_default"], true);
    drop(server);
    let restarted = start();
    let cold = inventory(&restarted);
    assert_eq!(cold["revision"], 3);
    assert_eq!(cold["accounts"][0]["account_id"], added["account_id"]);
    assert_eq!(cold["accounts"][0]["alias"], "First official key");
    body["expected_revision"] = json!(3);
    let duplicate = request_with_body(
        restarted.address,
        "POST",
        ACTIONS,
        Some(ADMIN),
        &body.to_string(),
    );
    json_response(&duplicate, 409);
    assert_eq!(catalog.calls(), "first-link\n");
}

#[test]
#[ignore = "requires Node, OpenSSL, and rustc for offline Kimi Code catalog"]
fn sqlite_kimi_code_key_enrollment() {
    sqlite_kimi_code_key_case(None);
}

#[test]
#[ignore = "requires Node, OpenSSL, and rustc for offline Kimi Code catalog"]
fn sqlite_kimi_code_key_add_second() {
    sqlite_kimi_code_key_case(Some(KimiFollowup::AddSecond));
}

#[test]
#[ignore = "requires Node, OpenSSL, and rustc for offline Kimi Code catalog"]
fn sqlite_kimi_code_key_reauth() {
    sqlite_kimi_code_key_case(Some(KimiFollowup::Reauth));
}

fn sqlite_kimi_code_key_case(followup: Option<KimiFollowup>) {
    let root = scratch("sqlite-kimi-code-key-enrollment");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify_kimi_code_key(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"}),
        "",
        followup,
        |op, payload, id| sidecar.seed(op, payload, id),
        |op, payload| sidecar.query_fixture(op, payload),
    );
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN, Node, OpenSSL, and rustc for offline Kimi Code catalog"]
fn tofudb_kimi_code_key_enrollment() {
    tofudb_kimi_code_key_case(None);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN, Node, OpenSSL, and rustc for offline Kimi Code catalog"]
fn tofudb_kimi_code_key_add_second() {
    tofudb_kimi_code_key_case(Some(KimiFollowup::AddSecond));
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN, Node, OpenSSL, and rustc for offline Kimi Code catalog"]
fn tofudb_kimi_code_key_reauth() {
    tofudb_kimi_code_key_case(Some(KimiFollowup::Reauth));
}

fn tofudb_kimi_code_key_case(followup: Option<KimiFollowup>) {
    let root = scratch("tofudb-kimi-code-key-enrollment");
    let authority = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
    "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_kimi_code_key(
        root,
        connection,
        "1",
        followup,
        |op, payload, id| {
            client
                .command(op, payload.as_object(), Some(id), None)
                .unwrap()
        },
        |op, payload| client.query(op, payload.as_object(), None, None).unwrap(),
    );
}

enum KimiFollowup {
    AddSecond,
    Reauth,
}

fn verify_kimi_code_key(
    root: PathBuf,
    connection: Value,
    tenant: &str,
    followup: Option<KimiFollowup>,
    commit: impl Fn(&str, Value, &str) -> Value,
    query: impl Fn(&str, Value) -> Value,
) {
    const KEY: &str = "kimi-plan-first-synthetic-only";
    const INVENTORY: &str = "/api/v4/oauth/accounts?provider=kimi";
    seed_operator(tenant, &commit);
    let catalog = LocalCatalog::start(&root);
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("server_config.json"), "{}").unwrap();
    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            catalog.configure(command);
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env("TOFU_AUTH_MODE", "multi-user")
                .env(
                    "TOFU_PROJECT_PATH",
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../..")
                        .canonicalize()
                        .unwrap(),
                );
        })
    };
    let inventory = |server: &RunningServer| {
        json_response(
            &request_with_token(server.address, "GET", INVENTORY, Some(ADMIN)),
            200,
        )["data"]
            .clone()
    };
    let server = start();
    assert_eq!(inventory(&server)["accounts"], json!([]));
    let body = json!({"action":"add","provider":"kimi","method":"api_key","api_key":KEY,
        "alias":"Kimi Code membership","expected_revision":0});
    let scope = json!({"owner_user_id":1,"tenant_id":tenant});
    let post = |payload: &Value| {
        request_with_body(
            server.address,
            "POST",
            ACTIONS,
            Some(ADMIN),
            &payload.to_string(),
        )
    };
    let mut wrong_origin = body.clone();
    wrong_origin["base_url"] = json!("https://api.moonshot.ai/v1");
    json_response(&post(&wrong_origin), 400);
    assert_eq!(catalog.calls(), "");
    let mut wrong_key = body.clone();
    wrong_key["api_key"] = json!("kimi-plan-invalid-synthetic-only");
    json_response(&post(&wrong_key), 400);
    let mut wrong_wire = body.clone();
    wrong_wire["api_key"] = json!("kimi-plan-wrong-wire-synthetic-only");
    json_response(&post(&wrong_wire), 400);
    assert_eq!(catalog.calls(), "kimi-rejected\nkimi-wrong-wire\n");
    assert_eq!(query("model_routing.get", scope.clone()), Value::Null);
    assert_eq!(query("model_routing.secret.list", scope.clone()), json!([]));
    let reply = request_with_body(
        server.address,
        "POST",
        ACTIONS,
        Some(ADMIN),
        &body.to_string(),
    );
    assert!(!reply.contains(KEY));
    let added = json_response(&reply, 200)["data"].clone();
    assert_eq!(added["revision"], 1);
    let snapshot = query("model_routing.get", scope.clone());
    let document = &snapshot["document"];
    assert_eq!(document["providers"][0]["provider_id"], "kimi_code");
    assert_eq!(
        document["connections"][0]["base_url"],
        "https://api.kimi.com/coding/v1"
    );
    assert_eq!(document["models"][0]["registration_state"], "ready");
    assert_eq!(document["models"][0]["creator_id"], "moonshot");
    assert_eq!(document["models"][0]["context_window"], 1048576);
    assert_eq!(document["offerings"][0]["context_window"], 262144);
    assert_eq!(document["deployments"].as_array().unwrap().len(), 1);
    assert_eq!(document["deployments"][0]["wire_model_id"], "k3.1-pro");
    assert_eq!(document["deployments"][0]["probe_status"], "unprobed");
    assert_eq!(
        document["credentials"][0]["authorization"]["models"],
        json!([
            {"creator_id":"moonshot","model_id":"kimi-k3.1-pro"}
        ])
    );
    assert_eq!(
        document["subscription_accounts"][0]["provider"],
        "kimi_code"
    );
    let mut reference = scope.clone();
    reference["secret_reference"] = document["credentials"][0]["secret_reference"].clone();
    let secret = query("model_routing.secret.get", reference);
    assert!(secret["ciphertext"].as_str().unwrap().starts_with("gAAAA"));
    assert!(!secret.to_string().contains(KEY));
    assert_eq!(
        catalog.calls(),
        "kimi-rejected\nkimi-wrong-wire\nkimi-first\n"
    );

    drop(server);
    let restarted = start();
    let cold = inventory(&restarted);
    assert_eq!(cold["revision"], 1);
    assert_eq!(cold["accounts"][0]["account_id"], added["account_id"]);
    assert_eq!(cold["accounts"][0]["method"], "api_key");
    assert_eq!(cold["accounts"][0]["status"], "authorized");
    let mut duplicate = body.clone();
    duplicate["expected_revision"] = json!(1);
    json_response(
        &request_with_body(
            restarted.address,
            "POST",
            ACTIONS,
            Some(ADMIN),
            &duplicate.to_string(),
        ),
        409,
    );
    assert_eq!(
        catalog.calls(),
        "kimi-rejected\nkimi-wrong-wire\nkimi-first\n"
    );
    assert_eq!(query("model_routing.get", scope.clone()), snapshot);

    let Some(followup) = followup else {
        return;
    };
    let mut reference = scope.clone();
    reference["secret_reference"] = document["credentials"][0]["secret_reference"].clone();
    let call = |payload: &Value| {
        request_with_body(
            restarted.address,
            "POST",
            ACTIONS,
            Some(ADMIN),
            &payload.to_string(),
        )
    };
    let mut next = duplicate.clone();
    next["api_key"] = json!("kimi-plan-followup-synthetic-only");
    next["alias"] = json!("Follow-up key");
    if matches!(followup, KimiFollowup::Reauth) {
        next["action"] = json!("reauth");
        next["account_id"] = added["account_id"].clone();
    }
    let new = json_response(&call(&next), 200)["data"].clone();
    assert_eq!(new["revision"], 2);
    assert_eq!(
        catalog.calls(),
        "kimi-rejected\nkimi-wrong-wire\nkimi-first\nkimi-followup\n"
    );
    let updated = query("model_routing.get", scope.clone())["document"].clone();
    for key in [
        "creators",
        "models",
        "providers",
        "provider_accesses",
        "connections",
        "offerings",
        "deployments",
    ] {
        assert_eq!(updated[key], document[key], "preserved {key}");
    }
    match followup {
        KimiFollowup::AddSecond => {
            assert_eq!(updated["credentials"][0], document["credentials"][0]);
            assert_eq!(updated["credentials"].as_array().unwrap().len(), 2);
            assert_eq!(
                updated["subscription_accounts"][0],
                document["subscription_accounts"][0]
            );
            assert_eq!(updated["subscription_accounts"][1]["is_default"], false);
            assert_ne!(new["account_id"], added["account_id"]);
            assert!(query("model_routing.secret.get", reference)["ciphertext"].is_string());
        }
        KimiFollowup::Reauth => {
            assert_eq!(updated["credentials"].as_array().unwrap().len(), 1);
            assert_eq!(
                updated["credentials"][0]["credential_id"],
                document["credentials"][0]["credential_id"]
            );
            assert_ne!(
                updated["credentials"][0]["secret_reference"],
                document["credentials"][0]["secret_reference"]
            );
            assert_eq!(
                updated["subscription_accounts"][0]["account_id"],
                added["account_id"]
            );
            assert_eq!(updated["subscription_accounts"][0]["is_default"], true);
            assert_eq!(
                updated["subscription_accounts"][0]["alias"],
                "Follow-up key"
            );
            assert_eq!(query("model_routing.secret.get", reference), Value::Null);
        }
    }
    let last = updated["credentials"].as_array().unwrap().last().unwrap();
    assert_eq!(
        last["authorization"],
        document["credentials"][0]["authorization"]
    );
    let mut replacement = scope.clone();
    replacement["secret_reference"] = last["secret_reference"].clone();
    let new_secret = query("model_routing.secret.get", replacement);
    assert!(new_secret["ciphertext"]
        .as_str()
        .unwrap()
        .starts_with("gAAAA"));
    assert!(!new_secret
        .to_string()
        .contains("kimi-plan-followup-synthetic-only"));

    json_response(&call(&next), 409);
    let mut different_account = next.clone();
    different_account["action"] = json!("reauth");
    different_account["expected_revision"] = json!(2);
    different_account["api_key"] = json!("kimi-plan-unused-synthetic-only");
    different_account["account_id"] = json!("oa_0123456789abcdef0123456789abcdef");
    json_response(&call(&different_account), 404);
    assert_eq!(
        catalog.calls(),
        "kimi-rejected\nkimi-wrong-wire\nkimi-first\nkimi-followup\n"
    );
    drop(restarted);
    let reloaded = inventory(&start());
    assert_eq!(reloaded["revision"], 2);
    assert_eq!(reloaded["default_account_id"], added["account_id"]);
}
