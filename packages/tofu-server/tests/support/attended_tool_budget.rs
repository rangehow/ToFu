//! Exercise a real local file tool and a nested agent request under an attended tool allowance.
use super::swarm_dispatch::{connect_authority, read_request, send, start_swarm_resident, MODEL};
use super::*;
use tofu_core_rs::engine::checkpoint::{build_checkpoint, CheckpointInput};
use tofu_core_rs::engine::ports::{DurableStore, StoreError};
use tofu_core_rs::engine::serve::LiveProjection;
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, dispatch_attempt_worker, read_attempt, read_turn_record, start_attempt,
    CheckpointArchive, SteerRequeue, StorageIdentity, StorageV2DurableStore, WorkerClaim,
};
use tofu_core_rs::engine::types::{Message as ModelMessage, Role};

struct NoopRequeue;
impl SteerRequeue for NoopRequeue {
    fn requeue(&self, _: &StorageIdentity, _: &Value, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
}

#[test]
fn sqlite_attended_tool_budget_counts_flat_reads_and_blocks_nested_agents() {
    verify_sqlite(None);
}

#[test]
fn sqlite_attended_combined_tool_budget_counts_reads_and_preserves_recovery() {
    verify_sqlite(Some(now_ms() / 1000 + 3600));
}

fn verify_sqlite(deadline: Option<u64>) {
    let root = scratch("sqlite-attended-tool-budget");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify(root, connection, None, Some(&sidecar), deadline);
}

#[test]
fn tofudb_attended_tool_budget_counts_flat_reads_and_blocks_nested_agents() {
    verify_tofudb(None);
}

#[test]
fn tofudb_attended_combined_tool_budget_counts_reads_and_preserves_recovery() {
    verify_tofudb(Some(now_ms() / 1000 + 3600));
}

fn verify_tofudb(deadline: Option<u64>) {
    let root = scratch("tofudb-attended-tool-budget");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    verify(root, connection, Some("1"), None, deadline);
}

const FIRST_FILE: &str = "first owned budget fixture contents";
const SECOND_FILE: &str = "second owned budget fixture contents";
const CHILD_OBJECTIVE: &str = "Nested tool budget fixture child.";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn verify(
    root: PathBuf,
    connection: Value,
    tenant: Option<&str>,
    sqlite: Option<&manual_compaction_sql::Sidecar>,
    deadline: Option<u64>,
) {
    let client = connect_authority(&root, &connection);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut catalog = super::paper_podcast_reads::routing(address, false, 1);
    catalog["document"]["models"][0]["context_window"] = json!(128000);
    catalog["document"]["offerings"][0]["context_window"] = json!(128000);
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({
        "input":0,"output":0,"cache_read":0,"cache_write":0,"currency":"USD","unit":"per_million_tokens",
    });
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some("tool-budget-catalog"),
            None,
        )
        .unwrap();
    std::fs::write(root.join("data/budget-first.txt"), FIRST_FILE).unwrap();
    std::fs::write(root.join("data/budget-second.txt"), SECOND_FILE).unwrap();
    let principal = json!({"kind":"user","subject_id":"tool-budget-owner",
        "owner_user_id":1,"tenant_id":tenant,"scopes":[]});
    let mut attempts = Vec::new();
    let mut expired_claim = None;
    for (name, cap) in [
        ("capped-abandoned", Some(1)),
        ("capped-read", Some(1)),
        ("capped-nested", Some(3)),
        ("uncapped-read", None),
    ] {
        let create = json!({"conv_id":name,"user_id":1});
        client
            .command(
                "conversation.create",
                create.as_object(),
                Some(&format!("{name}-conversation")),
                None,
            )
            .unwrap();
        let command = format!("{name}-pair");
        let mut config = json!({"model":MODEL,
            "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal},
            "tools":[{"type":"function","function":{"name":"read_file","description":"Read an owned fixture file.",
                  "parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}],
        });
        if let Some(cap) = cap {
            config["executionLimits"] =
                json!({"max_tokens":null, "max_tool_calls":cap, "deadline":deadline});
        }
        let body = json!({
            "conversation_id":name,"user_id":1,"command_id":command,
            "input_projection":{"content":format!("Tool scope case {name}.")},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "dispatch_principal":principal,"config":config,
        });
        let pair = client
            .command("turn.create_pair", body.as_object(), Some(&command), None)
            .unwrap();
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        assert_eq!(
            read_attempt(&client, 1, &attempt, true).unwrap()["config"]["executionLimits"],
            config["executionLimits"]
        );
        if name == "capped-abandoned" {
            // A legacy low-level worker may have entered an Attempt with a
            // short durable lease and no stored process identity.
            let prior = claim_next_worker_job(
                &client,
                "fixture-expired-budget-worker",
                &["conversation-attempt"],
                now_ms(),
                10_000,
                "claim-expiring-tool-budget",
            )
            .unwrap();
            assert_eq!(
                prior["taskId"],
                format!("conversation-attempt:{attempt}"),
                "{prior}"
            );
            let claim =
                WorkerClaim::from_job_document(&prior, "fixture-expired-budget-worker").unwrap();
            let entered = start_attempt(
                &client,
                1,
                &attempt,
                prior["taskId"].as_str().unwrap(),
                &claim,
                None,
                "start-expiring-tool-budget",
            )
            .unwrap();
            assert_eq!(entered["status"], "running", "{entered}");
            let turn_id = pair["turn"]["turnId"].as_str().unwrap();
            let initial = read_turn_record(&client, 1, name, turn_id).unwrap();
            let durable = StorageV2DurableStore::new(
                Arc::new(connect_authority(&root, &connection)),
                StorageIdentity {
                    owner_user_id: 1,
                    conversation_id: name.to_owned(),
                    task_id: prior["taskId"].as_str().unwrap().to_owned(),
                    turn_id: turn_id.to_owned(),
                    attempt_id: attempt.clone(),
                },
                CheckpointArchive {
                    archive_id: format!("ckpt-{attempt}"),
                    created_at_ms: now_ms(),
                },
                Arc::new(LiveProjection::new(
                    initial["projectionRevision"].as_u64().unwrap(),
                    1,
                    String::new(),
                    String::new(),
                    Vec::new(),
                )),
                Arc::new(NoopRequeue),
            )
            .unwrap()
            .with_publication_fence(claim.to_json(), None);
            let checkpoint = build_checkpoint(
                &CheckpointInput {
                    turn_id,
                    attempt_id: &attempt,
                    messages: &[ModelMessage::text(
                        Role::User,
                        "Abandoned bounded tool prompt",
                    )],
                    includes_current_run: true,
                    unverified_inbox_delivery: false,
                    repeatable_cut_call_ids: &[],
                    prior_turn_tool_count: 0,
                    content: "",
                    thinking: "",
                },
                None,
            )
            .unwrap();
            durable.save_checkpoint(&checkpoint).unwrap();
            expired_claim = Some((attempt.clone(), claim.fencing_token));
        }
        attempts.push((
            name,
            pair["turn"]["turnId"].as_str().unwrap().to_owned(),
            attempt,
        ));
    }

    let (seen, observed) = mpsc::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let provider = {
        let finished = Arc::clone(&finished);
        thread::spawn(move || serve_provider(listener, seen, finished))
    };
    let log = root.join("resident.stderr");
    let mut resident = start_swarm_resident(&root, &log, address, "tool-budget-fixture-resident");
    let mut outcome_rows = std::collections::BTreeMap::new();
    for (name, turn, attempt) in attempts {
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        loop {
            let state = read_attempt(&client, 1, &attempt, false).unwrap();
            if matches!(
                state["status"].as_str(),
                Some("completed" | "failed" | "interrupted")
            ) {
                let row = read_turn_record(&client, 1, name, &turn).unwrap();
                outcome_rows.insert(name, row);
                break;
            }
            assert!(
                Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
                "worker did not settle {name}: {state}\n{}",
                std::fs::read_to_string(&log).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
    let read = &outcome_rows["capped-read"];
    assert_eq!(
        read["settlement"]["error"]["detail"], "execution_tool_budget_exhausted",
        "{read}"
    );
    let abandoned = &outcome_rows["capped-abandoned"];
    let (abandoned_attempt, original_fence) = expired_claim.unwrap();
    let task = json!({"user_id":1,"task_id":format!("conversation-attempt:{abandoned_attempt}")});
    let finish = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let job = client
            .query("worker_job.get", task.as_object(), None, None)
            .unwrap();
        if job["status"] == "cancelled" {
            assert_eq!(job["leaseDeadlineMs"], 0, "{job}");
            assert!(
                job["fencingToken"].as_u64().unwrap() > original_fence,
                "{job}"
            );
            break;
        }
        assert!(Instant::now() < finish, "{job}");
        thread::sleep(Duration::from_millis(25));
    }
    let turn = abandoned["turnId"].as_str().unwrap();
    let still_retired = read_turn_record(&client, 1, "capped-abandoned", turn).unwrap();
    assert_eq!(
        still_retired["currentAttemptId"], abandoned_attempt,
        "{still_retired}"
    );
    assert_eq!(still_retired["status"], "interrupted", "{still_retired}");

    // The client-supplied continuation omits the limit, but storage anchors
    // it to the exact interrupted source Attempt and that saved limit.
    let command = "try-bounded-checkpoint-continue";
    let proposal = json!({
        "conversation_id":"capped-abandoned", "turn_id":turn, "user_id":1,
        "command_id":command, "operation":"continue", "dispatch_mode":"conversation_executor",
        "expected_projection_revision":still_retired["projectionRevision"],
        "config":{"model":MODEL},
    });
    let retry = match sqlite {
        // Seed an older accepted successor at the SQLite authority. The
        // scoped client intentionally does not expose this former producer.
        Some(sidecar) => sidecar.seed("turn.attempt.create", proposal, command),
        None => client
            .command(
                "turn.attempt.create",
                proposal.as_object(),
                Some(command),
                None,
            )
            .unwrap(),
    };
    let successor = retry["attempt"]["attemptId"].as_str().unwrap();
    let accepted = read_attempt(&client, 1, successor, true).unwrap();
    assert_eq!(
        accepted["config"]["_resumeSource"]["attemptId"], abandoned_attempt,
        "{accepted}"
    );
    assert!(
        accepted["config"]["executionLimits"].is_null(),
        "{accepted}"
    );
    dispatch_attempt_worker(
        &client,
        1,
        successor,
        now_ms(),
        "dispatch-bounded-checkpoint-continue",
    )
    .unwrap();
    let until = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let state = read_attempt(&client, 1, successor, false).unwrap();
        if state["status"] == "failed" {
            let refused = read_turn_record(&client, 1, "capped-abandoned", turn).unwrap();
            assert_eq!(
                refused["settlement"]["error"]["detail"], "execution_budget_resume_unavailable",
                "{refused}"
            );
            break;
        }
        assert!(Instant::now() < until, "{state}");
        thread::sleep(Duration::from_millis(25));
    }
    let swarm_key = json!({"swarm_key":"swarm:1:capped-nested","user_id":1,"include_agents":true});
    let nested = client
        .query("swarm.session.get", swarm_key.as_object(), None, None)
        .unwrap();
    let mut result = observed
        .try_iter()
        .collect::<std::collections::BTreeSet<_>>();
    if nested.is_object() {
        // If a launch escaped, gather the actual nested provider request before
        // tearing down this isolated fixture.
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        while !result.contains("nested-child") {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let Ok(item) = observed.recv_timeout(remaining) else {
                break;
            };
            result.insert(item);
        }
    }
    finished.store(true, Ordering::Release);
    provider.join().unwrap();
    result.extend(observed.try_iter());
    for required in [
        "capped-read:first",
        "capped-read:receipt-first",
        "capped-nested:first",
        "uncapped-read:first",
        "uncapped-read:receipt-first",
        "uncapped-read:receipt-second",
    ] {
        assert!(
            result.contains(required),
            "missing {required}: {result:?}; {outcome_rows:?}"
        );
    }
    assert!(
        !result.contains("capped-read:receipt-second"),
        "{result:?}; {outcome_rows:?}"
    );
    assert!(
        !result.contains("nested-child") && nested.is_null(),
        "{result:?}; {nested}; {outcome_rows:?}"
    );
    for (name, detail, tool_call) in [
        (
            "capped-read",
            "execution_tool_budget_exhausted",
            "read-second",
        ),
        (
            "capped-nested",
            "execution_tool_unavailable_with_budget",
            "spawn-budget",
        ),
    ] {
        let row = &outcome_rows[name];
        assert_eq!(row["status"], "failed", "{row}");
        assert_eq!(row["settlement"]["error"]["detail"], detail, "{row}");
        let tools = row["projection"]["toolRounds"].as_array().unwrap();
        assert!(
            tools.iter().any(|tool| tool["toolCallId"] == tool_call
                && tool["executionEffect"]["state"] == "not_started"),
            "{tools:?}"
        );
    }
    let actual = outcome_rows["capped-read"]["projection"]["toolRounds"]
        .as_array()
        .unwrap();
    assert!(
        actual.iter().any(|tool| tool["toolCallId"] == "read-first"
            && tool["executionEffect"]["state"] == "returned"
            && tool["toolContent"]
                .as_str()
                .is_some_and(|body| body.contains(FIRST_FILE))),
        "{actual:?}"
    );
    assert_eq!(
        outcome_rows["uncapped-read"]["status"], "completed",
        "{outcome_rows:?}"
    );
}

fn serve_provider(listener: TcpListener, seen: mpsc::Sender<String>, finished: Arc<AtomicBool>) {
    listener.set_nonblocking(true).unwrap();
    while !finished.load(Ordering::Acquire) {
        let (stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("fixture accept failed: {error}"),
        };
        stream
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(stream);
        let body = read_request(&mut wire);
        let messages = body["messages"].as_array().unwrap();
        if messages
            .iter()
            .any(|msg| msg["role"] == "user" && msg["content"] == CHILD_OBJECTIVE)
        {
            seen.send("nested-child".into()).unwrap();
            send(&mut wire, json!({"content":"Child completed."}), "stop");
            continue;
        }
        let case = ["capped-read", "capped-nested", "uncapped-read"]
            .into_iter()
            .find(|name| {
                messages.iter().any(|msg| {
                    msg["role"] == "user" && msg["content"] == format!("Tool scope case {name}.")
                })
            })
            .unwrap_or_else(|| panic!("unexpected real local model request {body}"));
        let receipt = |key: &str| {
            messages
                .iter()
                .find(|entry| entry["role"] == "tool" && entry["tool_call_id"] == key)
                .and_then(|entry| entry["content"].as_str())
        };
        if let Some(text) = receipt("read-second") {
            assert!(text.contains(SECOND_FILE), "{text}");
            seen.send(format!("{case}:receipt-second")).unwrap();
            send(
                &mut wire,
                json!({"content":"Both fixture reads returned.\n[END_TURN: done]"}),
                "stop",
            );
        } else if let Some(text) = receipt("read-first") {
            assert!(text.contains(FIRST_FILE), "{text}");
            seen.send(format!("{case}:receipt-first")).unwrap();
            send_tool(
                &mut wire,
                "read-second",
                "read_file",
                json!({"path":"budget-second.txt"}),
            );
        } else if receipt("spawn-budget").is_some() {
            send(
                &mut wire,
                json!({"content":"Nested fixture launch returned.\n[END_TURN: done]"}),
                "stop",
            );
        } else {
            seen.send(format!("{case}:first")).unwrap();
            if case == "capped-nested" {
                send_tool(
                    &mut wire,
                    "spawn-budget",
                    "spawn_agents",
                    json!({
                        "agents":[{"agent_id":"nested-budget", "role":"reviewer", "objective":CHILD_OBJECTIVE}]
                    }),
                );
            } else {
                send_tool(
                    &mut wire,
                    "read-first",
                    "read_file",
                    json!({"path":"budget-first.txt"}),
                );
            }
        }
    }
}

fn send_tool(wire: &mut BufReader<TcpStream>, id: &str, name: &str, arguments: Value) {
    send(
        wire,
        json!({
            "tool_calls":[{"index":0,"id":id,"type":"function",
               "function":{"name":name,"arguments":arguments.to_string()}}],
        }),
        "tool_calls",
    );
}
