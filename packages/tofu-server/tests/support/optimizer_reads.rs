//! Read existing Optimizer proposals and action evidence through the public API.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::StorageV2Client;

const OWNED: &str = "optimizer-owned-proposal";
const FOREIGN: &str = "optimizer-other-proposal";
const UNCONFIRMED: &str = "optimizer-unconfirmed-proposal";
const ALREADY_REVERTED: &str = "optimizer-proposal-with-reverted-action";
const OWNER_TOKEN: &str = "tofu_live_optimizer_fixture_owner";
const VIEWER_TOKEN: &str = "tofu_live_optimizer_fixture_viewer";
const TENANT_TOKEN: &str = "tofu_live_optimizer_fixture_other_tenant";
const EVIDENCE: &str = "/api/v4/optimizer/evidence";
const LIST: &str = "/api/v4/optimizer/proposals";

#[test]
fn sqlite_optimizer_reads_saved_owner_proposal_and_action() {
    let root = scratch("sqlite-optimizer-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let seed = |op: &str, data: Value, receipt: &str| sidecar.seed(op, data, receipt);
    seed_proposal(
        2,
        FOREIGN,
        "Foreign private proposal",
        "pending_review",
        seed,
    );
    seed_owned_proposals(seed);
    seed_cost(1, seed);
    seed_cost(2, seed);
    seed(
        "credential.create",
        credential("optimizer-other-tenant", TENANT_TOKEN, "other-tenant"),
        "optimizer-other-tenant",
    );
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let reader = Arc::new(super::swarm_dispatch::connect_authority(&root, &connection));
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_OPTIMIZER_ENABLED")
            .env_remove("OPTIMIZER_ENABLED");
    });
    assert_statuses(&server);
    seed_unconfirmed_actions(seed);
    assert_action_receipts(&server, &reader);
    let cross_tenant = json_response(
        &request_with_body(
            server.address,
            "POST",
            &format!("{LIST}/{OWNED}/approve"),
            Some(TENANT_TOKEN),
            "{}",
        ),
        403,
    );
    assert!(cross_tenant["detail"]
        .as_str()
        .unwrap()
        .contains("different storage scope"));
    let optimizer_reads_before_run = || {
        sidecar
            .authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _)| op.starts_with("optimizer."))
            .count()
    };
    let before_run = optimizer_reads_before_run();
    assert_run_now_admission(&server);
    assert_eq!(optimizer_reads_before_run(), before_run);
    let detail = format!("{LIST}/{OWNED}");
    json_response(
        &request_with_token(server.address, "GET", &detail, Some(TENANT_TOKEN)),
        403,
    );
    for (operation, payload) in [
        ("daily_cost.latest", json!({"user_id":2})),
        (
            "optimizer.action.list",
            json!({"user_id":2,"limit":15,"include_reverted":true}),
        ),
        (
            "optimizer.proposal.get",
            json!({"user_id":2,"proposal_id":FOREIGN}),
        ),
        (
            "optimizer.action.for_proposal",
            json!({"user_id":1,"tenant_id":"other-tenant","proposal_id":OWNED}),
        ),
    ] {
        let failure = reader
            .query(operation, payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(failure.code, "database_forbidden", "{failure}");
    }
    assert!(sidecar
        .authority
        .seen
        .lock()
        .unwrap()
        .iter()
        .all(|(operation, _)| {
            !operation.starts_with("optimizer.")
                || matches!(
                    operation.as_str(),
                    "optimizer.proposal.list"
                        | "optimizer.proposal.get"
                        | "optimizer.action.for_proposal"
                        | "optimizer.action.record"
                        | "optimizer.action.revert"
                        | "optimizer.action.list"
                )
        }));
    assert_evidence(&server);
    json_response(
        &request_with_token(server.address, "GET", EVIDENCE, Some(TENANT_TOKEN)),
        403,
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_optimizer_reads_saved_owner_proposal_and_action() {
    let root = scratch("tofudb-optimizer-reads");
    {
        let daemon = start_native_authority_for_owner(&root, 2, false);
        let connection = json!({"host":"127.0.0.1","port":daemon.address.port(),"token":TOKEN,"ownerId":2,"tenantId":1});
        let client = super::swarm_dispatch::connect_authority(&root, &connection);
        seed_proposal(
            2,
            FOREIGN,
            "Foreign private proposal",
            "pending_review",
            |op, data, receipt| {
                client
                    .command(op, data.as_object(), Some(receipt), None)
                    .unwrap()
            },
        );
        seed_cost(2, |op, data, receipt| {
            client
                .command(op, data.as_object(), Some(receipt), None)
                .unwrap()
        });
    }
    let daemon = serve_native_authority_for_owner(&root, 1, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &daemon);
    let client = Arc::new(client);
    seed_cost(1, |op, data, receipt| {
        client
            .command(op, data.as_object(), Some(receipt), None)
            .unwrap()
    });
    seed_owned_proposals(|op, data, receipt| {
        client
            .command(op, data.as_object(), Some(receipt), None)
            .unwrap()
    });
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_OPTIMIZER_ENABLED")
            .env_remove("OPTIMIZER_ENABLED");
    });
    assert_statuses(&server);
    seed_unconfirmed_actions(|op, data, receipt| {
        client
            .command(op, data.as_object(), Some(receipt), None)
            .unwrap()
    });
    assert_action_receipts(&server, &client);
    assert_run_now_admission(&server);
    assert_evidence(&server);
}

fn seed_cost(owner: u64, seed: impl Fn(&str, Value, &str) -> Value) {
    let conversation = if owner == 1 {
        "owned-cost"
    } else {
        "foreign-cost"
    };
    seed(
        "daily_cost.upsert",
        json!({"user_id":owner,"date":"2026-11-27","cost":12.5,"computed_at":1700000000,
            "conversations":{(conversation):{"cost":12.5}}}),
        &format!("optimizer-evidence-cost-{owner}"),
    );
}

fn assert_evidence(server: &RunningServer) {
    let read = |path, token, status| {
        json_response(
            &request_with_token(server.address, "GET", path, token),
            status,
        )
    };
    read(EVIDENCE, None, 401);
    read(EVIDENCE, Some(VIEWER_TOKEN), 403);
    read(
        "/api/v4/optimizer/evidence?window_hours=1&window_hours=2",
        Some(OWNER_TOKEN),
        400,
    );
    let result = read(
        "/api/v4/optimizer/evidence?window_hours=12",
        Some(OWNER_TOKEN),
        200,
    );
    let data = &result["data"];
    assert_eq!(data["window_hours"], 12);
    assert_eq!(
        data["source_coverage"],
        json!({
            "scheduler":"lifetime","latest_cost_date":"2026-11-27","prior_actions":"latest_receipts",
        })
    );
    assert_eq!(
        data["top_cost_conversations"],
        json!([{"conv_id":"owned-cost","cost_usd":12.5}])
    );
    assert!(
        !data["prior_actions"].as_array().unwrap().is_empty(),
        "{data}"
    );
    assert!(!data.to_string().contains("foreign-cost"));
    assert!(data["unavailable_signals"]
        .as_array()
        .unwrap()
        .contains(&json!("audit_log")));
}

fn credential(id: &str, token: &str, tenant: &str) -> Value {
    json!({
        "credential_id":id,"owner_user_id":1,"tenant_id":tenant,"name":id,"prefix":"tofu_live_",
        "secret_hash":format!("{:x}", Sha256::digest(token)),"scopes":["admin"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
    })
}

fn seed_proposal(
    owner: u64,
    id: &str,
    title: &str,
    status: &str,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    let saved = seed(
        "optimizer.proposal.create",
        json!({
            "user_id":owner,"proposal_id":id,"title":title,"rationale":"Stored proposal fixture",
            "created_at":"2026-08-14T10:00:00Z","status":status,
            "action_type":"block_search_domain","action_args":if id == "optimizer-pending" {
                r#"{"domain":"127.0.0.1","ttl_days":7}"#
            } else {
                r#"{"domain":"fixture.example"}"#
            },
            "severity":"low","confidence":0.9,"evidence":"[\"saved signal\"]",
        }),
        id,
    );
    assert_eq!(saved["proposal_id"], id);
}

fn seed_owned_proposals(seed: impl Fn(&str, Value, &str) -> Value) {
    seed(
        "credential.create",
        credential("optimizer-owned", OWNER_TOKEN, ""),
        "optimizer-owned",
    );
    let mut viewer = credential("optimizer-viewer", VIEWER_TOKEN, "");
    viewer["scopes"] = json!(["conversations"]);
    seed("credential.create", viewer, "optimizer-viewer");
    seed_proposal(1, OWNED, "Owned applied proposal", "applied", &seed);
    seed_proposal(
        1,
        "optimizer-pending",
        "Owned pending proposal",
        "pending_review",
        &seed,
    );
    let receipt = seed(
        "optimizer.action.record",
        json!({
            "user_id":1,"proposal_id":OWNED,"log_id":"optimizer-older-action",
            "applied_at":"2026-08-14T10:00:00Z","expires_at":"2026-08-15T10:00:00Z",
            "pre_metric":"{\"before\":100}",
        }),
        "optimizer-older-action",
    );
    assert_eq!(receipt["log_id"], "optimizer-older-action");
    seed(
        "optimizer.action.record",
        json!({
            "user_id":1,"proposal_id":OWNED,"log_id":"optimizer-latest-action",
            "applied_at":"2026-08-14T11:00:00Z","expires_at":"2026-08-15T11:00:00Z",
            "pre_metric":"{\"before\":10}",
        }),
        "optimizer-latest-action",
    );
    seed(
        "optimizer.action.outcome",
        json!({
            "user_id":1,"log_id":"optimizer-latest-action","recorded_at":"2026-08-15T11:00:00Z",
            "outcome_metric":"{\"after\":3}",
        }),
        "optimizer-latest-outcome",
    );
}

fn seed_unconfirmed_actions(seed: impl Fn(&str, Value, &str) -> Value) {
    seed_proposal(
        1,
        UNCONFIRMED,
        "Applied status without a receipt",
        "applied",
        &seed,
    );
    seed_proposal(
        1,
        ALREADY_REVERTED,
        "Applied status with a reverted receipt",
        "applied",
        &seed,
    );
    seed(
        "optimizer.action.record",
        json!({
            "user_id":1,"proposal_id":ALREADY_REVERTED,"log_id":"optimizer-reverted-action",
            "applied_at":"2026-08-14T11:00:00Z","expires_at":"2026-08-15T11:00:00Z",
            "pre_metric":"{}",
        }),
        "optimizer-reverted-action",
    );
    seed(
        "optimizer.action.revert",
        json!({
            "user_id":1,"log_id":"optimizer-reverted-action",
            "reverted_at":"2026-08-15T11:00:00Z","reason":"Explicit fixture revert",
        }),
        "optimizer-revert-receipt",
    );
}

fn assert_action_receipts(server: &RunningServer, storage: &Arc<StorageV2Client>) {
    let post = |proposal: &str, verb: &str, token: Option<&str>| {
        request_with_body(
            server.address,
            "POST",
            &format!("{LIST}/{proposal}/{verb}"),
            token,
            "{}",
        )
    };
    let get = |proposal: &str| {
        json_response(
            &request_with_token(
                server.address,
                "GET",
                &format!("{LIST}/{proposal}"),
                Some(OWNER_TOKEN),
            ),
            200,
        )["data"]
            .clone()
    };
    let config_dir = server.data_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_file = config_dir.join("server_config.json");
    let config =
        br#"{"search":{"fetch_skip_domains":["fixture.example","manual.fixture.example"]}}"#;
    std::fs::write(&config_file, config).unwrap();

    let applied = get(OWNED);
    json_response(&post(OWNED, "approve", None), 401);
    json_response(&post(OWNED, "approve", Some(VIEWER_TOKEN)), 403);
    json_response(&post(FOREIGN, "approve", Some(OWNER_TOKEN)), 404);
    for _ in 0..2 {
        let replay = json_response(&post(OWNED, "approve", Some(OWNER_TOKEN)), 200);
        assert_eq!(
            replay["data"],
            json!({"status":"applied","detail":"already applied"})
        );
    }
    for proposal in [UNCONFIRMED, ALREADY_REVERTED] {
        let conflict = json_response(&post(proposal, "approve", Some(OWNER_TOKEN)), 409);
        assert_eq!(conflict["code"], "optimizer_action_unconfirmed");
    }
    use tofu_contracts::optimizer_fetch_quality as quality;
    let read_domains = || {
        storage
            .query(
                quality::ACTIVE,
                json!({"user_id":1,(quality::FLAG):true}).as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(
        read_domains(),
        json!([]),
        "legacy actions do not issue native rules"
    );
    let refusal = json_response(&post(OWNED, "revert", Some(OWNER_TOKEN)), 409);
    assert_eq!(refusal["code"], "optimizer_action_unconfirmed");
    json_response(&post("optimizer-pending", "revert", Some(OWNER_TOKEN)), 400);

    let approve = || {
        json_response(
            &post("optimizer-pending", "approve", Some(OWNER_TOKEN)),
            200,
        )
    };
    let first = approve();
    assert_eq!(first["data"]["status"], "applied");
    assert_eq!(first["data"], approve()["data"]);
    assert_eq!(
        get("optimizer-pending")["action_log"]["id"],
        first["data"]["log_id"]
    );
    assert_eq!(read_domains(), json!(["127.0.0.1"]));
    use tofu_core_rs::engine::{
        cancel::CancelToken,
        tools::web::{tool_web_fetch, WebToolConfig},
        types::ToolRun,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let web_config = WebToolConfig {
        fetch_quality_settings: Some(config_file.clone()),
        fetch_quality_storage: Some(Arc::clone(storage)),
        allow_private_ips: true,
        wayback_endpoint: String::new(),
        wayback_cdx_endpoint: String::new(),
        timeout: Duration::from_secs(2),
        ..WebToolConfig::default()
    };
    let target = json!({"url":format!("http://{}", listener.local_addr().unwrap())});
    let cancel = CancelToken::new();
    let ruled = tool_web_fetch(&web_config, &target, &cancel, false);
    assert!(
        matches!(ruled, ToolRun::RefusedBeforeEntry { reason } if reason.contains("fetch_skip"))
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    let foreign = json!({"user_id":2,(quality::FLAG):true});
    assert_eq!(
        storage
            .query(quality::ACTIVE, foreign.as_object(), None, None)
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    let revert = || json_response(&post("optimizer-pending", "revert", Some(OWNER_TOKEN)), 200);
    let first = revert();
    assert_eq!(first["data"]["status"], "reverted");
    assert_eq!(first["data"], revert()["data"]);
    assert_eq!(get("optimizer-pending")["proposal"]["status"], "reverted");
    assert_eq!(read_domains(), json!([]));
    listener.set_nonblocking(false).unwrap();
    let remote = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut bytes = [0; 1024];
        assert!(stream.read(&mut bytes).unwrap() > 0);
        let body = "Verified page after rule revocation";
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let read = tool_web_fetch(&web_config, &target, &cancel, false);
    assert!(
        matches!(read, ToolRun::Finished { is_error:false, output } if output.contains("Verified page after rule revocation"))
    );
    remote.join().unwrap();
    assert_eq!(get(OWNED), applied);
    assert_eq!(std::fs::read(config_file).unwrap(), config);
}

fn assert_run_now_admission(server: &RunningServer) {
    let post = |token: Option<&str>, body: Value| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/optimizer/run-now",
            token,
            &body.to_string(),
        )
    };
    json_response(&post(None, json!({})), 401);
    json_response(&post(Some(VIEWER_TOKEN), json!({})), 403);
    json_response(&post(Some(OWNER_TOKEN), json!({"dry_run":"true"})), 400);
    json_response(&post(Some(OWNER_TOKEN), json!({"window_hours":337})), 400);
    for input in [
        json!({}),
        json!({"dry_run":true,"window_hours":12}),
        json!({"dry_run":false,"window_hours":336}),
    ] {
        let result = json_response(&post(Some(OWNER_TOKEN), input), 503);
        assert_eq!(result["code"], "optimizer_model_unavailable");
        assert!(result["data"].is_null(), "{result}");
    }
    let set_enabled = |enabled| {
        let saved = json_response(
            &request_with_body(
                server.address,
                "POST",
                "/api/v4/features",
                Some(OWNER_TOKEN),
                &json!({"optimizer_enabled":enabled}).to_string(),
            ),
            200,
        );
        assert_eq!(saved["data"]["saved"]["optimizer_enabled"], enabled);
        let flags = json_response(
            &request_with_token(server.address, "GET", "/api/v4/features", Some(OWNER_TOKEN)),
            200,
        );
        assert_eq!(flags["data"]["optimizer_enabled"], enabled);
    };
    set_enabled(false);
    let disabled = json_response(&post(Some(OWNER_TOKEN), json!({})), 403);
    assert!(disabled["detail"]
        .as_str()
        .unwrap()
        .contains("Daily Optimizer is disabled"));

    let config_dir = server.data_dir.join("config");
    std::fs::write(
        config_dir.join("config.json"),
        r#"{"optimizer_enabled":false}"#,
    )
    .unwrap();
    set_enabled(true);
    let enabled = json_response(&post(Some(OWNER_TOKEN), json!({})), 503);
    assert_eq!(enabled["code"], "optimizer_model_unavailable");

    std::fs::remove_file(config_dir.join("features.json")).unwrap();
    let disabled = json_response(&post(Some(OWNER_TOKEN), json!({})), 403);
    assert!(disabled["detail"]
        .as_str()
        .unwrap()
        .contains("Daily Optimizer is disabled"));
}

fn assert_statuses(server: &RunningServer) {
    let get = |route: &str| request_with_token(server.address, "GET", route, Some(OWNER_TOKEN));
    json_response(&request_with_token(server.address, "GET", LIST, None), 401);
    let list = json_response(&get(&format!("{LIST}?status=applied&limit=1")), 200);
    assert_eq!(list["data"]["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(list["data"]["proposals"][0]["id"], OWNED);
    assert_eq!(
        list["data"]["proposals"][0]["action_args"]["domain"],
        "fixture.example"
    );
    assert_eq!(
        list["data"]["proposals"][0]["evidence"],
        json!(["saved signal"])
    );
    let all = json_response(&get(LIST), 200);
    assert_eq!(all["data"]["proposals"].as_array().unwrap().len(), 2);
    let detail = format!("{LIST}/{OWNED}");
    let saved = json_response(&get(&detail), 200);
    assert_eq!(saved["data"]["proposal"]["id"], OWNED);
    assert_eq!(saved["data"]["action_log"]["id"], "optimizer-latest-action");
    assert_eq!(
        saved["data"]["action_log"]["pre_metric"],
        json!({"before":10})
    );
    assert_eq!(
        saved["data"]["action_log"]["outcome_metric"],
        json!({"after":3})
    );
    let missing_action = json_response(&get(&format!("{LIST}/optimizer-pending")), 200);
    assert_eq!(missing_action["data"]["action_log"], Value::Null);
    json_response(&get(&format!("{LIST}/{FOREIGN}")), 404);
    let head = request_with_token(server.address, "HEAD", &detail, Some(OWNER_TOKEN));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
}
