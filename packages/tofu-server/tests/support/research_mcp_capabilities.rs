//! Public Research capability reads over the native MCP catalog.
use super::knowledge_batch_upload::json_response;
use super::*;

const CAPABILITIES: &str = "/api/v4/research/capabilities";

fn owner_mcp_config(root: &Path, config: Value) {
    let directory = root.join("data/config/mcp_servers");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("1.json"), config.to_string()).unwrap();
}

#[test]
fn research_capabilities_explicitly_reports_unavailable_enabled_mcp_inventory() {
    let authority = fake_authority();
    let server = start_server_with(
        "research-mcp-unavailable",
        authority.port,
        |root, command| {
            command.env("TOFU_PROCESS_ROLE", "api");
            owner_mcp_config(root, json!({"compute":{"enabled":true}}));
        },
    );
    let response = json_response(&get(server.address, CAPABILITIES), 503);
    assert_eq!(response["code"], "mcp_runtime_unavailable");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires native tofu-mcp-host in TOFU_MCP_CERTIFICATION_BIN and Node fixture"]
fn research_capabilities_reads_only_the_cached_live_owner_catalog() {
    use sha2::{Digest, Sha256};
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistry, CommandControlClient, CommandControlServer, ResidentControlHandler,
    };
    use tofu_core_rs::engine::tools::McpHostClient;
    let root = scratch("research-mcp-live");
    let authority = manual_compaction_sql::Sidecar::start(&root);
    for (key, owner, tenant) in [
        ("owner-scope", 1, ""),
        ("different-owner", 2, ""),
        ("different-tenant", 1, "2"),
        ("noncanonical-tenant", 1, "01"),
    ] {
        let token = format!("tofu_live_research_mcp_{key}");
        authority.seed("credential.create", json!({
            "credential_id":key, "owner_user_id":owner, "tenant_id":tenant,
            "name":key, "prefix":key, "secret_hash":format!("{:x}", Sha256::digest(token.as_bytes())),
            "scopes":["usage"], "rate_limit_rpm":0, "rate_limit_tpd":0, "created_at":1,
        }), key);
    }
    let connection = json!({
        "host":"127.0.0.1","port":authority.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let config = root.join("fixture-connection.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let storage = tofu_front_host::storage_auth::open_storage_client(&config, 1).unwrap();
    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
    handler.bind_storage_client(storage);
    let binary = PathBuf::from(std::env::var_os("TOFU_MCP_CERTIFICATION_BIN").unwrap());
    let mcp = McpHostClient::with_native_network(binary, 1, root.join("data/config"));
    handler.bind_mcp_catalog(mcp.clone());
    let control = CommandControlServer::start("research-mcp-test", handler, None).unwrap();
    let endpoint = control.endpoint();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let ticks = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let state = root.join("data/execution-service.json");
    let mut incarnation = json!({
        "format":"tofu.execution-service/v1","state":"ready","serviceId":endpoint.service_id,
        "commandControl":endpoint.to_json(),"pid":std::process::id(),"processStartTime":ticks,
    });
    std::fs::write(&state, incarnation.to_string()).unwrap();

    let case = root.join("mcp-case.json");
    let tool = |name| {
        json!({
            "name":name,"description":"Read an owner-scoped literature database",
            "inputSchema":{"type":"object","properties":{"query":{"type":"string"}}},
            "annotations":{"readOnlyHint":true},
        })
    };
    std::fs::write(
        &case,
        json!({"tools":[tool("search"),tool("disabled")]}).to_string(),
    )
    .unwrap();
    let replay = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/mcp_sessions/replay_server.mjs")
        .canonicalize()
        .unwrap();
    let wire = root.join("tool-wire.log");
    let settings = json!({
        "enabled":true,"command":"node","args":[replay,case,wire],"disabled_tools":["disabled"],
    });
    owner_mcp_config(&root, json!({"fixture":settings}));
    std::fs::write(
        root.join("data/config/mcp_servers/2.json"),
        r#"{"other":{"enabled":true}}"#,
    )
    .unwrap();
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    let read = || {
        request_with_token(
            server.address,
            "GET",
            CAPABILITIES,
            Some("tofu_live_research_mcp_owner-scope"),
        )
    };

    // A GET may never start a child to obtain a catalog.
    assert_eq!(
        json_response(&read(), 503)["code"],
        "mcp_runtime_unavailable"
    );
    assert!(!wire.exists());

    mcp.request("tool_safety", json!({"owner_user_id": 1}), None)
        .unwrap();
    assert_eq!(
        json_response(&read(), 503)["code"],
        "mcp_runtime_unavailable"
    );
    assert!(!wire.exists());

    // The normal MCP lifecycle populates the owner's bridge over real stdio.
    mcp.request(
        "connect_server",
        json!({"owner_user_id":1,"name":"fixture","config":settings}),
        None,
    )
    .unwrap();
    let baseline = std::fs::read_to_string(&wire).unwrap();
    assert!(baseline.contains("\"method\":\"tools/list\""));
    assert!(!baseline.contains("\"method\":\"tools/call\""));
    let body = json_response(&read(), 200);
    let catalog = &body["data"]["catalog"];
    assert_eq!(catalog["contract_version"], "tofu.research-capabilities/v1");
    assert_eq!(catalog["tools"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["tools"][0]["name"], "mcp__fixture__search");
    assert_eq!(
        catalog["tools"][0]["input_schema"]["properties"]["query"]["type"],
        "string"
    );
    assert_ne!(
        catalog["fingerprint"],
        tofu_research::research::discovery_lit::build_capability_catalog_from_rows(&[])
            ["fingerprint"]
    );
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);
    let foreign_owner = request_with_token(
        server.address,
        "GET",
        CAPABILITIES,
        Some("tofu_live_research_mcp_different-owner"),
    );
    json_response(&foreign_owner, 401);
    for key in ["different-tenant", "noncanonical-tenant"] {
        let token = format!("tofu_live_research_mcp_{key}");
        let foreign_tenant = request_with_token(server.address, "GET", CAPABILITIES, Some(&token));
        assert_eq!(
            json_response(&foreign_tenant, 503)["code"],
            "mcp_runtime_unavailable"
        );
    }
    json_response(&get(server.address, CAPABILITIES), 401);
    for (owner, tenant) in [(2, json!(null)), (1, json!(1)), (1, json!(2))] {
        assert_eq!(
            CommandControlClient::call(
                endpoint,
                "mcp_catalog_snapshot",
                "",
                owner,
                json!({"tenantId":tenant}),
                None,
            )
            .unwrap_err()
            .code,
            "control_unavailable",
        );
    }

    // A published socket with the wrong process incarnation cannot authorize a read.
    incarnation["processStartTime"] = json!(ticks + 1);
    std::fs::write(&state, incarnation.to_string()).unwrap();
    assert_eq!(
        json_response(&read(), 503)["code"],
        "mcp_runtime_unavailable"
    );
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), baseline);
    mcp.close();
}
