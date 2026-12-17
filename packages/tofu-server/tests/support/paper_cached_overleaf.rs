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
const SELECT: &str = "/api/v4/paper/documents/select";
const PROJECT: &str = "91b2d3207f1f24d2bd0af343";
const ALTERNATE_PROJECT: &str = "ca9fe44d27ac9a9d8bc3a06a";
const BEARER: &str = "tofu_live_paper_cached_overleaf_fixture";
const ADMIN_BEARER: &str = "tofu_admin_paper_cached_overleaf_fixture";
const FOREIGN_TENANT_BEARER: &str = "tofu_live_paper_cached_overleaf_wrong_tenant";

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
    for (key, prefix, token, tenant, scopes) in [
        (
            "paper-overleaf",
            "tofu_live_",
            BEARER,
            if sqlite { "" } else { "1" },
            json!(["tasks", "usage"]),
        ),
        (
            "paper-overleaf-admin",
            "tofu_admin_",
            ADMIN_BEARER,
            if sqlite { "" } else { "1" },
            json!(["admin"]),
        ),
        (
            "paper-overleaf-foreign",
            "tofu_live_",
            FOREIGN_TENANT_BEARER,
            "2",
            json!(["tasks", "usage"]),
        ),
    ] {
        seed(
            "credential.create",
            json!({
                "credential_id":key,"owner_user_id":1,"name":key,"tenant_id":tenant,
                "prefix":prefix,"secret_hash":format!("{:x}", Sha256::digest(token)),
                "scopes":scopes,"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            key,
        );
    }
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
    let alternate_source = json!({
        "source":"overleaf","mcp_server":"paper","project_id":ALTERNATE_PROJECT,
        "main_file":null,"label":"paper / ca9fe44d",
    });
    let alternate = seed(
        "paper.document.register",
        json!({"user_id":1,"source":alternate_source}),
        "register-overleaf-alternate",
    );
    let alternate_selected = alternate["source"].clone();
    let (tools, capabilities) = paper_tools();
    let grant = json!({"mcp_server":"paper","project_id":PROJECT,
        "main_file":"sections/main.tex","capabilities":capabilities});
    let mut other_grant = grant.clone();
    other_grant["project_id"] = json!("bbbbbbbbbbbbbbbbbbbbbbbb");
    let mut stale_grant = grant.clone();
    stale_grant["capabilities"]["build"]["contract_hash"] = json!("0".repeat(64));
    let alternate_grant = json!({"mcp_server":"paper","project_id":ALTERNATE_PROJECT,
        "main_file":null,"capabilities":capabilities});
    let switch_grants = json!([grant, alternate_grant]);
    let mut selected = source.clone();
    selected["document_id"] = json!(document_id);
    let mut unresolved = selected.clone();
    unresolved["project_id"] = other_grant["project_id"].clone();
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
        (
            "overleaf-unresolved",
            json!({"paperDocument":unresolved,"paperOverleafSources":[other_grant]}),
        ),
        (
            "overleaf-switch",
            json!({"paperDocument":selected,"paperOverleafSources":switch_grants}),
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
    let client = Arc::new(client);
    handler.bind_storage_client(Arc::clone(&client));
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
    json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/mcp/connect",
            Some(BEARER),
            &json!({"server":"paper"}).to_string(),
        ),
        403,
    );
    json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/mcp/connect",
            Some(ADMIN_BEARER),
            &json!({"server":"paper"}).to_string(),
        ),
        200,
    );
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
    let choices_before = discover("overleaf-switch");
    let switch = json!({
        "conv_id":"overleaf-switch","source":"overleaf","mcp_server":"paper",
        "project_id":ALTERNATE_PROJECT,"main_file":null,
    });
    for _ in 0..2 {
        assert_eq!(post(SELECT, switch.clone())["selected"], alternate_selected);
    }
    assert_eq!(
        choices_before["documents"],
        json!([selected, alternate_selected])
    );
    assert_eq!(choices_before["selected"], selected);
    let reopened = discover("overleaf-switch");
    assert_eq!(reopened["documents"], json!([selected, alternate_selected]));
    assert_eq!(reopened["selected"], alternate_selected);
    assert_eq!(reopened["overleaf_servers"], json!([]));
    let opened = post(
        OPEN,
        json!({"conv_id":"overleaf-switch","source":reopened["selected"]}),
    );
    assert_eq!(opened["document"]["source"], alternate_selected);
    let settings = client
        .query(
            "conversation.get",
            json!({"conv_id":"overleaf-switch","user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    let settings = &settings.get("metadata").unwrap_or(&settings)["settings"];
    assert_eq!(settings["paperDocument"], alternate_selected);
    assert_eq!(settings["paperOverleafSources"], switch_grants);
    for (conv, project, main_file, status, code) in [
        (
            "overleaf-switch",
            ALTERNATE_PROJECT,
            json!("injected.tex"),
            404,
            "document_not_found",
        ),
        (
            "overleaf-no-choice",
            ALTERNATE_PROJECT,
            Value::Null,
            404,
            "document_not_found",
        ),
        (
            "overleaf-disabled",
            PROJECT,
            json!("sections/main.tex"),
            503,
            "overleaf_unavailable",
        ),
        (
            "overleaf-stale",
            PROJECT,
            json!("sections/main.tex"),
            404,
            "document_not_found",
        ),
        (
            "overleaf-unresolved",
            "bbbbbbbbbbbbbbbbbbbbbbbb",
            json!("sections/main.tex"),
            404,
            "document_not_found",
        ),
    ] {
        let rejected = request_with_body(
            server.address,
            "POST",
            SELECT,
            Some(BEARER),
            &json!({"conv_id":conv,"source":"overleaf","mcp_server":"paper",
                "project_id":project,"main_file":main_file})
            .to_string(),
        );
        assert_eq!(json_response(&rejected, status)["code"], code);
    }
    let foreign_select = request_with_body(
        server.address,
        "POST",
        SELECT,
        Some(FOREIGN_TENANT_BEARER),
        &switch.to_string(),
    );
    assert_eq!(
        json_response(&foreign_select, 404)["code"],
        "document_not_found"
    );
    assert_eq!(discover("overleaf-switch")["selected"], alternate_selected);
    let foreign_discovery = request_with_body(
        server.address,
        "POST",
        DISCOVER,
        Some(FOREIGN_TENANT_BEARER),
        &json!({"conv_id":"overleaf-current"}).to_string(),
    );
    assert_eq!(
        json_response(&foreign_discovery, 404)["code"],
        "document_not_found"
    );
    let foreign_open = request_with_body(
        server.address,
        "POST",
        OPEN,
        Some(FOREIGN_TENANT_BEARER),
        &json!({"conv_id":"overleaf-current","document_id":document_id}).to_string(),
    );
    if sqlite {
        assert!(foreign_open.starts_with("HTTP/1.1 403 "), "{foreign_open}");
    } else {
        assert_eq!(
            json_response(&foreign_open, 404)["code"],
            "document_not_found"
        );
    }
    assert!(!foreign_open.contains(document_id), "{foreign_open}");
    let forged_open = request_with_body(
        server.address,
        "POST",
        OPEN,
        Some(BEARER),
        &json!({"conv_id":"overleaf-no-choice","document_id":document_id}).to_string(),
    );
    assert_eq!(
        json_response(&forged_open, 404)["code"],
        "document_not_found"
    );
    if sqlite {
        for wrong_scope in [json!({"user_id":2}), json!({"user_id":1,"tenant_id":"2"})] {
            let mut wrong_scope = wrong_scope.as_object().unwrap().clone();
            wrong_scope.insert("document_id".into(), json!(document_id));
            let denied = client
                .query("paper.document.get", Some(&wrong_scope), None, None)
                .unwrap_err();
            assert_eq!(denied.code, "database_forbidden");
        }
    }
    for conv in [
        "overleaf-stale",
        "overleaf-disabled",
        "overleaf-no-choice",
        "overleaf-unresolved",
    ] {
        let result = discover(conv);
        assert!(result["selected"].is_null(), "{result}");
        let offered = if conv == "overleaf-no-choice" {
            json!([selected])
        } else {
            json!([])
        };
        assert_eq!(result["documents"], offered);
        assert_eq!(result["overleaf_servers"], json!([]));
        if conv != "overleaf-no-choice" {
            assert!(
                result["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["code"] == "selection_stale"),
                "{result}"
            );
        }
    }
    assert_eq!(
        std::fs::read(&wire).unwrap(),
        cached_wire,
        "discovery, selection and reopen use only the cached MCP catalog"
    );
}
