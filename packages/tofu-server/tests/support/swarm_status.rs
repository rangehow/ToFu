//! Public Swarm recovery against the real resident registry and control socket.

use super::*;
use sha2::{Digest, Sha256};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::resident::{
    ActiveTurnRegistry, CommandControlServer, ResidentControlHandler, SwarmAgentState,
    SwarmSessionState, EXECUTION_SERVICE_STATE_NAME,
};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

#[test]
#[cfg(target_os = "linux")]
fn sqlite_swarm_status_reads_the_exact_resident_session() {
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

    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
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

    if native.is_some() {
        let config = read_connection_file(&root.join("storage-connection.json")).unwrap();
        let client = StorageV2Client::new(config).unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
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
        client
            .command(
                "record.put",
                record.as_object(),
                Some("swarm-status-old-evidence"),
                None,
            )
            .unwrap();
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
        let terminal = json!({"swarm_key":"cold-swarm","conv_id":"cold-swarm","task_id":"ended-run",
            "status":"terminated","now_ms":1,"specs":[],"config":{"user_id":1}});
        client
            .command(
                "swarm.session.save",
                terminal.as_object(),
                Some("swarm-status-terminated"),
                None,
            )
            .unwrap();
        let ended = json_response(&get(server.address, "/api/v4/swarm/status/cold-swarm"), 200);
        assert_eq!(ended["data"]["source"], "persisted");
        assert_eq!(ended["data"]["swarm_run_id"], "ended-run");
        assert_eq!(ended["data"]["terminated"], true);
    }

    drop(control);
    let failed = json_response(
        &get(server.address, "/api/v4/swarm/status/parent-worker"),
        503,
    );
    assert_eq!(failed["code"], "execution_host_unavailable");
}
