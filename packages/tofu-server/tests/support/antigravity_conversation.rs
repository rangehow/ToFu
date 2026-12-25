//! A personal owner's Turn reaches a controlled ACP process and settles durably.
#![cfg(target_os = "linux")]

use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority};
use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;

const CONVERSATION: &str = "personal-antigravity-conversation";
const MODEL: &str = "fixture-acp-model";
const PROMPT: &str = "Return the fixture answer via ACP.";
const REPLY: &str = "ACP answered through the resident.";
const SPARSE_SECRET: &str = "sk-sparse-acp-secret-0123456789";
const SPARSE_REDACTION: &str = "[redacted credential: provider redaction-fixture]";

#[test]
fn sqlite_personal_owner_turn_reaches_antigravity_acp() {
    verify(true);
}

#[test]
fn tofudb_personal_owner_turn_reaches_antigravity_acp() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("antigravity-conversation");
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = if let Some(sql) = &sql {
        let connection = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1});
        let client = connect_authority(&root, &connection);
        (connection, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let executable_dir = root.join("bin");
    std::fs::create_dir(&executable_dir).unwrap();
    let config_dir = root.join("data/config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("server_config.json"),
        json!({
            "providers": [{
                "id": "redaction-fixture",
                "name": "Redaction Fixture",
                "api_key": SPARSE_SECRET,
            }],
        })
        .to_string(),
    )
    .unwrap();
    let cli = executable_dir.join("agy");
    let peer = r#"#!/bin/sh
[ "$*" = 'acp --sandbox' ] || exit 69
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"fixture-session","models":{"currentModelId":"fixture-acp-model","availableModels":[{"modelId":"fixture-acp-model","name":"Fixture ACP Model"}]}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'Wait for my Stop request via ACP.'*)
      printf '%s\n' "$$" > "$0.waiting"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Waiting for Stop."}}}}'
      ;;
    *'"method":"session/cancel"'*)
      printf '%s\n' cancelled >> "$0.calls"
      ;;
    *'"method":"session/prompt"'*'Sparse ACP tool updates.'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-sparse","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"echo hi"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-secret","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"echo sk-sparse-acp-secret-0123456789"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-empty","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"true"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-sparse","title":"$","status":"in_progress"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-secret","title":"$","status":"in_progress"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-dup","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"echo dup"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-dup","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"dup\n"}}],"rawOutput":{"output":"dup\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-dup","title":"$","kind":"execute","name":"run_command","status":"completed","rawInput":{"command":"echo dup"},"content":[{"type":"content","content":{"type":"text","text":"dup\n"}}],"rawOutput":{"output":"dup\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-same","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"echo same"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-same","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"same-first\n"}}],"rawOutput":{"output":"same-first\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-same","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"echo same"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-same","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"same-second\n"}}],"rawOutput":{"output":"same-second\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-reuse","title":"$","kind":"execute","status":"in_progress","rawInput":{"command":"echo first"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-reuse","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"first\n"}}],"rawOutput":{"output":"first\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call","toolCallId":"call-reuse","title":"$","kind":"read","status":"in_progress","rawInput":{"path":"AGENTS.md"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-reuse","title":"$","status":"in_progress"}}}'
      printf '%s\n' ready > "$0.tool-progress"
      i=0
      while [ ! -f "$0.tool-release" ] && [ "$i" -lt 200 ]; do
        sleep 0.05
        i=$((i+1))
      done
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-empty","title":"$","status":"completed"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-secret","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"sk-sparse-acp-secret-0123456789"}}],"rawOutput":{"output":"sk-sparse-acp-secret-0123456789","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-sparse","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"hi\n"}}],"rawOutput":{"output":"hi\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-reuse","title":"$","status":"completed","content":[{"type":"content","content":{"type":"text","text":"second\n"}}],"rawOutput":{"output":"second\n","isError":false}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Sparse tool updates merged."}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'Return the fixture answer via ACP.'*)
      printf '%s\n' prompt >> "$0.calls"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ACP answered through the resident."}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/set_model"'*'fixture-acp-model'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *) exit 70 ;;
  esac
done
"#;
    std::fs::write(&cli, peer).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let previous = std::env::var_os("PATH").unwrap_or_default();
    let executable_path = std::env::join_paths(
        std::iter::once(executable_dir.clone()).chain(std::env::split_paths(&previous)),
    )
    .unwrap();
    let api = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("PATH", &executable_path)
            .env("TOFU_AUTH_MODE", "private")
            .env_remove("TOFU_PROJECT_PATH")
            .env("TOFU_PROCESS_ROLE", "api");
    });
    let account = json!({
        "provider":"antigravity","account_id":format!("oa_{}", "1".repeat(32)),
        "subject_fingerprint":"a".repeat(64),"method":"local_cli","alias":"",
        "expires_at":1_700_000_000,"is_default":true,"secret_reference":"","credential_id":"",
    });
    let mut aggregate = super::paper_podcast_reads::routing(api.address, false, 1);
    aggregate["document"]["subscription_accounts"] = json!([account]);
    client
        .command(
            "model_routing.commit",
            aggregate.as_object(),
            Some("personal-acp-binding"),
            None,
        )
        .unwrap();
    let conversation = json!({"user_id":1,"conv_id":CONVERSATION,"settings":{}});
    client
        .command(
            "conversation.create",
            conversation.as_object(),
            Some("personal-acp-conversation"),
            None,
        )
        .unwrap();
    let endpoint = format!("/api/v4/conversations/{CONVERSATION}/turns");
    let input = json!({"commandId":"submit-personal-acp","message":PROMPT,
        "config":{"model":MODEL,"_antigravityAccountId":"client-forged",
            "externalRuntime":{"runtime":"acp","subscription":"antigravity"}}});
    let state = root.join("data/execution-service.json");
    let log = root.join("resident-antigravity.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env("TOFU_AUTH_MODE", "private")
            .env("HOME", &root)
            .env("PATH", executable_path)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address: api.address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log);
    let token = "tofu_live_personal_acp_fixture_chat_only";
    let admin = "tofu_admin_personal_acp_fixture";
    for (id, bearer, prefix, scope) in [
        ("acp-chat-fixture", token, "tofu_live_", "chat"),
        ("acp-admin-fixture", admin, "tofu_admin_", "admin"),
    ] {
        let key = json!({"credential_id":id,"owner_user_id":1,"name":id,
            "prefix":prefix,"secret_hash":format!("{:x}", Sha256::digest(bearer)),
            "scopes":[scope],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0});
        if let Some(sql) = &sql {
            sql.seed("credential.create", key, id);
        } else {
            client
                .command("credential.create", key.as_object(), Some(id), None)
                .unwrap();
        }
    }
    let catalog = |bearer| {
        json_response(
            &request_with_token(api.address, "GET", "/api/v4/server-config", Some(bearer)),
            200,
        )["data"]["external_runtimes"]
            .clone()
    };
    assert_eq!(catalog(token), json!([]));
    let current: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    let mut older = current.clone();
    older.as_object_mut().unwrap().remove("nativeCapabilities");
    std::fs::write(&state, older.to_string()).unwrap();
    assert_eq!(catalog(admin)[0]["availability"], "no_route");
    std::fs::write(&state, current.to_string()).unwrap();
    assert_eq!(catalog(admin)[0]["availability"], "available");
    let pid = resident.child.id().to_string();
    let signal = |kind| {
        assert!(Command::new("kill")
            .args([kind, pid.as_str()])
            .status()
            .unwrap()
            .success());
    };
    signal("-STOP");
    let paused = catalog(admin);
    signal("-CONT");
    assert_eq!(paused[0]["availability"], "no_route");
    assert_eq!(catalog(admin)[0]["availability"], "available");
    let denied = request_with_body(
        api.address,
        "POST",
        &endpoint,
        Some(token),
        &input.to_string(),
    );
    assert!(denied.starts_with("HTTP/1.1 403 "), "{denied}");
    let mut scheduled = input.clone();
    scheduled["config"]["_scheduledJob"] = json!({"jobId":"not-an-interactive-request"});
    let denied = request_with_body(
        api.address,
        "POST",
        &endpoint,
        Some(admin),
        &scheduled.to_string(),
    );
    assert!(denied.starts_with("HTTP/1.1 501 "), "{denied}");
    let calls = executable_dir.join("agy.calls");
    assert!(!calls.exists());

    let response = json_response(
        &request_with_body(
            api.address,
            "POST",
            &endpoint,
            Some(admin),
            &input.to_string(),
        ),
        200,
    );
    let attempt = response["data"]["attempt"]["attemptId"].as_str().unwrap();
    let turn = response["data"]["turn"]["turnId"].as_str().unwrap();
    let observed =
        tofu_core_rs::engine::storage_v2::read_attempt(&client, 1, attempt, true).unwrap();
    assert_eq!(
        observed["config"]["_antigravityAccountId"],
        format!("oa_{}", "1".repeat(32)),
        "{observed}"
    );
    assert_eq!(
        observed["config"]["_conversationExecutionIdentity"]["capabilities"],
        json!(["external_runtime.local_cli.antigravity"]),
        "{observed}"
    );
    assert_eq!(
        observed["config"]["_conversationExecutionIdentity"]["capabilityBinding"],
        json!({"conversationId":CONVERSATION,"turnId":turn,"attemptId":attempt}),
        "{observed}"
    );
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    let stored =
        tofu_core_rs::engine::storage_v2::read_turn_record(&client, 1, CONVERSATION, turn).unwrap();
    assert!(stored.to_string().contains(REPLY), "{stored}");
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "prompt\n");

    // Sparse ACP tool updates (interleaved calls, reused ID, missing content,
    // and a known credential) must merge by call identity for both the live
    // projection and durable history.
    let mut sparse = input.clone();
    sparse["commandId"] = json!("sparse-personal-acp");
    sparse["message"] = json!("Sparse ACP tool updates.");
    let sparse_response = json_response(
        &request_with_body(
            api.address,
            "POST",
            &endpoint,
            Some(admin),
            &sparse.to_string(),
        ),
        200,
    );
    let sparse_attempt = sparse_response["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let sparse_turn = sparse_response["data"]["turn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let sparse_task = sparse_response["data"]["attempt"]["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let progress_witness = executable_dir.join("agy.tool-progress");
    let release_witness = executable_dir.join("agy.tool-release");
    let tool_row = |record: &Value, cid: &str| -> Option<Value> {
        record["projection"]["toolRounds"]
            .as_array()?
            .iter()
            .find(|row| row["toolCallId"] == cid)
            .cloned()
    };
    let tool_args = |row: &Value| -> Value {
        serde_json::from_str(row["toolArgs"].as_str().unwrap_or("null")).unwrap_or(Value::Null)
    };
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let live_record = loop {
        let record = tofu_core_rs::engine::storage_v2::read_turn_record(
            &client,
            1,
            CONVERSATION,
            &sparse_turn,
        )
        .unwrap();
        let all_rows = [
            "call-sparse",
            "call-secret",
            "call-empty",
            "call-dup",
            "call-same",
            "call-reuse",
        ]
        .iter()
        .all(|cid| tool_row(&record, cid).is_some());
        let reuse_switched =
            tool_row(&record, "call-reuse").is_some_and(|row| row["toolName"] == "read_file");
        if progress_witness.exists() && all_rows && reuse_switched {
            break record;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "sparse ACP tool updates never reached the live projection: {record}\n{}",
            std::fs::read_to_string(&log).unwrap_or_default(),
        );
        thread::sleep(Duration::from_millis(25));
    };
    let live_sparse = tool_row(&live_record, "call-sparse").unwrap();
    assert_eq!(live_sparse["status"], "searching", "{live_sparse}");
    assert_eq!(live_sparse["toolName"], "run_command", "{live_sparse}");
    assert_eq!(live_sparse["query"], "$ echo hi", "{live_sparse}");
    assert_eq!(tool_args(&live_sparse), json!({"command": "echo hi"}));
    let live_empty = tool_row(&live_record, "call-empty").unwrap();
    assert_eq!(live_empty["status"], "searching", "{live_empty}");
    assert_eq!(live_empty["toolName"], "run_command", "{live_empty}");
    assert_eq!(live_empty["query"], "$ true", "{live_empty}");
    assert_eq!(tool_args(&live_empty), json!({"command": "true"}));
    let live_dup = tool_row(&live_record, "call-dup").unwrap();
    assert_eq!(live_dup["status"], "done", "{live_dup}");
    assert_eq!(live_dup["toolName"], "run_command", "{live_dup}");
    assert_eq!(live_dup["query"], "$ echo dup", "{live_dup}");
    assert_eq!(tool_args(&live_dup), json!({"command": "echo dup"}));
    assert_eq!(live_dup["toolContent"], "dup\n", "{live_dup}");
    let live_same = tool_row(&live_record, "call-same").unwrap();
    assert_eq!(live_same["status"], "done", "{live_same}");
    assert_eq!(live_same["toolName"], "run_command", "{live_same}");
    assert_eq!(live_same["query"], "$ echo same", "{live_same}");
    assert_eq!(tool_args(&live_same), json!({"command": "echo same"}));
    assert_eq!(live_same["toolContent"], "same-second\n", "{live_same}");
    let live_secret = tool_row(&live_record, "call-secret").unwrap();
    assert_eq!(live_secret["status"], "searching", "{live_secret}");
    assert_eq!(live_secret["toolName"], "run_command", "{live_secret}");
    assert!(
        !live_secret.to_string().contains(SPARSE_SECRET),
        "{live_secret}"
    );
    assert!(
        live_secret.to_string().contains(SPARSE_REDACTION),
        "{live_secret}"
    );
    let live_reuse = tool_row(&live_record, "call-reuse").unwrap();
    assert_eq!(live_reuse["status"], "searching", "{live_reuse}");
    assert_eq!(live_reuse["toolName"], "read_file", "{live_reuse}");
    assert_ne!(live_reuse["query"], "$", "{live_reuse}");
    assert_ne!(live_reuse["query"], "external_tool", "{live_reuse}");
    assert!(
        live_reuse["query"].as_str().unwrap().contains("AGENTS.md"),
        "{live_reuse}"
    );
    assert_eq!(tool_args(&live_reuse), json!({"path": "AGENTS.md"}));
    assert!(!live_reuse.to_string().contains("first"), "{live_reuse}");

    std::fs::write(&release_witness, "release\n").unwrap();
    wait_for_resident_attempt(&client, &sparse_attempt, &mut resident, &log);
    let sparse_stored =
        tofu_core_rs::engine::storage_v2::read_turn_record(&client, 1, CONVERSATION, &sparse_turn)
            .unwrap();
    let stored_sparse = tool_row(&sparse_stored, "call-sparse").unwrap();
    assert_eq!(stored_sparse["status"], "done", "{stored_sparse}");
    assert_eq!(stored_sparse["toolName"], "run_command", "{stored_sparse}");
    assert_eq!(stored_sparse["query"], "$ echo hi", "{stored_sparse}");
    assert_eq!(tool_args(&stored_sparse), json!({"command": "echo hi"}));
    assert_eq!(stored_sparse["toolContent"], "hi\n");
    let stored_empty = tool_row(&sparse_stored, "call-empty").unwrap();
    assert_eq!(stored_empty["status"], "done", "{stored_empty}");
    assert_eq!(stored_empty["toolName"], "run_command", "{stored_empty}");
    assert_eq!(stored_empty["query"], "$ true", "{stored_empty}");
    assert_eq!(tool_args(&stored_empty), json!({"command": "true"}));
    assert_eq!(stored_empty["toolContent"], "", "{stored_empty}");
    let stored_dup = tool_row(&sparse_stored, "call-dup").unwrap();
    assert_eq!(stored_dup["status"], "done", "{stored_dup}");
    assert_eq!(stored_dup["toolName"], "run_command", "{stored_dup}");
    assert_eq!(stored_dup["query"], "$ echo dup", "{stored_dup}");
    assert_eq!(tool_args(&stored_dup), json!({"command": "echo dup"}));
    assert_eq!(stored_dup["toolContent"], "dup\n", "{stored_dup}");
    let stored_same = tool_row(&sparse_stored, "call-same").unwrap();
    assert_eq!(stored_same["status"], "done", "{stored_same}");
    assert_eq!(stored_same["toolName"], "run_command", "{stored_same}");
    assert_eq!(stored_same["query"], "$ echo same", "{stored_same}");
    assert_eq!(tool_args(&stored_same), json!({"command": "echo same"}));
    assert_eq!(stored_same["toolContent"], "same-second\n", "{stored_same}");
    let stored_secret = tool_row(&sparse_stored, "call-secret").unwrap();
    assert_eq!(stored_secret["status"], "done", "{stored_secret}");
    assert_eq!(stored_secret["toolName"], "run_command", "{stored_secret}");
    assert!(
        !stored_secret.to_string().contains(SPARSE_SECRET),
        "{stored_secret}"
    );
    assert!(
        stored_secret.to_string().contains(SPARSE_REDACTION),
        "{stored_secret}"
    );
    let stored_reuse = tool_row(&sparse_stored, "call-reuse").unwrap();
    assert_eq!(stored_reuse["status"], "done", "{stored_reuse}");
    assert_eq!(stored_reuse["toolName"], "read_file", "{stored_reuse}");
    assert!(
        stored_reuse["query"]
            .as_str()
            .unwrap()
            .contains("AGENTS.md"),
        "{stored_reuse}"
    );
    assert_eq!(tool_args(&stored_reuse), json!({"path": "AGENTS.md"}));
    assert_eq!(stored_reuse["toolContent"], "second\n", "{stored_reuse}");
    assert!(
        !stored_reuse.to_string().contains("first"),
        "{stored_reuse}"
    );

    let sparse_events =
        tofu_core_rs::engine::storage_v2::read_all_task_events(&client, &sparse_task).unwrap();
    let events_blob = serde_json::to_string(&sparse_events).unwrap();
    assert!(!events_blob.contains(SPARSE_SECRET), "{events_blob}");
    assert!(events_blob.contains(SPARSE_REDACTION), "{events_blob}");
    let call_events = |cid: &str| -> Vec<&Value> {
        sparse_events
            .iter()
            .map(|row| &row["event"])
            .filter(|event| event["toolCallId"] == cid)
            .collect()
    };
    let sparse_call = call_events("call-sparse");
    for kind in ["tool_start", "tool_progress", "tool_complete"] {
        let event = sparse_call
            .iter()
            .find(|event| event["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} for call-sparse: {sparse_call:?}"));
        assert_eq!(event["toolName"], "run_command", "{event}");
        assert_eq!(event["query"], "$ echo hi", "{event}");
        assert_eq!(
            serde_json::from_str::<Value>(event["toolArgs"].as_str().unwrap()).unwrap(),
            json!({"command": "echo hi"}),
            "{event}"
        );
    }
    assert!(
        sparse_call
            .iter()
            .any(|event| event["type"] == "tool_complete" && event["toolContent"] == "hi\n"),
        "{sparse_call:?}"
    );
    let empty_call = call_events("call-empty");
    assert!(
        empty_call
            .iter()
            .any(|event| event["type"] == "tool_complete"
                && event["toolName"] == "run_command"
                && event["toolContent"] == ""),
        "{empty_call:?}"
    );
    let reuse_call = call_events("call-reuse");
    assert!(
        reuse_call.iter().any(|event| event["type"] == "tool_start"
            && event["toolName"] == "run_command"
            && event["query"] == "$ echo first"),
        "{reuse_call:?}"
    );
    assert!(
        reuse_call.iter().any(|event| event["type"] == "tool_start"
            && event["toolName"] == "read_file"
            && event["query"].as_str().unwrap().contains("AGENTS.md")),
        "{reuse_call:?}"
    );
    assert!(
        reuse_call
            .iter()
            .any(|event| event["type"] == "tool_complete"
                && event["toolName"] == "read_file"
                && event["toolContent"] == "second\n"),
        "{reuse_call:?}"
    );
    let dup_call = call_events("call-dup");
    let dup_starts: Vec<&Value> = dup_call
        .iter()
        .copied()
        .filter(|event| event["type"] == "tool_start")
        .collect();
    assert_eq!(dup_starts.len(), 1, "{dup_call:?}");
    let dup_round = dup_starts[0]["roundNum"].as_i64().unwrap();
    assert!(
        dup_call
            .iter()
            .all(|event| event["roundNum"].as_i64() == Some(dup_round)),
        "{dup_call:?}"
    );
    assert_eq!(live_dup["roundNum"].as_i64(), Some(dup_round));
    assert_eq!(stored_dup["roundNum"].as_i64(), Some(dup_round));
    assert!(
        dup_call
            .iter()
            .any(|event| event["type"] == "tool_complete" && event["toolContent"] == "dup\n"),
        "{dup_call:?}"
    );
    let same_call = call_events("call-same");
    let same_starts: Vec<&Value> = same_call
        .iter()
        .copied()
        .filter(|event| event["type"] == "tool_start")
        .collect();
    assert_eq!(same_starts.len(), 2, "{same_call:?}");
    let same_rounds: std::collections::BTreeSet<i64> = same_starts
        .iter()
        .map(|event| event["roundNum"].as_i64().unwrap())
        .collect();
    assert_eq!(same_rounds.len(), 2, "{same_call:?}");
    for event in &same_starts {
        assert_eq!(event["toolName"], "run_command", "{event}");
        assert_eq!(event["query"], "$ echo same", "{event}");
        assert_eq!(
            serde_json::from_str::<Value>(event["toolArgs"].as_str().unwrap()).unwrap(),
            json!({"command": "echo same"}),
            "{event}"
        );
    }
    let second_same_round = same_starts
        .iter()
        .map(|event| event["roundNum"].as_i64().unwrap())
        .max()
        .unwrap();
    assert_eq!(live_same["roundNum"].as_i64(), Some(second_same_round));
    assert_eq!(stored_same["roundNum"].as_i64(), Some(second_same_round));
    assert!(
        same_call
            .iter()
            .any(|event| event["type"] == "tool_complete"
                && event["toolContent"] == "same-first\n"),
        "{same_call:?}"
    );
    assert!(
        same_call.iter().any(
            |event| event["type"] == "tool_complete" && event["toolContent"] == "same-second\n"
        ),
        "{same_call:?}"
    );

    let mut slow = input.clone();
    slow["commandId"] = json!("stop-personal-acp");
    slow["message"] = json!("Wait for my Stop request via ACP.");
    let submitted = json_response(
        &request_with_body(
            api.address,
            "POST",
            &endpoint,
            Some(admin),
            &slow.to_string(),
        ),
        200,
    );
    let attempt = submitted["data"]["attempt"]["attemptId"].as_str().unwrap();
    let witness_path = executable_dir.join("agy.waiting");
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let child_pid = loop {
        if let Ok(raw) = std::fs::read_to_string(&witness_path) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                break pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no visible ACP child\n{}",
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    };
    let stopped = request_with_body(
        api.address,
        "POST",
        &format!("/api/v4/attempts/{attempt}/abort"),
        Some(admin),
        "{}",
    );
    assert!(stopped.starts_with("HTTP/1.1 200 "), "{stopped}");
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let saved =
            tofu_core_rs::engine::storage_v2::read_attempt(&client, 1, attempt, false).unwrap();
        if saved["status"] == "interrupted" {
            break;
        }
        assert!(
            Instant::now() < deadline && saved["status"] != "failed",
            "{saved}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!Path::new(&format!("/proc/{child_pid}")).exists());
    resident.child.kill().unwrap();
    resident.child.wait().unwrap();
    assert_eq!(catalog(admin)[0]["availability"], "no_route");
}
