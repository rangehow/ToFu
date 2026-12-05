//! Public Research capability reads over the native MCP catalog.
use super::knowledge_batch_upload::json_response;
use super::*;

const CAPABILITIES: &str = "/api/v4/research/capabilities";
const CONNECT: &str = "/api/v4/mcp/connect";
const TOOLS: &str = "/api/v4/mcp/tools";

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
    let bulk = request_with_body(server.address, "POST", CONNECT, None, "{}");
    assert_eq!(json_response(&bulk, 503)["code"], "mcp_runtime_unavailable");
    assert_eq!(
        json_response(&get(server.address, TOOLS), 503)["code"],
        "mcp_runtime_unavailable"
    );
    for path in ["/api/v4/mcp/catalog", "/api/v4/mcp/servers"] {
        assert_eq!(
            json_response(&get(server.address, path), 503)["code"],
            "mcp_runtime_unavailable",
        );
    }
    std::fs::write(server.data_dir.join("config/mcp_servers/1.json"), "{}").unwrap();
    let empty = json_response(&get(server.address, TOOLS), 200);
    assert_eq!(empty["data"]["tools"], json!([]));
    assert_eq!(empty["data"]["total"], 0);
    assert_eq!(empty["data"]["servers_connected"], 0);
    assert_eq!(
        json_response(&get(server.address, "/api/v4/mcp/servers"), 200)["data"]["servers"],
        json!([]),
    );
    assert_eq!(
        json_response(&get(server.address, "/api/v4/mcp/catalog"), 200)["data"]["mcp_tool_summary"],
        json!({"servers":[],"total":0}),
    );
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
    let binary = binary.canonicalize().unwrap();
    let mcp = McpHostClient::with_native_network(binary.clone(), 1, root.join("data/config"));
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
    let peer_state = root.join("peer-state");
    let settings = json!({
        "enabled":true,"command":"node","args":[replay,case,wire,peer_state],"disabled_tools":["disabled"],
    });
    let mut disabled = settings.clone();
    disabled["enabled"] = json!(false);
    owner_mcp_config(&root, json!({"fixture":settings,"offline":disabled}));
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
    let connect = |key: &str, name: &str| {
        let token = format!("tofu_live_research_mcp_{key}");
        request_with_body(
            server.address,
            "POST",
            CONNECT,
            Some(&token),
            &json!({"server":name}).to_string(),
        )
    };

    // A GET may never start a child to obtain a catalog.
    assert_eq!(
        json_response(&read(), 503)["code"],
        "mcp_runtime_unavailable"
    );
    assert!(!wire.exists());
    owner_mcp_config(&root, json!({"offline":disabled}));
    for path in ["/api/v4/mcp/catalog", "/api/v4/mcp/servers"] {
        let foreign = request_with_token(
            server.address,
            "GET",
            path,
            Some("tofu_live_research_mcp_different-tenant"),
        );
        assert_eq!(
            json_response(&foreign, 503)["code"],
            "mcp_runtime_unavailable"
        );
    }
    owner_mcp_config(&root, json!({"fixture":settings,"offline":disabled}));
    let cold_disconnect = request_with_body(
        server.address,
        "POST",
        "/api/v4/mcp/disconnect",
        Some("tofu_live_research_mcp_owner-scope"),
        "{}",
    );
    assert_eq!(
        json_response(&cold_disconnect, 200)["data"]["execution"],
        json!({"fixture":{"state":"disconnected"},"offline":{"state":"disconnected"}}),
    );
    assert!(!wire.exists());
    let cold_settings = request_with_token(
        server.address,
        "GET",
        "/api/v4/mcp/catalog",
        Some("tofu_live_research_mcp_owner-scope"),
    );
    let cold_settings = json_response(&cold_settings, 200);
    let cold_fixture = cold_settings["data"]["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "fixture")
        .unwrap();
    assert_eq!(cold_fixture["installed"], true);
    assert_eq!(cold_fixture["connected"], false);
    assert!(!wire.exists());

    assert_eq!(
        json_response(&connect("owner-scope", "other"), 404)["code"],
        "mcp_server_not_found"
    );
    json_response(&connect("different-owner", "fixture"), 401);
    for key in ["different-tenant", "noncanonical-tenant"] {
        assert_eq!(
            json_response(&connect(key, "fixture"), 503)["code"],
            "mcp_runtime_unavailable"
        );
    }
    assert_eq!(
        json_response(&read(), 503)["code"],
        "mcp_runtime_unavailable"
    );
    assert!(!wire.exists());

    // Concurrent first connections converge on one real stdio session.
    let (first, other) = thread::scope(|scope| {
        let other = scope.spawn(|| connect("owner-scope", "fixture"));
        (connect("owner-scope", "fixture"), other.join().unwrap())
    });
    let first = json_response(&first, 200);
    let other = json_response(&other, 200);
    for body in [&first, &other] {
        assert_eq!(body["data"]["server"], "fixture");
        assert_eq!(body["data"]["tool_names"], json!(["search", "disabled"]));
    }
    assert_ne!(
        first["data"]["execution"]["reused"].as_bool().unwrap(),
        other["data"]["execution"]["reused"].as_bool().unwrap()
    );
    let baseline = std::fs::read_to_string(&wire).unwrap();
    assert_eq!(baseline.matches("\"method\":\"initialize\"").count(), 1);
    assert_eq!(baseline.matches("\"method\":\"tools/list\"").count(), 1);
    assert!(!baseline.contains("\"method\":\"tools/call\""));
    let repeat = json_response(&connect("owner-scope", "fixture"), 200);
    assert_eq!(repeat["data"]["execution"]["reused"], true);
    let expected = json!({"fixture":settings,"offline":disabled});
    let saved: Value = serde_json::from_slice(
        &std::fs::read(root.join("data/config/mcp_servers/1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved, expected);
    let mut changed = settings.clone();
    changed["description"] = json!("Updated saved configuration");
    owner_mcp_config(&root, json!({"fixture":changed,"offline":disabled}));
    assert_eq!(
        json_response(&connect("owner-scope", "fixture"), 409)["code"],
        "mcp_connect_config_changed",
    );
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
        for (method, params) in [
            ("mcp_catalog_snapshot", json!({"tenantId":tenant})),
            (
                "mcp_connect_configured",
                json!({"tenantId":tenant,"server":"fixture"}),
            ),
        ] {
            assert_eq!(
                CommandControlClient::call(endpoint, method, "", owner, params, None)
                    .unwrap_err()
                    .code,
                "control_unavailable",
            );
        }
    }

    let owner_config = root.join("data/config/mcp_servers/1.json");
    std::fs::remove_file(&owner_config).unwrap();
    std::os::unix::fs::symlink("2.json", &owner_config).unwrap();
    assert_eq!(
        json_response(&connect("owner-scope", "other"), 503)["code"],
        "mcp_config_unavailable",
    );
    std::fs::remove_file(owner_config).unwrap();
    owner_mcp_config(&root, json!({"fixture":settings,"offline":disabled}));

    // An exited peer must not satisfy a repeated connection from its old receipt.
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), baseline);
    let pid_text = std::fs::read_to_string(peer_state.with_extension("pids")).unwrap();
    let pid = pid_text.trim().parse::<u32>().unwrap();
    assert!(pid > 1);
    assert!(Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap()
        .success());
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    while proc_dir.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture MCP process did not exit"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let recovered = json_response(&connect("owner-scope", "fixture"), 200);
    assert_eq!(recovered["data"]["execution"]["reused"], false);
    let recovered_wire = std::fs::read_to_string(&wire).unwrap();
    assert_eq!(
        recovered_wire.matches("\"method\":\"initialize\"").count(),
        2
    );
    assert_eq!(
        recovered_wire.matches("\"method\":\"tools/list\"").count(),
        2
    );
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);

    let empty_case = root.join("mcp-empty.json");
    std::fs::write(&empty_case, r#"{"tools":[]}"#).unwrap();
    let empty_wire = root.join("mcp-empty-wire.log");
    let empty_state = root.join("empty-state");
    let empty =
        json!({"enabled":true,"command":"node","args":[replay,empty_case,empty_wire,empty_state]});
    let failed_script = root.join("mcp-failed.mjs");
    let failed_wire = root.join("mcp-failed-wire.log");
    std::fs::write(
        &failed_script,
        "import { appendFileSync } from 'node:fs'; appendFileSync(process.argv[2], 'started\\n'); process.exit(1);",
    ).unwrap();
    let failure = json!({"enabled":true,"command":"node","args":[failed_script,failed_wire]});
    let settings_map =
        json!({"fixture":settings,"offline":disabled,"empty":empty,"failure":failure});
    owner_mcp_config(&root, settings_map.clone());
    let connect_all =
        |token: &str| request_with_body(server.address, "POST", CONNECT, Some(token), "{}");
    json_response(&connect_all("tofu_live_research_mcp_different-owner"), 401);
    assert_eq!(
        json_response(&connect_all("tofu_live_research_mcp_different-tenant"), 503)["code"],
        "mcp_runtime_unavailable",
    );
    assert!(!failed_wire.exists());
    let connected = json_response(&connect_all("tofu_live_research_mcp_owner-scope"), 200);
    assert_eq!(
        connected["data"]["servers"],
        json!({
            "empty":{"tools":[]},"fixture":{"tools":["search","disabled"]},
        })
    );
    assert_eq!(connected["data"]["total_tools"], 2);
    assert_eq!(connected["data"]["execution"]["empty"]["reused"], false);
    assert_eq!(connected["data"]["execution"]["fixture"]["reused"], true);
    assert_eq!(std::fs::read_to_string(&failed_wire).unwrap(), "started\n");
    let empty_baseline = std::fs::read_to_string(&empty_wire).unwrap();
    let repeated = json_response(&connect_all("tofu_live_research_mcp_owner-scope"), 200);
    assert_eq!(repeated["data"]["servers"], connected["data"]["servers"]);
    assert_eq!(repeated["data"]["execution"]["empty"]["reused"], true);
    assert_eq!(repeated["data"]["execution"]["fixture"]["reused"], true);
    assert_eq!(
        std::fs::read_to_string(&failed_wire).unwrap(),
        "started\nstarted\n"
    );
    let saved: Value = serde_json::from_slice(
        &std::fs::read(root.join("data/config/mcp_servers/1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved, settings_map);
    let tools = |path| {
        request_with_token(
            server.address,
            "GET",
            path,
            Some("tofu_live_research_mcp_owner-scope"),
        )
    };
    let inventory = json_response(&tools(TOOLS), 200);
    let inventory = &inventory["data"];
    assert_eq!(inventory["servers_connected"], 2);
    assert_eq!(inventory["total"], 2);
    let items = inventory["tools"].as_array().unwrap();
    let enabled =
        |name: &str| items.iter().find(|row| row["name"] == name).unwrap()["enabled"].clone();
    assert_eq!(enabled("search"), true);
    assert_eq!(enabled("disabled"), false);
    let search = items.iter().find(|row| row["name"] == "search").unwrap();
    assert_eq!(search["server"], "fixture");
    assert_eq!(search["namespaced_name"], "mcp__fixture__search");
    assert_eq!(
        search["input_schema"]["properties"]["query"]["type"],
        "string"
    );
    let zero = json_response(&tools("/api/v4/mcp/tools?server=empty"), 200);
    assert_eq!(zero["data"]["tools"], json!([]));
    assert_eq!(zero["data"]["total"], 0);
    assert_eq!(zero["data"]["servers_connected"], 2);
    let one = json_response(&tools("/api/v4/mcp/tools?server=fixture"), 200);
    assert_eq!(one["data"]["tools"], inventory["tools"]);
    assert_eq!(json_response(&tools(TOOLS), 200)["data"], *inventory);
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);
    assert_eq!(
        std::fs::read_to_string(&empty_wire).unwrap(),
        empty_baseline
    );

    let foreign = request_with_token(
        server.address,
        "GET",
        TOOLS,
        Some("tofu_live_research_mcp_different-owner"),
    );
    json_response(&foreign, 401);
    for key in ["different-tenant", "noncanonical-tenant"] {
        let token = format!("tofu_live_research_mcp_{key}");
        let foreign = request_with_token(server.address, "GET", TOOLS, Some(&token));
        assert_eq!(
            json_response(&foreign, 503)["code"],
            "mcp_runtime_unavailable"
        );
    }

    let enabled_wire = root.join("mcp-enabled-wire.log");
    let enabled_state = root.join("enabled-state");
    let mut reenable = empty.clone();
    reenable["enabled"] = json!(false);
    reenable["args"][2] = json!(enabled_wire);
    reenable["args"][3] = json!(enabled_state);
    let mut saved = settings_map.clone();
    saved["reenable"] = reenable;
    owner_mcp_config(&root, saved.clone());
    json_response(&connect("different-owner", "reenable"), 401);
    assert_eq!(
        json_response(&connect("different-tenant", "reenable"), 503)["code"],
        "mcp_runtime_unavailable",
    );
    assert!(!enabled_wire.exists());
    let (first, second) = std::thread::scope(|scope| {
        let second = scope.spawn(|| connect("owner-scope", "reenable"));
        (connect("owner-scope", "reenable"), second.join().unwrap())
    });
    let receipts = [json_response(&first, 200), json_response(&second, 200)];
    for receipt in &receipts {
        assert_eq!(receipt["data"]["tool_names"], json!([]));
    }
    let mut reused =
        receipts.map(|receipt| receipt["data"]["execution"]["reused"].as_bool().unwrap());
    reused.sort();
    assert_eq!(reused, [false, true]);
    saved["reenable"]["enabled"] = json!(true);
    let read_saved = || {
        serde_json::from_slice::<Value>(
            &std::fs::read(root.join("data/config/mcp_servers/1.json")).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(read_saved(), saved);
    assert_eq!(
        json_response(&connect("owner-scope", "reenable"), 200)["data"]["execution"]["reused"],
        true
    );
    let enabled_trace = std::fs::read_to_string(&enabled_wire).unwrap();
    assert_eq!(
        enabled_trace.matches("\"method\":\"initialize\"").count(),
        1
    );
    assert_eq!(
        json_response(&tools(TOOLS), 200)["data"]["servers_connected"],
        3
    );

    let reenable_failure_wire = root.join("mcp-reenable-failed-wire.log");
    saved["reenable_failure"] = json!({
        "enabled":false,"command":"node","args":[failed_script,reenable_failure_wire],
    });
    owner_mcp_config(&root, saved.clone());
    for attempts in 1..=2 {
        assert_eq!(
            json_response(&connect("owner-scope", "reenable_failure"), 502)["code"],
            "mcp_connect_failed",
        );
        assert_eq!(read_saved(), saved);
        assert_eq!(
            std::fs::read_to_string(&reenable_failure_wire).unwrap(),
            "started\n".repeat(attempts),
        );
    }

    let stale_case = root.join("mcp-stale.json");
    let stale_wire = root.join("mcp-stale-wire.log");
    let release = root.join("release-mcp-tools-list");
    std::fs::write(
        &stale_case,
        json!({
            "tools":[{"name":"stale","inputSchema":{"type":"object"}}],
            "toolsListReleaseFile":release,
        })
        .to_string(),
    )
    .unwrap();
    saved["stale"] = json!({"enabled":false,"transport":"stdio","command":"node","args":[replay,stale_case,stale_wire]});
    owner_mcp_config(&root, saved.clone());
    let stale_response = std::thread::scope(|scope| {
        let pending = scope.spawn(|| connect("owner-scope", "stale"));
        let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
        while !std::fs::read_to_string(&stale_wire).is_ok_and(|wire| wire.contains("tools/list")) {
            assert!(
                Instant::now() < deadline,
                "the prepared MCP peer did not request tool inventory"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        saved["stale"]["description"] = json!("owner changed the saved configuration");
        let mut replacement = saved["stale"].clone();
        replacement["name"] = json!("stale");
        let edit = request_with_body(
            server.address,
            "POST",
            "/api/v4/mcp/servers",
            Some("tofu_live_research_mcp_owner-scope"),
            &replacement.to_string(),
        );
        std::fs::write(&release, "").unwrap();
        json_response(&edit, 200);
        pending.join().unwrap()
    });
    assert_eq!(
        json_response(&stale_response, 409)["code"],
        "mcp_connect_config_changed"
    );
    assert_eq!(read_saved(), saved);
    let after_stale = json_response(&tools(TOOLS), 200);
    assert_eq!(after_stale["data"]["servers_connected"], 3);
    assert_eq!(after_stale["data"]["tools"], inventory["tools"]);
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);

    let settings = json_response(&tools("/api/v4/mcp/catalog"), 200);
    let cards = settings["data"]["catalog"].as_array().unwrap();
    let card = |name: &str| cards.iter().find(|row| row["id"] == name).unwrap();
    assert_eq!(card("fixture")["connected"], true);
    assert_eq!(card("fixture")["tools_count"], 2);
    assert_eq!(card("fixture")["disabled_tools"], json!(["disabled"]));
    assert_eq!(card("fixture")["server_impl_name"], "tofu-replay");
    assert_eq!(card("reenable")["installed"], true);
    assert_eq!(card("reenable")["connected"], true);
    assert_eq!(card("reenable")["tools_count"], 0);
    for name in ["offline", "reenable_failure", "stale"] {
        assert_eq!(card(name)["installed"], true);
        assert_eq!(card(name)["connected"], false);
    }
    assert_eq!(
        settings["data"]["mcp_tool_summary"],
        json!({"servers":[{"name":"fixture","count":1}],"total":1}),
    );
    let installed = json_response(&tools("/api/v4/mcp/servers"), 200);
    let rows = installed["data"]["servers"].as_array().unwrap();
    let row = |name: &str| rows.iter().find(|row| row["name"] == name).unwrap();
    assert_eq!(row("fixture")["tool_names"], json!(["search", "disabled"]));
    assert_eq!(row("reenable")["enabled"], true);
    assert_eq!(row("reenable")["connected"], true);
    assert_eq!(row("offline")["enabled"], false);
    assert_eq!(row("offline")["connected"], false);
    for key in ["different-tenant", "noncanonical-tenant"] {
        let token = format!("tofu_live_research_mcp_{key}");
        for path in ["/api/v4/mcp/catalog", "/api/v4/mcp/servers"] {
            let foreign = request_with_token(server.address, "GET", path, Some(&token));
            assert_eq!(
                json_response(&foreign, 503)["code"],
                "mcp_runtime_unavailable"
            );
        }
    }
    for path in ["/api/v4/mcp/catalog", "/api/v4/mcp/servers"] {
        let foreign = request_with_token(
            server.address,
            "GET",
            path,
            Some("tofu_live_research_mcp_different-owner"),
        );
        json_response(&foreign, 401);
    }
    assert_eq!(
        std::fs::read_to_string(&enabled_wire).unwrap(),
        enabled_trace
    );

    let replace_filter = |key: &str, list: Value| {
        let token = format!("tofu_live_research_mcp_{key}");
        request_with_body(
            server.address,
            "PUT",
            "/api/v4/mcp/servers/fixture/tools",
            Some(&token),
            &json!({"disabled_tools":list}).to_string(),
        )
    };
    json_response(&replace_filter("different-owner", json!(["search"])), 401);
    assert_eq!(
        json_response(&replace_filter("different-tenant", json!(["search"])), 503)["code"],
        "mcp_runtime_unavailable",
    );
    let live_settings_path = root.join("data/config/mcp_servers/1.json");
    let before_filter_bytes = std::fs::read(&live_settings_path).unwrap();
    let settings_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(live_settings_path.with_extension("json.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&settings_lock).unwrap();
    assert_eq!(
        json_response(&replace_filter("owner-scope", json!(["search"])), 503)["code"],
        "mcp_config_unavailable",
    );
    assert_eq!(
        std::fs::read(&live_settings_path).unwrap(),
        before_filter_bytes
    );
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);
    drop(settings_lock);

    let updated = json_response(
        &replace_filter("owner-scope", json!(["search", "search"])),
        200,
    );
    assert_eq!(updated["data"]["disabled_tools"], json!(["search"]));
    assert_eq!(updated["data"]["execution"]["state"], "applied");
    let mut expected_settings = saved.clone();
    expected_settings["fixture"]["disabled_tools"] = json!(["search"]);
    assert_eq!(read_saved(), expected_settings);
    let updated_catalog = json_response(&read(), 200);
    assert_eq!(
        updated_catalog["data"]["catalog"]["tools"][0]["name"],
        "mcp__fixture__disabled"
    );
    let refused = mcp
        .call_tool(
            1,
            "mcp__fixture__search",
            json!({}),
            &tofu_core_rs::engine::cancel::CancelToken::new(),
        )
        .unwrap_err();
    assert!(refused.message.contains("MCP tool disabled by user"));
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), recovered_wire);
    assert_eq!(
        json_response(&connect("owner-scope", "fixture"), 200)["data"]["execution"]["reused"],
        true,
    );
    json_response(&replace_filter("owner-scope", json!(["disabled"])), 200);
    assert_eq!(read_saved(), saved);
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);

    let disconnect = |key: &str| {
        let token = format!("tofu_live_research_mcp_{key}");
        request_with_body(
            server.address,
            "POST",
            "/api/v4/mcp/disconnect",
            Some(&token),
            r#"{"server":"fixture"}"#,
        )
    };
    json_response(&disconnect("different-owner"), 401);
    assert_eq!(
        json_response(&disconnect("different-tenant"), 503)["code"],
        "mcp_runtime_unavailable",
    );
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);
    let closed_peer = std::fs::read_to_string(root.join("peer-state.pids")).unwrap();
    let closed_peer = closed_peer.lines().last().unwrap().parse::<u32>().unwrap();
    for _ in 0..2 {
        let response = json_response(&disconnect("owner-scope"), 200);
        assert_eq!(response["data"]["execution"]["state"], "disconnected");
        assert_eq!(read_saved(), saved);
        assert_eq!(
            json_response(&read(), 200)["data"]["catalog"]["tools"],
            json!([])
        );
        let inventory = json_response(&tools(TOOLS), 200);
        assert_eq!(inventory["data"]["servers_connected"], 2);
        assert_eq!(inventory["data"]["tools"], json!([]));
        assert_eq!(std::fs::read_to_string(&wire).unwrap(), recovered_wire);
    }
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    while Path::new(&format!("/proc/{closed_peer}")).exists() {
        assert!(
            Instant::now() < deadline,
            "disconnected MCP peer still owns a process"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let disconnected_settings = json_response(&tools("/api/v4/mcp/catalog"), 200);
    let disconnected_cards = disconnected_settings["data"]["catalog"].as_array().unwrap();
    let disconnected_fixture = disconnected_cards
        .iter()
        .find(|row| row["id"] == "fixture")
        .unwrap();
    assert_eq!(disconnected_fixture["installed"], true);
    assert_eq!(disconnected_fixture["connected"], false);
    assert_eq!(
        disconnected_settings["data"]["mcp_tool_summary"]["total"],
        0
    );
    assert_eq!(
        json_response(&connect("owner-scope", "fixture"), 200)["data"]["execution"]["reused"],
        false,
    );
    assert_eq!(json_response(&read(), 200)["data"]["catalog"], *catalog);
    let reconnected_wire = std::fs::read_to_string(&wire).unwrap();
    assert_eq!(
        reconnected_wire
            .matches("\"method\":\"initialize\"")
            .count(),
        3
    );
    let disconnect_all = |key: &str| {
        let token = format!("tofu_live_research_mcp_{key}");
        request_with_body(
            server.address,
            "POST",
            "/api/v4/mcp/disconnect",
            Some(&token),
            "{}",
        )
    };
    let before_bulk = json_response(&tools(TOOLS), 200);
    assert_eq!(before_bulk["data"]["servers_connected"], 3);
    let saved_path = root.join("data/config/mcp_servers/1.json");
    let before_bulk_bytes = std::fs::read(&saved_path).unwrap();
    json_response(&disconnect_all("different-owner"), 401);
    for key in ["different-tenant", "noncanonical-tenant"] {
        assert_eq!(
            json_response(&disconnect_all(key), 503)["code"],
            "mcp_runtime_unavailable",
        );
    }
    assert_eq!(
        json_response(&tools(TOOLS), 200)["data"],
        before_bulk["data"]
    );
    let active_peers = ["peer-state", "empty-state", "enabled-state"].map(|stem| {
        std::fs::read_to_string(root.join(format!("{stem}.pids")))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .parse::<u32>()
            .unwrap()
    });
    let disconnected = json_response(&disconnect_all("owner-scope"), 200);
    let execution = disconnected["data"]["execution"].as_object().unwrap();
    assert_eq!(execution.len(), saved.as_object().unwrap().len());
    for name in saved.as_object().unwrap().keys() {
        assert_eq!(execution[name]["state"], "disconnected");
    }
    assert_eq!(read_saved(), saved);
    assert_eq!(std::fs::read(&saved_path).unwrap(), before_bulk_bytes);
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    while active_peers
        .iter()
        .any(|pid| Path::new(&format!("/proc/{pid}")).exists())
    {
        assert!(
            Instant::now() < deadline,
            "bulk-disconnected MCP peers still have processes"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let after_bulk = json_response(&tools(TOOLS), 200);
    assert_eq!(after_bulk["data"]["servers_connected"], 0);
    assert_eq!(after_bulk["data"]["tools"], json!([]));
    let repeated = json_response(&disconnect_all("owner-scope"), 200);
    assert_eq!(
        repeated["data"]["execution"],
        disconnected["data"]["execution"]
    );
    assert_eq!(read_saved(), saved);
    assert_eq!(std::fs::read(&saved_path).unwrap(), before_bulk_bytes);
    let cards_after_bulk = json_response(&tools("/api/v4/mcp/catalog"), 200);
    assert_eq!(cards_after_bulk["data"]["mcp_tool_summary"]["total"], 0);
    assert!(cards_after_bulk["data"]["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|card| saved.get(card["id"].as_str().unwrap_or_default()).is_some())
        .all(|card| card["installed"] == true && card["connected"] == false));
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), reconnected_wire);

    let new_peer = json_response(&connect("owner-scope", "fixture"), 200);
    assert_eq!(new_peer["data"]["execution"]["reused"], false);
    let final_wire = std::fs::read_to_string(&wire).unwrap();
    std::fs::write(&saved_path, "{").unwrap();
    let disconnected_without_settings = json_response(&disconnect_all("owner-scope"), 200);
    assert_eq!(
        disconnected_without_settings["data"]["saved_settings"],
        "unavailable"
    );
    assert_eq!(
        disconnected_without_settings["data"]["execution"],
        json!({"fixture":{"state":"disconnected"}}),
    );
    assert_eq!(std::fs::read_to_string(&saved_path).unwrap(), "{");
    std::fs::write(&saved_path, before_bulk_bytes).unwrap();

    mcp.close();
    let cold_filter = json_response(
        &replace_filter("owner-scope", json!(["search", "disabled"])),
        200,
    );
    assert_eq!(cold_filter["data"]["execution"]["state"], "saved");
    assert_eq!(
        cold_filter["data"]["disabled_tools"],
        json!(["disabled", "search"])
    );
    let mut cold_saved = saved.clone();
    cold_saved["fixture"]["disabled_tools"] = json!(["disabled", "search"]);
    assert_eq!(read_saved(), cold_saved);
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), final_wire);
    let assert_mcp_host_absent = || {
        for thread in std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(Result::ok)
        {
            for child in std::fs::read_to_string(thread.path().join("children"))
                .unwrap_or_default()
                .split_whitespace()
            {
                assert_ne!(
                    std::fs::read_link(format!("/proc/{child}/exe"))
                        .ok()
                        .as_ref(),
                    Some(&binary),
                    "saving offline MCP Settings started the MCP host",
                );
            }
        }
    };
    assert_mcp_host_absent();
    let cold_reconnect = json_response(&connect("owner-scope", "fixture"), 200);
    assert_eq!(cold_reconnect["data"]["execution"]["reused"], false);
    assert_eq!(
        json_response(&read(), 200)["data"]["catalog"]["tools"],
        json!([])
    );
    let restarted_tools = json_response(&tools("/api/v4/mcp/tools?server=fixture"), 200);
    let restarted_tools = restarted_tools["data"]["tools"].as_array().unwrap();
    assert_eq!(restarted_tools.len(), 2);
    assert!(restarted_tools.iter().all(|row| row["enabled"] == false));
    assert_eq!(read_saved(), cold_saved);
    let final_wire = std::fs::read_to_string(&wire).unwrap();

    let remove = |key: &str, name: &str| {
        let token = format!("tofu_live_research_mcp_{key}");
        request_with_body(
            server.address,
            "DELETE",
            &format!("/api/v4/mcp/servers/{name}"),
            Some(&token),
            "",
        )
    };
    json_response(&remove("different-owner", "fixture"), 401);
    assert_eq!(
        json_response(&remove("different-tenant", "fixture"), 503)["code"],
        "mcp_runtime_unavailable"
    );
    let old_pid = std::fs::read_to_string(peer_state.with_extension("pids"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let before_remove = std::fs::read(&saved_path).unwrap();
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(saved_path.with_extension("json.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&locked).unwrap();
    assert_eq!(
        json_response(&remove("owner-scope", "fixture"), 503)["code"],
        "mcp_config_unavailable",
    );
    assert_eq!(std::fs::read(&saved_path).unwrap(), before_remove);
    assert!(Path::new(&format!("/proc/{old_pid}")).exists());
    assert_eq!(
        json_response(&tools(TOOLS), 200)["data"]["servers_connected"],
        1
    );
    drop(locked);
    let removed = json_response(&remove("owner-scope", "fixture"), 200);
    assert_eq!(removed["data"]["execution"]["state"], "removed");
    cold_saved.as_object_mut().unwrap().remove("fixture");
    assert_eq!(read_saved(), cold_saved);
    let deadline = Instant::now() + HTTP_RESPONSE_TIMEOUT;
    while Path::new(&format!("/proc/{old_pid}")).exists() {
        assert!(
            Instant::now() < deadline,
            "removed MCP peer still owns a process"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        json_response(&tools(TOOLS), 200)["data"]["servers_connected"],
        0
    );
    let after_remove = json_response(&tools("/api/v4/mcp/catalog"), 200);
    assert!(after_remove["data"]["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["id"] != "fixture"));
    assert_eq!(
        json_response(&connect("owner-scope", "fixture"), 404)["code"],
        "mcp_server_not_found"
    );
    assert_eq!(
        json_response(&remove("owner-scope", "fixture"), 200)["data"],
        removed["data"]
    );
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), final_wire);
    mcp.close();
    json_response(&remove("owner-scope", "offline"), 200);
    cold_saved.as_object_mut().unwrap().remove("offline");
    assert_eq!(read_saved(), cold_saved);
    assert_mcp_host_absent();

    // A published socket with the wrong process incarnation cannot authorize a read.
    incarnation["processStartTime"] = json!(ticks + 1);
    std::fs::write(&state, incarnation.to_string()).unwrap();
    assert_eq!(
        json_response(&read(), 503)["code"],
        "mcp_runtime_unavailable"
    );
    assert_eq!(
        json_response(&tools(TOOLS), 503)["code"],
        "mcp_runtime_unavailable"
    );
    for path in ["/api/v4/mcp/catalog", "/api/v4/mcp/servers"] {
        assert_eq!(
            json_response(&tools(path), 503)["code"],
            "mcp_runtime_unavailable"
        );
    }
    assert_eq!(
        json_response(&connect_all("tofu_live_research_mcp_owner-scope"), 503)["code"],
        "mcp_runtime_unavailable",
    );
    assert_eq!(
        std::fs::read_to_string(&failed_wire).unwrap(),
        "started\nstarted\n"
    );
    assert_eq!(std::fs::read_to_string(&wire).unwrap(), final_wire);
    mcp.close();
}
