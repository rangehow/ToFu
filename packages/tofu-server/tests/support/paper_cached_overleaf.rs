//! Retained Overleaf discovery through both storage authorities and cached stdio MCP.
use super::knowledge_batch_upload::json_response;
use super::swarm_dispatch::connect_authority;
use super::*;
use sha2::{Digest, Sha256};
use tofu_core_rs::engine::resident::{
    ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
};
use tofu_core_rs::engine::tools::McpHostClient;
use tofu_paper::overleaf_ops::{normalize_mcp_schema_shape, resolve_overleaf_enabled_capabilities};

const DISCOVER: &str = "/api/v4/paper/documents/discover";
const OPEN: &str = "/api/v4/paper/documents/open";
const PROJECT: &str = "91b2d3207f1f24d2bd0af343";
const BEARER: &str = "tofu_live_paper_cached_overleaf_fixture";

#[test]
#[ignore = "requires native tofu-mcp-host in TOFU_MCP_CERTIFICATION_BIN and Node fixture"]
fn sqlite_paper_discovery_reopens_only_its_cached_overleaf_selection() {
    verify(true);
}

#[test]
#[ignore = "requires standalone TofuDB, native tofu-mcp-host and Node fixtures"]
fn tofudb_paper_discovery_reopens_only_its_cached_overleaf_selection() {
    verify(false);
}

fn paper_tools() -> (Vec<Value>, Value) {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../contracts/generated/paper_build_v1.json"
    ))
    .unwrap();
    let mut shapes = serde_json::Map::new();
    let mut shape = |name: &Value| {
        let name = name.as_str().unwrap();
        let mut definition = schema["$defs"][name].clone();
        definition["$defs"] = schema["$defs"].clone();
        let shaped = normalize_mcp_schema_shape(&definition).unwrap();
        shapes.insert(name.to_owned(), shaped.clone());
        shaped
    };
    let tools: Vec<Value> = schema["x-mcp-tools"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(role, spec)| {
            json!({
                "name":spec["name"],"inputSchema":shape(&spec["input"]),
                "outputSchema":shape(&spec["output"]),
                "annotations":{"readOnlyHint":role == "read","destructiveHint":false,
                    "idempotentHint":role != "build"},
                "_meta":{"tofu/paper-build":{"schema_version":1,"role":role,
                    "version_verified":false,"remote_cancel":false}},
            })
        })
        .collect();
    let catalog: Vec<_> = tools
        .iter()
        .map(|tool| tofu_mcp::bridge::index_row("paper", tool, "fixture"))
        .collect();
    let capabilities = resolve_overleaf_enabled_capabilities(&json!({
        "server_name":"paper","catalog":catalog,"roles":schema["x-mcp-tools"],
        "expected_shapes":shapes,
    }))
    .unwrap();
    (tools, capabilities)
}

fn verify(sqlite: bool) {
    let root = scratch("paper-cached-overleaf");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(native.as_ref().unwrap().address.port());
        connection["tenantId"] = json!(1);
    }
    let client = connect_authority(&root, &connection);
    let seed = |operation, payload: Value, key| {
        if let Some(sql) = &sql {
            sql.seed(operation, payload, key)
        } else {
            client
                .command(operation, payload.as_object(), Some(key), None)
                .unwrap()
        }
    };
    seed(
        "credential.create",
        json!({
            "credential_id":"paper-overleaf","owner_user_id":1,"name":"paper-overleaf",
            "prefix":"tofu_live_","secret_hash":format!("{:x}", Sha256::digest(BEARER)),
            "scopes":["tasks","usage"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        }),
        "paper-overleaf",
    );
    let source = json!({
        "source":"overleaf","mcp_server":"paper","project_id":PROJECT,
        "main_file":"sections/main.tex","label":"paper / 91b2d320 / sections/main.tex",
    });
    let registered = seed(
        "paper.document.register",
        json!({"user_id":1,"source":source}),
        "register-overleaf-fixture",
    );
    let document_id = registered["document_id"].as_str().unwrap();
    let (tools, capabilities) = paper_tools();
    let grant = json!({"mcp_server":"paper","project_id":PROJECT,
        "main_file":"sections/main.tex","capabilities":capabilities});
    let mut other_grant = grant.clone();
    other_grant["project_id"] = json!("bbbbbbbbbbbbbbbbbbbbbbbb");
    let mut stale_grant = grant.clone();
    stale_grant["capabilities"]["build"]["contract_hash"] = json!("0".repeat(64));
    let mut selected = source.clone();
    selected["document_id"] = json!(document_id);
    for (conv, settings) in [
        (
            "overleaf-current",
            json!({
                "paperDocument":selected,"paperOverleafSources":[grant,other_grant],
            }),
        ),
        (
            "overleaf-stale",
            json!({
                "paperDocument":selected,"paperOverleafSources":[stale_grant],
            }),
        ),
        (
            "overleaf-disabled",
            json!({
                "mcpEnabled":false,"paperDocument":selected,"paperOverleafSources":[grant],
            }),
        ),
        (
            "overleaf-no-choice",
            json!({"paperOverleafSources":[grant]}),
        ),
    ] {
        client
            .command(
                "conversation.create",
                json!({"conv_id":conv,"user_id":1,"settings":settings}).as_object(),
                Some(conv),
                None,
            )
            .unwrap();
    }

    let config = root.join("data/config/mcp_servers");
    std::fs::create_dir_all(&config).unwrap();
    let case = root.join("mcp-case.json");
    std::fs::write(&case, json!({"tools":tools}).to_string()).unwrap();
    let replay = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/mcp_sessions/replay_server.mjs")
        .canonicalize()
        .unwrap();
    let wire = root.join("tool-wire.log");
    let peer_state = root.join("peer-state");
    std::fs::write(
        config.join("1.json"),
        json!({"paper":{"enabled":true,"command":"node","args":[replay,case,wire,peer_state]}})
            .to_string(),
    )
    .unwrap();
    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
    handler.bind_storage_client(Arc::new(client));
    let mcp = PathBuf::from(std::env::var_os("TOFU_MCP_CERTIFICATION_BIN").unwrap())
        .canonicalize()
        .unwrap();
    handler.bind_mcp_catalog(McpHostClient::with_native_network(
        mcp,
        1,
        root.join("data/config"),
    ));
    let control = CommandControlServer::start("paper-overleaf-test", handler, None).unwrap();
    let endpoint = control.endpoint();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let ticks: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    std::fs::write(
        root.join("data/execution-service.json"),
        json!({"format":"tofu.execution-service/v1","state":"ready",
            "serviceId":endpoint.service_id,"commandControl":endpoint.to_json(),
            "pid":std::process::id(),"processStartTime":ticks})
        .to_string(),
    )
    .unwrap();

    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "private")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let post = |path, payload: Value| {
        json_response(
            &request_with_body(
                server.address,
                "POST",
                path,
                Some(BEARER),
                &payload.to_string(),
            ),
            200,
        )["data"]
            .clone()
    };
    let discover = |conv| post(DISCOVER, json!({"conv_id":conv}));
    let cold = discover("overleaf-current");
    assert!(cold["selected"].is_null(), "{cold}");
    assert!(!wire.exists(), "a read must not start MCP");
    post("/api/v4/mcp/connect", json!({"server":"paper"}));
    let cached_wire = std::fs::read(&wire).unwrap();
    let result = discover("overleaf-current");
    assert_eq!(result["selected"], selected, "{result}");
    assert_eq!(result["documents"], json!([selected]));
    assert_eq!(result["overleaf_servers"], json!([]));
    assert_eq!(result["diagnostics"], json!([]));
    let opened = post(
        OPEN,
        json!({"conv_id":"overleaf-current","source":result["selected"]}),
    );
    assert_eq!(opened["document"]["source"], selected);
    assert_eq!(opened["document"]["can_compile"], false);
    for conv in ["overleaf-stale", "overleaf-disabled", "overleaf-no-choice"] {
        let result = discover(conv);
        assert!(result["selected"].is_null(), "{result}");
        assert_eq!(result["documents"], json!([]));
        assert_eq!(result["overleaf_servers"], json!([]));
    }
    assert_eq!(
        std::fs::read(&wire).unwrap(),
        cached_wire,
        "no MCP call or list may be made by discovery/open"
    );
}
