//! Exact working-fact evidence through the public conversation and native resident.

use super::*;
use tofu_core_rs::engine::context::DEFAULT_MAX_INLINE_TOOL_CHARS;

const QUOTE: &str = "Owned project source retains this exact line.";
const REQUIREMENT: &str = "Retain exact source evidence.";
const ARCHIVED_QUOTE: &str = "Only the complete retained tool body contains this sentence.";

#[test]
fn resident_file_tool_and_requirement_quotes_round_trip_on_both_authorities() {
    for sqlite in [true, false] {
        round_trip(sqlite);
    }
}

fn round_trip(sqlite: bool) {
    let root = unique_test_dir("working-fact-files");
    let storage = root.join("storage.json");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();

    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let token = "tofu_live_native_working_facts_owner";
    let credential = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"working-facts-owner",
        "name":"Working facts fixture","prefix":"tofu_live_",
        "scopes":["admin","chat","conversations","conversation.execute"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        "secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    let client = if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "working-facts-owner",
            credential,
        );
        sidecar.client(&storage)
    } else {
        let db = db.as_ref().unwrap();
        db.write_storage_config(&storage);
        let client = db.client();
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("working-facts-owner"),
                None,
            )
            .unwrap();
        client
    };

    let round = Arc::new(AtomicUsize::new(0));
    let provider_round = Arc::clone(&round);
    let emitted_source = Arc::new(Mutex::new(Value::Null));
    let source = Arc::clone(&emitted_source);
    let criterion = Arc::new(Mutex::new(Value::Null));
    let provider_criterion = Arc::clone(&criterion);
    let (workspace_ready, provider_ready) = mpsc::channel();
    let provider_ready = Mutex::new(provider_ready);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let sequence = provider_round.fetch_add(1, Ordering::SeqCst);
        let messages = request["messages"].as_array().unwrap();
        if (3..=9).contains(&sequence) {
            // The admitted-facts basis is injected as a context block in a
            // user message (previously a system message). Tool results also
            // carry facts, so exclude tool-role messages.
            let basis = messages
                .iter()
                .filter(|message| message["role"] != "tool")
                .filter_map(|message| message["content"].as_str())
                .flat_map(str::lines)
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|message| {
                    message["facts"].is_array() && message.get("revision").is_some()
                })
                .unwrap_or_else(|| {
                    let rendered: Vec<String> = messages
                        .iter()
                        .map(|message| {
                            format!(
                                "{}:{}",
                                message["role"],
                                message["content"]
                                    .to_string()
                                    .chars()
                                    .take(400)
                                    .collect::<String>()
                            )
                        })
                        .collect();
                    panic!(
                        "the admitted facts in the actual provider request at sequence {sequence}; messages: {rendered:?}"
                    )
                });
            let expected_revision = [1, 1, 2, 3, 3, 3, 4][sequence - 3];
            assert_eq!(basis["revision"], expected_revision);
            assert_eq!(basis["facts"].as_array().unwrap().len(), expected_revision);
        }
        if sequence == 0 {
            provider_ready
                .lock()
                .unwrap()
                .recv_timeout(WATCHDOG)
                .expect("file fixture in the admitted workspace");
            let tools = request["tools"]
                .as_array()
                .expect("tool gateway specs on Round-0 wire");
            for gateway in ["search_tools", "execute"] {
                assert!(
                    tools.iter().any(|tool| tool["function"]["name"] == gateway),
                    "expected {gateway} on Round-0 wire"
                );
            }
            for deferred in ["read_files", "read_working_facts", "record_working_fact"] {
                assert!(
                    !tools
                        .iter()
                        .any(|tool| tool["function"]["name"] == deferred),
                    "expected {deferred} deferred off Round-0 wire"
                );
            }
        }
        let tool_result = || {
            let last = messages.last().unwrap();
            assert_eq!(last["role"], "tool", "{sequence}: {last}");
            let text = last["content"].as_str().unwrap();
            serde_json::from_str::<Value>(text).unwrap_or_else(|error| {
                panic!("native working-fact tool JSON at round {sequence}: {error}: {text}")
            })
        };
        let (body, finish) = match sequence {
            0 => (
                sse_tool_call(
                    "read-source",
                    "read_files",
                    &json!({
                        "path":"result.txt","bind_sources":true
                    })
                    .to_string(),
                ),
                "tool_calls",
            ),
            1 => {
                let result = tool_result();
                assert_eq!(
                    result["content"],
                    format!("   1\t{QUOTE}\n[Showing lines 1-1 of 1]")
                );
                assert_eq!(result["sources"][0]["kind"], "file");
                *source.lock().unwrap() = result["sources"][0].clone();
                let mut fake = result["sources"][0].clone();
                fake["quote"] = "Fabricated text.".into();
                (
                    sse_tool_call(
                        "unverified-proposal",
                        "record_working_fact",
                        &json!({
                            "revision":0,"kind":"observation","text":fake["quote"],"sources":[fake]
                        })
                        .to_string(),
                    ),
                    "tool_calls",
                )
            }
            2 => {
                assert_eq!(tool_result()["code"], "invalid_proposal");
                let mut exact = source.lock().unwrap().clone();
                exact["quote"] = QUOTE.into();
                (
                    sse_tool_call(
                        "exact-proposal",
                        "record_working_fact",
                        &json!({
                            "revision":0,"kind":"observation","text":QUOTE,"sources":[exact]
                        })
                        .to_string(),
                    ),
                    "tool_calls",
                )
            }
            3 => {
                let result = tool_result();
                assert_eq!(result["revision"], 1, "{result}");
                assert_eq!(result["facts"][0]["status"], "observed");
                (
                    sse_tool_call(
                        "read-facts",
                        "read_working_facts",
                        r#"{"include_tool_sources":true}"#,
                    ),
                    "tool_calls",
                )
            }
            4 => {
                let result = tool_result();
                assert_eq!(result["revision"], 1);
                assert_eq!(result["facts"][0]["text"], QUOTE);
                let mut historical = result["toolSources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|source| source["toolCallId"] == "read-source")
                    .expect("the acknowledged file-read tool result")
                    .clone();
                assert_eq!(historical["temporality"], "historical_execution");
                historical["quote"] = QUOTE.into();
                (
                    sse_tool_call(
                        "historical-proposal",
                        "record_working_fact",
                        &json!({
                            "revision":1,"kind":"observation","text":QUOTE,
                            "sources":[historical],
                        })
                        .to_string(),
                    ),
                    "tool_calls",
                )
            }
            5 => {
                let result = tool_result();
                assert_eq!(result["revision"], 2, "{result}");
                let requirement = provider_criterion.lock().unwrap().clone();
                (
                    sse_tool_call("requirement-proposal", "record_working_fact", &json!({
                        "revision":2,"kind":"observation","text":REQUIREMENT,"sources":[requirement],
                    }).to_string()),
                    "tool_calls",
                )
            }
            6 => {
                let result = tool_result();
                assert_eq!(result["revision"], 3, "{result}");
                (
                    sse_tool_call(
                        "archived-read",
                        "read_files",
                        r#"{"reads":[{"path":"archive.txt"},{"path":"continuation.txt"}],"bind_sources":true}"#,
                    ),
                    "tool_calls",
                )
            }
            7 => {
                let output = messages
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "tool")
                    .and_then(|message| message["content"].as_str())
                    .expect("large result preview");
                assert!(!output.contains(ARCHIVED_QUOTE));
                assert!(output.len() < DEFAULT_MAX_INLINE_TOOL_CHARS);
                assert!(
                    output.contains("Full output saved to ") && output.contains("Call `read_file`")
                );
                (
                    sse_tool_call(
                        "discover-archived",
                        "read_working_facts",
                        r#"{"include_tool_sources":true}"#,
                    ),
                    "tool_calls",
                )
            }
            8 => {
                let result = tool_result();
                let mut archive = result["toolSources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|source| source["toolCallId"] == "archived-read")
                    .expect("the acknowledged archive result")
                    .clone();
                archive["quote"] = ARCHIVED_QUOTE.into();
                (
                    sse_tool_call("archive-proposal", "record_working_fact", &json!({
                        "revision":3,"kind":"observation","text":ARCHIVED_QUOTE,"sources":[archive],
                    }).to_string()),
                    "tool_calls",
                )
            }
            9 => {
                let result = tool_result();
                assert_eq!(result["revision"], 4, "{result}");
                (sse_text("Working facts verified."), "stop")
            }
            _ => (
                sse_text("Working facts fixture encountered an unexpected round."),
                "stop",
            ),
        };
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(
            &mut socket,
            &(body + &sse_finish(finish) + "data: [DONE]\n\n"),
        )
        .unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &data, &provider.base_url());
    } else {
        seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    }
    let state = root.join("resident.json");
    let stderr = root.join("engine.stderr");
    let child = ResidentChild::spawn_with_state(
        &storage,
        &data,
        &root.join("control.json"),
        "",
        "worker-working-fact-fixture",
        stderr.clone(),
        Some(&state),
    );
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let conversation = "working-fact-file-source";
    let pair = app.request(
        "POST",
        &format!("/api/v4/conversations/{conversation}/turns"),
        token,
        Some(json!({
            "commandId":"bound-working-fact-turn",
            "message":{"text":"Keep the verified working file observation."},
            "config":{"model":"gpt-4.1","streamingToolExec":true},
            "conversation":{"allowCreate":true},
        })),
        200,
    );
    let turn = pair["data"]["attempt"]["turnId"].as_str().unwrap();
    let task = &pair["data"]["attempt"]["taskId"];
    let attempt_id = pair["data"]["attempt"]["attemptId"].as_str().unwrap();
    let attempt =
        tofu_core_rs::engine::storage_v2::read_attempt(&client, OWNER_ID, attempt_id, true)
            .unwrap();
    let workspace = Path::new(attempt["config"]["projectPath"].as_str().unwrap());
    let source_file = workspace.join("result.txt");
    fs::write(&source_file, format!("{QUOTE}\n")).unwrap();
    // Each file fits a single read. Their combined tool result exceeds the
    // inline budget and places the exact quote outside both preview edges.
    let padding = "x".repeat(DEFAULT_MAX_INLINE_TOOL_CHARS / 2);
    fs::write(
        workspace.join("archive.txt"),
        format!("{padding}\n{ARCHIVED_QUOTE}\n"),
    )
    .unwrap();
    fs::write(workspace.join("continuation.txt"), padding).unwrap();
    let review_path = format!("/api/v4/conversations/{conversation}/turns/{turn}/review");
    let review =
        |revision: i64, text: &str| {
            app.request("POST", &review_path, token, Some(json!({
            "action":"requirements","requirementsRevision":revision,"objective":"Keep evidence",
            "criteria":[{"id":"source","text":text,"kind":"requirement"}],"outputs":[],
        })), 200)["data"].clone()
        };
    let requirements = review(0, REQUIREMENT);
    let digest = requirements["criteria"][0]["digest"]
        .as_str()
        .expect("Turn requirement digest");
    *criterion.lock().unwrap() = json!({
        "kind":"criterion","targetKind":"turn","id":turn,"criterionId":"source",
        "version":digest,"quote":REQUIREMENT,
    });
    workspace_ready.send(()).unwrap();
    let final_turn = wait_until("working fact tool settlement", || {
        let row = read_turn_record(&client, OWNER_ID, conversation, turn).ok()?;
        matches!(row["status"].as_str(), Some("completed" | "failed")).then_some(row)
    });
    assert_eq!(
        final_turn["status"],
        "completed",
        "{final_turn}; {}",
        fs::read_to_string(stderr).unwrap_or_default()
    );
    assert_eq!(round.load(Ordering::SeqCst), 10);
    let endpoint = format!("/api/v4/conversations/{conversation}/working-facts");
    let read = || app.request("GET", &endpoint, token, None, 200)["data"].clone();
    let committed = read();
    assert_eq!(committed["revision"], 4);
    let usage = app.request("GET", &format!("{endpoint}/consumers"), token, None, 200);
    let consumer = &usage["data"]["consumers"][0];
    assert_eq!(consumer["taskId"], *task);
    assert_eq!(consumer["consumptionUncertain"], false);
    let dependencies = consumer["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 4);
    assert!(dependencies
        .iter()
        .all(|row| row["confirmedLastRevision"] == 1));
    assert_eq!(committed["facts"][0]["producerTaskId"], *task);
    assert_eq!(committed["facts"][0]["status"], "observed");

    // The same owner and revision are insufficient after the Attempt settled.
    use tofu_contracts::working_facts_records::{ScopedRecord, WORKER_ADMISSION};
    let scope = ScopedRecord::new(OWNER_ID, None, conversation, |bytes| {
        format!("{:x}", sha2::Sha256::digest(bytes))
    });
    let lookup = scope.request();
    let before = client
        .query("record.get", Some(&lookup), None, None)
        .unwrap();
    let (mut document, revision) = scope.into_document(before.clone()).unwrap();
    document.insert("facts".into(), json!({}));
    let mut write = scope
        .prepare_write(document, revision, |bytes| {
            format!("{:x}", sha2::Sha256::digest(bytes))
        })
        .unwrap();
    write.request.insert(
        WORKER_ADMISSION.into(),
        json!({
            "turn_id":turn,
            "attempt_id":pair["data"]["attempt"]["attemptId"],
            "worker_claim":{"worker_id":"worker-working-fact-fixture","fencing_token":1},
        }),
    );
    let refused = client
        .command(
            "record.put",
            Some(&write.request),
            Some(&write.command_id),
            None,
        )
        .expect_err("a settled Attempt cannot publish a replacement fact document");
    assert_eq!(refused.code, "database_conflict");
    assert_eq!(
        client
            .query("record.get", Some(&lookup), None, None)
            .unwrap(),
        before
    );

    fs::write(&source_file, "The file changed after the task settled.\n").unwrap();
    assert_eq!(
        review(1, "Use the revised requirement.")["requirementsRevision"],
        2
    );
    let changed = read();
    let facts = changed["facts"].as_array().unwrap();
    let status = |kind: &str| {
        &facts
            .iter()
            .find(|fact| fact["sources"][0]["kind"] == kind)
            .unwrap()["status"]
    };
    assert_eq!(status("file"), "stale");
    let tool_facts: Vec<_> = facts
        .iter()
        .filter(|fact| fact["sources"][0]["kind"] == "tool_result")
        .collect();
    assert_eq!(tool_facts.len(), 2);
    assert!(tool_facts.iter().all(|fact| fact["status"] == "observed"));
    assert_eq!(status("criterion"), "stale");
    let impact = app.request("GET", &format!("{endpoint}/consumers"), token, None, 200);
    let affected = &impact["data"]["consumers"][0];
    assert_eq!(affected["requiresRevalidation"], true);
    assert_eq!(affected["consumptionUncertain"], false);
    let changed_dependencies = affected["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["status"] == "changed")
        .count();
    assert_eq!(changed_dependencies, 2);
    child.terminate_and_expect_clean_exit();
}
