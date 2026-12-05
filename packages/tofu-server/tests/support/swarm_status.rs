//! Public Swarm recovery against the real resident registry and control socket.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::resident::{
    ActiveTurnRegistry, CommandControlClient, CommandControlServer, ResidentControlHandler,
    SwarmAgentState, SwarmSessionState, EXECUTION_SERVICE_STATE_NAME,
};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

#[test]
#[cfg(target_os = "linux")]
fn sqlite_swarm_status_preserves_exact_resident_and_terminal_reads() {
    verify_swarm_status(true);
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_swarm_status_preserves_exact_resident_and_terminal_reads() {
    verify_swarm_status(false);
}

#[cfg(target_os = "linux")]
fn verify_swarm_status(sqlite: bool) {
    let root = scratch("resident-swarm-status");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = if let Some(sql) = &sql {
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };

    let config_path = root.join("fixture-authority.json");
    std::fs::write(&config_path, connection.to_string()).unwrap();
    let client =
        Arc::new(StorageV2Client::new(read_connection_file(&config_path).unwrap()).unwrap());
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
    handler.bind_storage_client(Arc::clone(&client));
    let member = |id: &str, status: &str| SwarmAgentState {
        agent_id: id.into(),
        role: "researcher".into(),
        status: status.into(),
        cancel: CancelToken::new(),
    };
    for (owner, swarm, task, run, agents) in [
        (
            1,
            "swarm-owned",
            "parent-worker",
            "run-current",
            vec![
                member("shared-agent", "running"),
                member("other-agent", "pending"),
            ],
        ),
        (
            2,
            "swarm-private",
            "foreign-parent",
            "foreign-run",
            vec![member("secret-agent", "running")],
        ),
    ] {
        handler.swarms.register(SwarmSessionState {
            owner_user_id: owner,
            swarm_id: swarm.into(),
            task_aliases: vec![task.into()],
            swarm_run_id: run.into(),
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents,
        });
    }
    let control = CommandControlServer::start("fixture-swarm-status", handler, None).unwrap();
    let foreign_authority = CommandControlClient::call(
        control.endpoint(),
        "swarm_status",
        "parent-worker",
        1,
        json!({"tenantId":2}),
        None,
    );
    assert_eq!(foreign_authority.unwrap_err().code, "control_refused");
    let state_path = root.join("data").join(EXECUTION_SERVICE_STATE_NAME);
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let pid = std::process::id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start_ticks = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    std::fs::write(
        &state_path,
        json!({
            "format":"tofu.execution-service/v1","state":"ready",
            "serviceId":control.endpoint().service_id,"pid":pid,"processStartTime":start_ticks,
            "commandControl":control.endpoint().to_json(),
        })
        .to_string(),
    )
    .unwrap();

    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });

    for prefix in ["/api/v4/swarm/status", "/api/v4/agents/swarm/status"] {
        let path = format!("{prefix}/parent-worker");
        let live = json_response(&get(server.address, &path), 200);
        let status = &live["data"];
        assert_eq!(status["source"], "live");
        assert_eq!(status["active"], true);
        assert_eq!(status["swarm_run_id"], "run-current");
        assert_eq!(status["agents"][0]["id"], "shared-agent");
        assert_eq!(status["agents"][1]["status"], "pending");
        assert_eq!(status["running"], 1);
        assert_eq!(status["pending"], 1);
        let head = request_with_body(server.address, "HEAD", &path, None, "");
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(head.split_once("\r\n\r\n").unwrap().1.is_empty());
        let missing = json_response(
            &get(server.address, &format!("{prefix}/foreign-parent")),
            200,
        );
        assert_eq!(missing["data"]["known"], false);
        assert!(missing["data"].get("agents").is_none());
        let old = json_response(&get(server.address, &format!("{path}?run=run-old")), 200);
        assert_eq!(old["data"]["known"], false);
        assert_ne!(old["data"]["swarm_run_id"], "run-current");
        let malformed = get(server.address, &format!("{path}?agent=shared-agent"));
        assert!(malformed.starts_with("HTTP/1.1 400 "), "{malformed}");
    }

    let seed = |op, value: Value, command| {
        if let Some(sql) = &sql {
            sql.seed(op, value, command)
        } else {
            client
                .command(op, value.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let record = json!({
        "namespace":"swarm.run_results.v1",
        "key":format!("1:{:x}:{:x}",Sha256::digest(b"run-old"),Sha256::digest(b"shared-agent")),
        "user_id":1,"expected_version":0,
        "value":{
            "format":"tofu.swarm-run-result/v1","ownerId":1,"conversationId":"parent-worker",
            "swarmRunId":"run-old","agentId":"shared-agent","role":"researcher",
            "status":"completed","result":{"status":"completed","summary":"old run evidence"},
        }
    });
    seed("record.put", record, "swarm-status-old-evidence");
    for prefix in ["/api/v4/swarm/status", "/api/v4/agents/swarm/status"] {
        let old = json_response(
            &get(
                server.address,
                &format!("{prefix}/parent-worker?run=run-old&agent=shared-agent&agent=absent"),
            ),
            200,
        );
        assert_eq!(old["data"]["source"], "run_record");
        assert_eq!(old["data"]["swarm_run_id"], "run-old");
        assert_eq!(old["data"]["terminated"], true);
        assert_eq!(old["data"]["agents"].as_array().unwrap().len(), 1);
        assert_eq!(old["data"]["agents"][0]["status"], "completed");
        let unrelated = json_response(
            &get(
                server.address,
                &format!("{prefix}/different-conversation?run=run-old&agent=shared-agent"),
            ),
            200,
        );
        assert_eq!(unrelated["data"]["known"], false);
    }
    let terminal = |key, run_id, user_id: Value| {
        json!({
            "swarm_key":key,"conv_id":key,"task_id":run_id,
            "status":"terminated","now_ms":1,"specs":[],"config":{"user_id":user_id}
        })
    };
    seed(
        "swarm.session.save",
        terminal("cold-swarm", "ended-run", json!(1)),
        "swarm-status-terminated",
    );
    seed(
        "swarm.agent.save",
        json!({
            "swarm_key":"cold-swarm","agent_id":"terminal-member","role":"coder","status":"completed",
            "objective":"Recovered saved assignment","messages":[],"result":{"status":"completed"},"now_ms":1,
        }),
        "swarm-status-terminated-agent",
    );
    if sql.is_some() {
        seed(
            "swarm.session.save",
            terminal("foreign-cold-swarm", "foreign-ended-run", json!(2)),
            "swarm-status-foreign-terminated",
        );
        for op in ["swarm.session.get", "swarm.agents.page"] {
            let foreign_request =
                json!({"swarm_key":"foreign-cold-swarm","user_id":2,"include_agents":false});
            let error = client
                .query(op, foreign_request.as_object(), None, None)
                .unwrap_err();
            assert_eq!(error.code, "database_forbidden");
            let owned_request =
                json!({"swarm_key":"foreign-cold-swarm","user_id":1,"include_agents":false});
            let value = client
                .query(op, owned_request.as_object(), None, None)
                .unwrap();
            assert!(value.is_null() || value["agents"].as_array().is_some_and(Vec::is_empty));
        }
        let cross_tenant = json!({"swarm_key":"cold-swarm","user_id":1,"tenant_id":"other","include_agents":false});
        assert_eq!(
            client
                .query("swarm.session.get", cross_tenant.as_object(), None, None)
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        let foreign_record = json!({
            "namespace":"swarm.run_results.v1","user_id":1,
            "key":format!("2:{:x}:{:x}",Sha256::digest(b"run-old"),Sha256::digest(b"shared-agent"))
        });
        assert_eq!(
            client
                .query("record.get", foreign_record.as_object(), None, None)
                .unwrap_err()
                .code,
            "database_forbidden"
        );
    }
    let ended = json_response(&get(server.address, "/api/v4/swarm/status/cold-swarm"), 200);
    assert_eq!(ended["data"]["source"], "persisted");
    assert_eq!(ended["data"]["swarm_run_id"], "ended-run");
    assert_eq!(ended["data"]["terminated"], true);
    assert_eq!(ended["data"]["agents"][0]["id"], "terminal-member");

    drop(control);
    let failed = json_response(
        &get(server.address, "/api/v4/swarm/status/parent-worker"),
        503,
    );
    assert_eq!(failed["code"], "execution_host_unavailable");
}
