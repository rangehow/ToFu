//! An attended token cap must constrain the model before transport entry.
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
fn sqlite_attended_token_budget_refuses_before_model_transport() {
    let root = scratch("sqlite-attended-token-budget");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        None,
        Some(&sidecar),
    );
}

#[test]
fn tofudb_attended_token_budget_refuses_before_model_transport() {
    let root = scratch("tofudb-attended-token-budget");
    let authority = start_native_authority(&root, false);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
        Some("1"),
        None,
    );
}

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
) {
    let client = connect_authority(&root, &connection);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut catalog = super::paper_podcast_reads::routing(address, false, 1);
    catalog["document"]["models"][0]["context_window"] = json!(32768);
    catalog["document"]["offerings"][0]["context_window"] = json!(32768);
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({
        "input":0,"output":0,"cache_read":0,"cache_write":0,"currency":"USD","unit":"per_million_tokens",
    });
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some("token-budget-catalog"),
            None,
        )
        .unwrap();
    let principal = json!({"kind":"user","subject_id":"token-budget-owner",
        "owner_user_id":1,"tenant_id":tenant,"scopes":[]});
    let cases = [
        ("legacy-running", Some(1024_u64), None, None),
        ("zero-cap", Some(0), None, None),
        ("finite-cap", Some(1024), None, None),
        ("max-cap", Some(9_007_199_254_740_991), None, None),
        ("no-provider", Some(1024), None, None),
        ("expired-cap", Some(1024), None, Some(1)),
        (
            "combined-cap",
            Some(1024),
            Some(1),
            Some(now_ms() / 1000 + 3600),
        ),
        ("no-tools", None, Some(0), None),
        ("unbounded", None, None, None),
    ];
    let enqueue = |(name, tokens, tools, deadline): (
        &'static str,
        Option<u64>,
        Option<u64>,
        Option<u64>,
    )| {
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
        let limits = json!({"max_tokens":tokens,"max_tool_calls":tools,"deadline":deadline});
        let model = if name == "no-provider" {
            "missing-budget-fixture-model"
        } else {
            MODEL
        };
        let body = json!({"conversation_id":name,"user_id":1,"command_id":command,
            "input_projection":{"content":format!("Token preflight case {name}.")},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,"dispatch_principal":principal,
            "config":{"model":model,"executionLimits":limits,
                "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
        });
        let pair = client
            .command("turn.create_pair", body.as_object(), Some(&command), None)
            .unwrap();
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let task = pair["attempt"]["taskId"].as_str().unwrap().to_owned();
        assert_eq!(
            read_attempt(&client, 1, &attempt, true).unwrap()["config"]["executionLimits"],
            limits
        );
        (
            name,
            pair["turn"]["turnId"].as_str().unwrap().to_owned(),
            attempt,
            task,
        )
    };
    let abandoned = enqueue(cases[0]);
    let prior = claim_next_worker_job(
        &client,
        "expired-token-budget-worker",
        &["conversation-attempt"],
        now_ms(),
        10_000,
        "claim-expiring-token-budget",
    )
    .unwrap();
    assert_eq!(prior["taskId"], abandoned.3, "{prior}");
    let old_claim = WorkerClaim::from_job_document(&prior, "expired-token-budget-worker").unwrap();
    let started = start_attempt(
        &client,
        1,
        &abandoned.2,
        &abandoned.3,
        &old_claim,
        None,
        "old-token-budget-start",
    )
    .unwrap();
    assert_eq!(started["status"], "running", "{started}");
    let initial = read_turn_record(&client, 1, abandoned.0, &abandoned.1).unwrap();
    let durable = StorageV2DurableStore::new(
        Arc::new(connect_authority(&root, &connection)),
        StorageIdentity {
            owner_user_id: 1,
            conversation_id: abandoned.0.to_owned(),
            task_id: abandoned.3.clone(),
            turn_id: abandoned.1.clone(),
            attempt_id: abandoned.2.clone(),
        },
        CheckpointArchive {
            archive_id: format!("ckpt-{}", abandoned.2),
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
    .with_publication_fence(old_claim.to_json(), None);
    let checkpoint = build_checkpoint(
        &CheckpointInput {
            turn_id: &abandoned.1,
            attempt_id: &abandoned.2,
            messages: &[ModelMessage::text(
                Role::User,
                "Abandoned bounded token prompt",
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

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let finished = Arc::new(AtomicBool::new(false));
    let provider = {
        let seen = Arc::clone(&seen);
        let finished = Arc::clone(&finished);
        thread::spawn(move || serve_provider(listener, seen, finished))
    };
    let log = root.join("resident.stderr");
    let mut resident = start_swarm_resident(&root, &log, address, "token-budget-fixture-resident");
    let mut terminal = Vec::new();
    for case in cases {
        let (name, turn, attempt, task) = if case.0 == "legacy-running" {
            abandoned.clone()
        } else {
            enqueue(case)
        };
        let horizon = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        loop {
            let saved = read_attempt(&client, 1, &attempt, false).unwrap();
            let job = json!({"task_id":task,"user_id":1});
            let job = client
                .query("worker_job.get", job.as_object(), None, None)
                .unwrap();
            if matches!(
                job["status"].as_str(),
                Some("cancelled" | "failed" | "succeeded")
            ) {
                let row = read_turn_record(&client, 1, name, &turn).unwrap();
                terminal.push((name, attempt, job, row));
                break;
            }
            assert!(
                Instant::now() < horizon && resident.child.try_wait().unwrap().is_none(),
                "worker did not settle {name}: {saved}; {job}\n{}",
                std::fs::read_to_string(&log).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
    let (_, source, _, source_row) = terminal
        .iter()
        .find(|(name, ..)| *name == "legacy-running")
        .unwrap();
    assert_eq!(source_row["currentAttemptId"], *source, "{source_row}");
    assert_eq!(source_row["status"], "interrupted", "{source_row}");
    let turn = source_row["turnId"].as_str().unwrap();
    let command = "try-unbounded-token-successor";
    let proposal = json!({
        "conversation_id":"legacy-running", "turn_id":turn, "user_id":1,
        "command_id":command, "operation":"continue", "dispatch_mode":"conversation_executor",
        "expected_projection_revision":source_row["projectionRevision"],
        "config":{"model":MODEL},
    });
    let successor = match sqlite {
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
    let successor_id = successor["attempt"]["attemptId"].as_str().unwrap();
    let successor_config = read_attempt(&client, 1, successor_id, true).unwrap();
    assert_eq!(
        successor_config["config"]["_resumeSource"]["attemptId"],
        *source
    );
    assert!(
        successor_config["config"]["executionLimits"].is_null(),
        "{successor_config}"
    );
    let dispatched = dispatch_attempt_worker(
        &client,
        1,
        successor_id,
        now_ms(),
        "dispatch-unbounded-token-successor",
    )
    .unwrap();
    let successor_task = dispatched["job"]["taskId"].as_str().unwrap();
    assert_eq!(dispatched["attempt"]["taskId"], successor_task);
    let successor_limit = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let saved = read_attempt(&client, 1, successor_id, false).unwrap();
        let query = json!({"task_id":successor_task,"user_id":1});
        let worker = client
            .query("worker_job.get", query.as_object(), None, None)
            .unwrap();
        if saved["status"] == "failed" && worker["status"] == "failed" {
            assert_eq!(worker["leaseDeadlineMs"], 0, "{worker}");
            let recovered = read_turn_record(&client, 1, "legacy-running", turn).unwrap();
            assert_eq!(
                recovered["settlement"]["error"]["detail"], "execution_budget_resume_unavailable",
                "{recovered}"
            );
            assert!(
                recovered["projection"].get("usage").is_none(),
                "{recovered}"
            );
            break;
        }
        assert!(
            Instant::now() < successor_limit && resident.child.try_wait().unwrap().is_none(),
            "token budget successor did not settle: {saved}
{}",
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
    finished.store(true, Ordering::Release);
    provider.join().unwrap();
    let mut observed = seen.lock().unwrap().clone();
    observed.sort_unstable();
    assert_eq!(observed, ["no-tools", "unbounded"], "{terminal:?}");
    for (name, attempt, job, row) in terminal {
        assert_eq!(job["leaseDeadlineMs"], 0, "{job}");
        if name == "unbounded" || name == "no-tools" {
            assert_eq!(job["status"], "succeeded", "{job}");
            assert_eq!(row["projection"]["usage"]["totalTokens"], 15, "{row}");
        } else if name == "legacy-running" {
            assert_eq!(row["status"], "interrupted", "{row}");
            assert_eq!(row["currentAttemptId"], attempt, "{row}");
            assert_eq!(job["status"], "cancelled", "{job}");
            assert!(
                job["fencingToken"].as_u64().unwrap() > old_claim.fencing_token,
                "{job}"
            );
        } else {
            let expected = match name {
                "zero-cap" => "execution_token_budget_exhausted",
                "expired-cap" => "execution_deadline_exceeded",
                _ => "execution_token_budget_unavailable",
            };
            assert_eq!(job["status"], "failed", "{job}");
            assert_eq!(row["status"], "failed", "{row}");
            assert_eq!(row["settlement"]["error"]["detail"], expected, "{row}");
            assert_eq!(row["settlement"]["resumeOptions"], json!([]), "{row}");
            assert!(row["projection"].get("usage").is_none(), "{row}");
        }
    }
}

fn serve_provider(listener: TcpListener, seen: Arc<Mutex<Vec<String>>>, finished: Arc<AtomicBool>) {
    listener.set_nonblocking(true).unwrap();
    while !finished.load(Ordering::Acquire) {
        let (socket, _) = match listener.accept() {
            Ok(stream) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("fixture provider failed: {error}"),
        };
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(socket);
        let request = read_request(&mut wire);
        let case = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|msg| {
                msg["content"]
                    .as_str()?
                    .strip_prefix("Token preflight case ")?
                    .strip_suffix('.')
            })
            .unwrap_or_else(|| panic!("unexpected request {request}"));
        seen.lock().unwrap().push(case.into());
        send(
            &mut wire,
            json!({"content":"Local provider answer.\n[END_TURN: done]"}),
            "stop",
        );
    }
}
