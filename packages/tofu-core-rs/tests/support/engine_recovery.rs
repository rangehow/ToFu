//! Scratch-only process-loss adapter for the Phase 4 engine. The parent owns
//! the disposable real storage.v2 authority; neither child owns its lifetime.
//! This verifies the completed view but cannot turn it into execution authority.

use super::real_authority::{command, fixture_client, Daemon};
use super::*;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::checkpoint::{message_json, resume_execution_digest};
use tofu_core_rs::engine::ports::{EventSink, ProviderPort, ProviderRequest, StreamItem, ToolPort};
use tofu_core_rs::engine::recovery::{
    interrupted_round, open_accepted_successor, retire_dead_source_attempt,
    settle_interrupted_effects, summarize_source_task_log, verify_and_adopt_checkpoint,
    AdoptRecoveryRequest, CheckpointPolicyExpectations, DeadProcessProof, OpenSuccessorRequest,
    RecoveryRefusalCode, RetireSourceRequest,
};
use tofu_core_rs::engine::redaction::ExactValueRedactor;
use tofu_core_rs::engine::session::{run, run_with_content, Ports, SessionConfig};
use tofu_core_rs::engine::storage_v2::{
    complete_worker_job, read_all_task_events, read_attempt, read_turn_record, WorkerClaim,
};
use tofu_core_rs::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};

const ARCHIVE: &str = "scratch-recovery-checkpoint";
const MODEL: &str = "synthetic-model";
const CHILD: &str = "scratch_recovery::engine_child";
const FRAME: &str = "scratch-engine-frame: ";
const NO_AUTHORITY: &str = "accepted_successor_and_claim_required";
const WATCHDOG: Duration = Duration::from_secs(30);

fn test_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn tool_call() -> ToolCall {
    ToolCall {
        id: "scratch-call".into(),
        name: "scratch_marker".into(),
        arguments: "{}".into(),
    }
}

fn user_message() -> Message {
    Message::text(Role::User, "Write one synthetic marker.")
}

fn record(path: &Path, value: &Value) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{value}").unwrap();
    file.sync_all().unwrap();
}

struct OfflinePorts<'a>(&'a Path);
impl ProviderPort for OfflinePorts<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        emit: &mut dyn FnMut(StreamItem),
        _: &CancelToken,
    ) -> ProviderOutcome {
        record(
            &self.0.join("dispatch.jsonl"),
            &json!({
                "model": request.model, "round": request.round,
                "messages": request.messages.iter().map(|m| message_json(m)).collect::<Vec<_>>(),
            }),
        );
        assert_eq!(request.round, 1, "the cut must precede dispatch two");
        let call = tool_call();
        emit(StreamItem::ToolCall(call.clone()));
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![call],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        }
    }
}
impl ToolPort for OfflinePorts<'_> {
    fn effect_class(&self, _: &str) -> EffectClass {
        EffectClass::Mutating
    }
    fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
        record(&self.0.join("effect.jsonl"), &json!({"call": call.id}));
        ToolRun::Finished {
            output: "marker written".into(),
            is_error: false,
        }
    }
}

/// The incident shape: round one settles a mutating call, round two enters a
/// second mutating call whose handler never returns — the process is killed
/// inside it. Nothing settles that call, so it reads as `entered` forever.
struct IntentKillPorts<'a>(&'a Path);
impl ProviderPort for IntentKillPorts<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        emit: &mut dyn FnMut(StreamItem),
        _: &CancelToken,
    ) -> ProviderOutcome {
        record(
            &self.0.join("dispatch.jsonl"),
            &json!({
                "model": request.model, "round": request.round,
                "messages": request.messages.iter().map(|m| message_json(m)).collect::<Vec<_>>(),
            }),
        );
        let call = match request.round {
            1 => tool_call(),
            2 => ToolCall {
                id: "scratch-call-cut".into(),
                name: "scratch_marker".into(),
                arguments: "{\"second\":true}".into(),
            },
            other => panic!("the cut must precede dispatch {other}"),
        };
        emit(StreamItem::ToolCall(call.clone()));
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![call],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        }
    }
}
impl ToolPort for IntentKillPorts<'_> {
    fn effect_class(&self, _: &str) -> EffectClass {
        EffectClass::Mutating
    }
    fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
        record(&self.0.join("effect.jsonl"), &json!({"call": call.id}));
        if call.id != "scratch-call-cut" {
            return ToolRun::Finished {
                output: "marker written".into(),
                is_error: false,
            };
        }
        // The intent is already committed (state `entered`): park inside the
        // handler so the parent's SIGKILL lands on a live mutating call.
        frame(&json!({"kind": "tool_entered", "callId": call.id}));
        loop {
            std::thread::park();
        }
    }
}

/// The scratch projector allocates task-log sequences independently of the
/// emitter's sequence; the intent and settlement also occupy ordinary rows.
struct OrderedProjection(AtomicU64, u64);
impl StorageProjection for OrderedProjection {
    fn prepare(
        &self,
        id: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        let seq = self.0.fetch_add(1, Ordering::SeqCst);
        let mut prepared = Projection(AtomicU64::new(0), 0).prepare(id, event, terminal)?;
        prepared.projection.insert("content".into(), json!(""));
        prepared.sequence = seq + 1;
        prepared.base_revision = self.1 + seq;
        Ok(prepared)
    }
}

fn bound_store(
    client: Arc<StorageV2Client>,
    identity: &StorageIdentity,
    revision: u64,
) -> StorageV2DurableStore {
    StorageV2DurableStore::new(
        client,
        identity.clone(),
        CheckpointArchive {
            archive_id: ARCHIVE.into(),
            created_at_ms: 100,
        },
        Arc::new(OrderedProjection(AtomicU64::new(0), revision)),
        Arc::new(Requeue::default()),
    )
    .unwrap()
}

fn expected_view(id: &StorageIdentity) -> Value {
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls.push(tool_call());
    json!({
        "turnId": id.turn_id, "attemptId": id.attempt_id,
        "status": "completed", "trigger": "checkpoint",
        "implementation": "suspended_working_context",
        "resumeWitness": {"version": 1, "turnId": id.turn_id, "toolRoundCount": 1,
                          "executionDigest": resume_execution_digest("", "")},
        "postMessages": [message_json(&user_message()), message_json(&assistant),
                         message_json(&Message::tool_result("scratch-call", "marker written"))],
    })
}

fn read_frontier(store: &StorageV2DurableStore) -> Result<Value, String> {
    // Read the exact archive, not the newest archive or a barrier value sent
    // back by the parent. The witness alone is not a grant for model entry.
    let archive = store.read_checkpoint(ARCHIVE).map_err(|e| e.message)?;
    let mut view = archive["archive"]["receipt"].clone();
    if !view.is_object() {
        return Err("checkpoint receipt is absent".into());
    }
    view["postMessages"] = archive["postMessages"].clone();
    if view != expected_view(store.identity()) {
        return Err("checkpoint receipt or post view differs from the supported frontier".into());
    }
    Ok(view)
}

fn frame(value: &Value) {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "\n{FRAME}{value}").unwrap();
    stdout.flush().unwrap();
}

struct Cut<'a>(&'a StorageV2DurableStore);
impl EventSink for Cut<'_> {
    fn publish(&self, event: &Value) {
        if event["type"] == "round_end" && event["reason"] == "tool_calls" {
            frame(&json!({"kind": "fault_ready", "archiveId": ARCHIVE,
                         "checkpoint": read_frontier(self.0).unwrap()}));
            loop {
                std::thread::park();
            }
        }
    }
}

/// Publishes nothing: the park has to happen inside the tool handler, not at a
/// round boundary.
struct QuietSink;
impl EventSink for QuietSink {
    fn publish(&self, _: &Value) {}
}

struct ContinueOfflinePorts<'a>(&'a Path);
impl ProviderPort for ContinueOfflinePorts<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        emit: &mut dyn FnMut(StreamItem),
        _: &CancelToken,
    ) -> ProviderOutcome {
        record(
            &self.0.join("dispatch.jsonl"),
            &json!({
                "model": request.model, "round": request.round,
                "messages": request.messages.iter().map(|m| message_json(m)).collect::<Vec<_>>(),
            }),
        );
        let text = "Completed after SIGKILL recovery.";
        emit(StreamItem::Text(text.into()));
        ProviderOutcome::Completed {
            text: text.into(),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        }
    }
}
impl ToolPort for ContinueOfflinePorts<'_> {
    fn effect_class(&self, _: &str) -> EffectClass {
        EffectClass::Mutating
    }
    fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
        panic!(
            "settled tool {} must NEVER be re-entered on successor continuation",
            call.id
        );
    }
}

#[test]
#[ignore = "child entry: requires a disposable parent-owned authority on stdin"]
fn engine_child() {
    let request: Value =
        serde_json::from_str(&io::stdin().lock().lines().next().unwrap().unwrap()).unwrap();
    let id = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "scratch-recovery".into(),
        turn_id: request["turnId"].as_str().unwrap().into(),
        attempt_id: request["attemptId"].as_str().unwrap().into(),
        task_id: "scratch-task".into(),
    };
    let client = fixture_client(u16::try_from(request["port"].as_u64().unwrap()).unwrap());
    let store = bound_store(client.clone(), &id, request["revision"].as_u64().unwrap());
    if request["phase"] == "inspect" {
        match read_frontier(&store) {
            Ok(view) => frame(&json!({"unsupported": NO_AUTHORITY, "archiveId": ARCHIVE,
                                     "verifiedCheckpoint": view})),
            Err(reason) => frame(&json!({"error": reason})),
        }
        return;
    }
    if request["phase"] == "adopt_and_continue" {
        let dead_pid = u32::try_from(request["deadPid"].as_u64().unwrap()).unwrap();
        let now_ms = test_now_ms();
        let retired = retire_dead_source_attempt(
            &client,
            &RetireSourceRequest {
                owner_user_id: 7,
                conversation_id: id.conversation_id.clone(),
                turn_id: id.turn_id.clone(),
                source_attempt_id: id.attempt_id.clone(),
                proof: DeadProcessProof::ExitedPid(dead_pid),
                cause: "server_restart".into(),
                now_ms,
                command_id: format!("retire-{}", id.attempt_id),
            },
        )
        .unwrap();
        let successor = open_accepted_successor(
            &client,
            &OpenSuccessorRequest {
                owner_user_id: 7,
                source: retired,
                operation: "continue".into(),
                config: json!({"model": MODEL}),
                worker_id: format!("fresh-worker-{}", std::process::id()),
                now_ms,
                lease_ms: 60_000,
                command_id: format!("restart-resume:{}", id.attempt_id),
                worker_process: None,
            },
        )
        .unwrap();
        let adopted = match verify_and_adopt_checkpoint(
            &client,
            &AdoptRecoveryRequest {
                owner_user_id: 7,
                conversation_id: id.conversation_id.clone(),
                turn_id: id.turn_id.clone(),
                successor_attempt_id: successor.attempt_id.clone(),
                successor_task_id: successor.task_id.clone(),
                claim: successor.claim.clone(),
                archive_id: ARCHIVE.into(),
                expectations: CheckpointPolicyExpectations {
                    forbid_uncertain_effects: true,
                    ..Default::default()
                },
                now_ms,
            },
        ) {
            Ok(adopted) => adopted,
            Err(error) => {
                frame(&json!({
                    "kind": "adoption_refused",
                    "code": format!("{:?}", error.code),
                    "detail": error.detail,
                }));
                return;
            }
        };
        let succ_id = StorageIdentity {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            task_id: successor.task_id.clone(),
            turn_id: id.turn_id.clone(),
            attempt_id: successor.attempt_id.clone(),
        };
        let succ_store = StorageV2DurableStore::new(
            client.clone(),
            succ_id.clone(),
            CheckpointArchive {
                archive_id: format!("ckpt-{}", successor.attempt_id),
                created_at_ms: now_ms,
            },
            Arc::new(OrderedProjection(
                AtomicU64::new(0),
                adopted.projection_revision,
            )),
            Arc::new(Requeue::default()),
        )
        .unwrap()
        .with_publication_fence(adopted.claim.to_json(), None);
        // The same settlement the resident engine runs: the killed call becomes a
        // durable `unknown` row plus its receipt in the resumed transcript.
        let mut resumed_messages = adopted.messages.clone();
        if let Err(error) = settle_interrupted_effects(
            &succ_store,
            &adopted.interrupted_effects,
            interrupted_round(&adopted.checkpoint_receipt),
            &mut resumed_messages,
        ) {
            frame(&json!({
                "kind": "settlement_refused",
                "code": error.code.as_str(),
                "detail": error.detail,
            }));
            return;
        }
        let offline = ContinueOfflinePorts(Path::new(request["root"].as_str().unwrap()));
        let config = SessionConfig {
            task_id: succ_id.task_id.clone(),
            turn_id: succ_id.turn_id.clone(),
            attempt_id: succ_id.attempt_id.clone(),
            owner_user_id: 7,
            primary_model: MODEL.into(),
            fallback_model: None,
            resumed_accepted_model: Some(MODEL.into()),
            auto_turn_retry_max: 0,
        };
        let outcome = run_with_content(
            &config,
            resumed_messages,
            adopted.committed_content.clone(),
            &Ports {
                provider: &offline,
                tools: &offline,
                store: &succ_store,
                sink: &Cut(&succ_store),
                redactor: &ExactValueRedactor::new([]),
                pause: &|_| panic!("no offline backoff"),
            },
            &CancelToken::new(),
        );
        complete_worker_job(
            &client,
            &successor.task_id,
            &adopted.claim,
            "succeeded",
            &successor.task_id,
            json!({}),
            now_ms + 10,
            &format!("complete-{}", successor.attempt_id),
        )
        .unwrap();
        frame(&json!({
            "kind": "adopted_and_settled",
            "successorAttemptId": successor.attempt_id,
            "successorTaskId": successor.task_id,
            "fencingToken": adopted.claim.fencing_token,
            "content": outcome.content,
            "terminalCommitted": outcome.terminal_committed,
            "interruptedEffects": adopted
                .interrupted_effects
                .iter()
                .map(|effect| json!({
                    "callId": effect.call_id,
                    "toolName": effect.tool_name,
                    "operationId": effect.operation_id,
                    "cause": effect.cause,
                    "arguments": effect.arguments,
                    "settlement": serde_json::from_str::<Value>(&effect.receipt()).unwrap(),
                }))
                .collect::<Vec<_>>(),
        }));
        return;
    }
    if request["phase"] == "initial_intent" {
        let intent = IntentKillPorts(Path::new(request["root"].as_str().unwrap()));
        let config = SessionConfig {
            task_id: id.task_id,
            turn_id: id.turn_id,
            attempt_id: id.attempt_id,
            owner_user_id: id.owner_user_id,
            primary_model: MODEL.into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        run(
            &config,
            vec![user_message()],
            &Ports {
                provider: &intent,
                tools: &intent,
                store: &store,
                sink: &QuietSink,
                redactor: &ExactValueRedactor::new([]),
                pause: &|_| panic!("no offline backoff"),
            },
            &CancelToken::new(),
        );
        panic!("engine returned while a mutating call was parked in its handler");
    }
    assert_eq!(request["phase"], "initial");
    let offline = OfflinePorts(Path::new(request["root"].as_str().unwrap()));
    let config = SessionConfig {
        task_id: id.task_id,
        turn_id: id.turn_id,
        attempt_id: id.attempt_id,
        owner_user_id: id.owner_user_id,
        primary_model: MODEL.into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    run(
        &config,
        vec![user_message()],
        &Ports {
            provider: &offline,
            tools: &offline,
            store: &store,
            sink: &Cut(&store),
            redactor: &ExactValueRedactor::new([]),
            pause: &|_| panic!("no offline backoff"),
        },
        &CancelToken::new(),
    );
    panic!("engine returned without reaching the fault barrier");
}

struct Process(Child, Receiver<Value>);
impl Process {
    fn launch(mut request: Value, phase: &str) -> Self {
        request["phase"] = json!(phase);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--ignored", "--nocapture"])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(raw) = line.strip_prefix(FRAME) {
                    let _ = tx.send(serde_json::from_str(raw).unwrap());
                } else {
                    eprintln!("engine child: {line}");
                }
            }
        });
        let mut process = Self(child, rx);
        writeln!(process.0.stdin.take().unwrap(), "{request}").unwrap();
        process
    }
    fn next(&self) -> Value {
        self.1
            .recv_timeout(WATCHDOG)
            .expect("engine child emitted no evidence")
    }
    fn expect_eof(&self) {
        assert_eq!(
            self.1.recv_timeout(WATCHDOG),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn read_records(path: &Path) -> Vec<Value> {
    BufReader::new(std::fs::File::open(path).unwrap())
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect()
}

#[test]
fn real_engine_sigkill_at_completed_view_then_fresh_child_refuses_dispatch() {
    let daemon = Daemon::start();
    let client = daemon.client();
    let now = test_now_ms();
    let pair = command(
        &client,
        "turn.create_pair",
        json!({
            "conversation_id": "scratch-recovery", "user_id": 7, "command_id": "scratch-pair",
            "input_projection": {"content": "synthetic input"}, "config": {"model": MODEL},
            "now": now, "conversation_defaults": {"allowCreate": true, "title": "scratch recovery", "createdAt": now, "settings": {}},
        }),
        "scratch-pair",
    );
    let id = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "scratch-recovery".into(),
        turn_id: pair["attempt"]["turnId"].as_str().unwrap().into(),
        attempt_id: pair["attempt"]["attemptId"].as_str().unwrap().into(),
        task_id: "scratch-task".into(),
    };
    command(
        &client,
        "turn.attempt.bind",
        json!({"attempt_id": id.attempt_id, "task_id": id.task_id, "user_id": 7}),
        "scratch-bind",
    );
    let store = bound_store(client, &id, 0);
    let request = json!({"root": daemon.root, "port": daemon.port, "attemptId": id.attempt_id,
                         "turnId": id.turn_id, "revision": store.read_turn().unwrap()["projectionRevision"]});
    let mut initial = Process::launch(request.clone(), "initial");
    let barrier = initial.next();
    assert_eq!(
        barrier,
        json!({"kind": "fault_ready", "archiveId": ARCHIVE, "checkpoint": expected_view(&id)})
    );
    let rows = store.read_task_events(0, 100).unwrap();
    let rows_ref = rows.as_array().unwrap();
    assert_eq!(rows_ref.last().unwrap()["event"]["reason"], "tool_calls");
    let effect_rows: Vec<_> = rows_ref
        .iter()
        .map(|r| &r["event"])
        .filter(|e| e["type"] == "tool_effect")
        .collect();
    assert_eq!(effect_rows.len(), 2);
    assert_eq!(effect_rows[0]["executionEffect"]["state"], "entered");
    assert_eq!(effect_rows[1]["executionEffect"]["state"], "returned");
    let operation = &effect_rows[0]["executionEffect"]["operationId"];
    assert!(operation.as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(*operation, effect_rows[1]["executionEffect"]["operationId"]);
    assert_eq!(effect_rows[1]["toolContent"], "marker written");
    assert_eq!(initial.0.try_wait().unwrap(), None);
    initial.0.kill().unwrap();
    assert_eq!(initial.0.wait().unwrap().signal(), Some(libc::SIGKILL));

    let head = store.read_turn().unwrap();
    assert_eq!(head["currentAttemptId"], id.attempt_id);
    let mut fresh = Process::launch(request, "inspect");
    assert_ne!(initial.0.id(), fresh.0.id());
    let refusal = fresh.next();
    assert_eq!(
        refusal,
        json!({"unsupported": NO_AUTHORITY, "archiveId": ARCHIVE,
                               "verifiedCheckpoint": barrier["checkpoint"]})
    );
    fresh.expect_eof();
    assert!(fresh.0.wait().unwrap().success());
    assert_eq!(store.read_task_events(0, 100).unwrap(), rows);
    assert_eq!(store.read_turn().unwrap(), head);
    assert_eq!(
        read_records(&daemon.root.join("dispatch.jsonl")),
        vec![json!({"model": MODEL,
        "round": 1, "messages": [message_json(&user_message())]})]
    );
    assert_eq!(
        read_records(&daemon.root.join("effect.jsonl")),
        vec![json!({"call": "scratch-call"})]
    );
    println!(
        "scratch SIGKILL={} -> fresh={}; operation={operation}; {refusal}",
        initial.0.id(),
        fresh.0.id()
    );
}

#[test]
fn real_engine_sigkill_then_fresh_successor_adopts_and_settles_without_reentering_tool() {
    let daemon = Daemon::start();
    let client = daemon.client();
    let now = test_now_ms();
    let pair = command(
        &client,
        "turn.create_pair",
        json!({
            "conversation_id": "scratch-recovery", "user_id": 7, "command_id": "adopt-pair",
            "input_projection": {"content": "synthetic input"}, "config": {"model": MODEL},
            "now": now, "conversation_defaults": {"allowCreate": true, "title": "adopt recovery", "createdAt": now, "settings": {}},
        }),
        "adopt-pair",
    );
    let id = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "scratch-recovery".into(),
        turn_id: pair["attempt"]["turnId"].as_str().unwrap().into(),
        attempt_id: pair["attempt"]["attemptId"].as_str().unwrap().into(),
        task_id: "scratch-task".into(),
    };
    command(
        &client,
        "turn.attempt.bind",
        json!({"attempt_id": id.attempt_id, "task_id": id.task_id, "user_id": 7}),
        "adopt-bind",
    );
    let store = bound_store(client.clone(), &id, 0);
    let mut request = json!({
        "root": daemon.root,
        "port": daemon.port,
        "attemptId": id.attempt_id,
        "turnId": id.turn_id,
        "revision": store.read_turn().unwrap()["projectionRevision"],
    });
    let mut initial = Process::launch(request.clone(), "initial");
    let barrier = initial.next();
    assert_eq!(barrier["kind"], "fault_ready");
    assert_eq!(initial.0.try_wait().unwrap(), None);
    let dead_pid = initial.0.id();
    initial.0.kill().unwrap();
    assert_eq!(initial.0.wait().unwrap().signal(), Some(libc::SIGKILL));

    request["deadPid"] = json!(dead_pid);
    let mut fresh = Process::launch(request, "adopt_and_continue");
    assert_ne!(dead_pid, fresh.0.id());
    let adopted = fresh.next();
    fresh.expect_eof();
    assert!(fresh.0.wait().unwrap().success());

    assert_eq!(adopted["kind"], "adopted_and_settled");
    assert_eq!(adopted["terminalCommitted"], true);
    assert_eq!(adopted["content"], "Completed after SIGKILL recovery.");
    let succ_attempt_id = adopted["successorAttemptId"].as_str().unwrap();
    assert_ne!(succ_attempt_id, id.attempt_id);
    assert!(adopted["fencingToken"].as_u64().unwrap() >= 1);

    let turn = read_turn_record(&client, 7, &id.conversation_id, &id.turn_id).unwrap();
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["currentAttemptId"], succ_attempt_id);

    let src_attempt = read_attempt(&client, 7, &id.attempt_id, true).unwrap();
    assert_eq!(src_attempt["status"], "interrupted");

    let succ_attempt = read_attempt(&client, 7, succ_attempt_id, true).unwrap();
    assert_eq!(succ_attempt["status"], "completed");
    assert_eq!(
        succ_attempt["config"]["_resumeSource"]["attemptId"],
        id.attempt_id
    );
    assert_eq!(
        succ_attempt["config"]["_resumeSource"]["taskId"],
        id.task_id
    );
    assert_eq!(
        succ_attempt["config"]["_resumeSource"]["status"],
        "interrupted"
    );

    // Mutating tool ran ONCE before SIGKILL and was NEVER re-entered by the successor.
    assert_eq!(
        read_records(&daemon.root.join("effect.jsonl")),
        vec![json!({"call": "scratch-call"})]
    );
    let mut expected_assistant = Message::text(Role::Assistant, "");
    expected_assistant.tool_calls.push(tool_call());
    assert_eq!(
        read_records(&daemon.root.join("dispatch.jsonl")),
        vec![
            json!({"model": MODEL, "round": 1, "messages": [message_json(&user_message())]}),
            json!({
                "model": MODEL,
                "round": 1,
                "messages": [
                    message_json(&user_message()),
                    message_json(&expected_assistant),
                    message_json(&Message::tool_result("scratch-call", "marker written")),
                ],
            }),
        ]
    );
}

#[test]
fn real_engine_sigkill_inside_mutating_tool_call_then_fresh_successor_carries_committed_work() {
    let daemon = Daemon::start();
    let client = daemon.client();
    let now = test_now_ms();
    let pair = command(
        &client,
        "turn.create_pair",
        json!({
            "conversation_id": "scratch-recovery", "user_id": 7, "command_id": "intent-pair",
            "input_projection": {"content": "synthetic input"}, "config": {"model": MODEL},
            "now": now, "conversation_defaults": {"allowCreate": true, "title": "intent kill", "createdAt": now, "settings": {}},
        }),
        "intent-pair",
    );
    let id = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "scratch-recovery".into(),
        turn_id: pair["attempt"]["turnId"].as_str().unwrap().into(),
        attempt_id: pair["attempt"]["attemptId"].as_str().unwrap().into(),
        task_id: "scratch-task".into(),
    };
    let bound = command(
        &client,
        "turn.attempt.bind",
        json!({"attempt_id": id.attempt_id, "task_id": id.task_id, "user_id": 7}),
        "intent-bind",
    );
    assert_eq!(bound["attemptId"], json!(id.attempt_id));
    let store = bound_store(client.clone(), &id, 0);
    let mut request = json!({
        "root": daemon.root,
        "port": daemon.port,
        "attemptId": id.attempt_id,
        "turnId": id.turn_id,
        "revision": store.read_turn().unwrap()["projectionRevision"],
    });

    // (a) Round one commits a mutating call and its checkpoint; round two enters
    // a second mutating call and parks inside its handler.
    let mut initial = Process::launch(request.clone(), "initial_intent");
    let entered = initial.next();
    assert_eq!(
        entered,
        json!({"kind": "tool_entered", "callId": "scratch-call-cut"})
    );
    assert_eq!(initial.0.try_wait().unwrap(), None);

    let checkpoint = store.read_checkpoint(ARCHIVE).unwrap();
    assert_eq!(
        checkpoint["archive"]["receipt"]["resumeWitness"]["toolRoundCount"],
        json!(1),
        "the committed round must already be checkpointed: {checkpoint}"
    );
    let rows = store.read_task_events(0, 100).unwrap();
    let cut_effects: Vec<Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["event"].clone())
        .filter(|event| {
            event["type"] == "tool_effect" && event["toolCallId"] == json!("scratch-call-cut")
        })
        .collect();
    assert_eq!(cut_effects.len(), 1, "the killed call must not be settled");
    assert_eq!(cut_effects[0]["executionEffect"]["state"], json!("entered"));
    let cut_operation = cut_effects[0]["executionEffect"]["operationId"].clone();
    assert!(cut_operation.as_str().is_some_and(|id| !id.is_empty()));

    // (b) The planned restart kills the process inside the mutating call.
    let dead_pid = initial.0.id();
    initial.0.kill().unwrap();
    assert_eq!(initial.0.wait().unwrap().signal(), Some(libc::SIGKILL));
    assert_eq!(
        store.read_turn().unwrap()["currentAttemptId"],
        json!(id.attempt_id)
    );

    // (c) A fresh successor adopts instead of failing: the cut effect settles
    // `unknown` under the restart that cut it, never as success.
    request["deadPid"] = json!(dead_pid);
    let mut fresh = Process::launch(request, "adopt_and_continue");
    let adopted = fresh.next();
    fresh.expect_eof();
    assert!(fresh.0.wait().unwrap().success());
    assert_eq!(adopted["kind"], json!("adopted_and_settled"), "{adopted}");
    assert_eq!(adopted["terminalCommitted"], true);
    assert_eq!(adopted["content"], "Completed after SIGKILL recovery.");

    let interrupted = adopted["interruptedEffects"].as_array().unwrap();
    assert_eq!(interrupted.len(), 1, "{adopted}");
    let effect = &interrupted[0];
    assert_eq!(effect["callId"], json!("scratch-call-cut"));
    assert_eq!(effect["toolName"], json!("scratch_marker"));
    assert_eq!(effect["operationId"], cut_operation);
    assert_eq!(effect["cause"], json!("server_restart"));
    assert_eq!(effect["arguments"], json!("{\"second\":true}"));
    assert_eq!(effect["settlement"]["code"], json!("tool_effect_unknown"));
    assert_eq!(effect["settlement"]["status"], json!("error"));
    assert_eq!(effect["settlement"]["retryable"], json!(false));
    let reported = effect["settlement"]["message"].as_str().unwrap();
    assert!(reported.contains("server restart"), "{reported}");
    assert!(reported.contains("scratch_marker"), "{reported}");
    assert!(reported.contains("unknown"), "{reported}");

    // (c2) The unknown is DURABLE, not merely reported: the successor task log
    // carries one `tool_effect` row for the killed call at `state: unknown`
    // under the restart that cut it, and folding that log back proves a later
    // restart reads a settled unknown instead of a traceless call.
    let succ_task_id = adopted["successorTaskId"].as_str().unwrap();
    let succ_rows = read_all_task_events(&client, succ_task_id).unwrap();
    let succ_events: Vec<Value> = succ_rows.iter().map(|row| row["event"].clone()).collect();
    let cut_rows: Vec<&Value> = succ_events
        .iter()
        .filter(|event| {
            event["type"] == json!("tool_effect")
                && event["toolCallId"] == json!("scratch-call-cut")
        })
        .collect();
    assert_eq!(
        cut_rows.len(),
        1,
        "the interrupted effect must be recorded durably exactly once: {succ_rows:?}"
    );
    let durable = cut_rows[0];
    assert_eq!(durable["executionEffect"]["state"], json!("unknown"));
    assert_eq!(durable["executionEffect"]["recovery"], json!("reconcile"));
    assert_eq!(durable["executionEffect"]["operationId"], cut_operation);
    assert_eq!(durable["toolName"], json!("scratch_marker"));
    assert_eq!(durable["toolArgs"], json!("{\"second\":true}"));
    assert_eq!(durable["isError"], json!(true));
    assert_eq!(
        durable["roundNum"],
        json!(2),
        "the settlement names the source round the restart cut"
    );
    let receipt_text = durable["toolContent"].as_str().unwrap();
    let durable_receipt: Value = serde_json::from_str(receipt_text).unwrap();
    assert_eq!(durable_receipt["code"], json!("tool_effect_unknown"));
    assert_eq!(
        durable_receipt["nextAction"],
        json!("verify_effect_before_retry")
    );
    assert_eq!(durable_receipt["cause"], json!("server_restart"));
    assert_eq!(durable_receipt["retryable"], json!(false));
    assert_eq!(
        durable_receipt["operationId"], cut_operation,
        "the durable receipt keeps the killed effect's identity"
    );
    let folded = summarize_source_task_log(&succ_rows).unwrap();
    assert!(
        folded.unsettled_entered_effects.is_empty(),
        "the successor log must not leave the cut effect unsettled: {:?}",
        folded.unsettled_entered_effects
    );
    // The committed round's settlement lives in the source task log; the
    // successor log owns the cut call, and it now settles `unknown` there
    // instead of leaving the killed effect traceless.
    assert_eq!(
        folded.settled_tools.len(),
        1,
        "exactly the interrupted effect is settled in the successor log: {:?}",
        folded.settled_tools
    );
    let folded_cut = &folded.settled_tools[0];
    assert_eq!(folded_cut.call_id, "scratch-call-cut");
    assert_eq!(folded_cut.effect_state, "unknown");
    assert!(folded_cut.is_error);
    assert!(folded_cut.result.contains("verify_effect_before_retry"));

    // (d) Committed work continues and the cut call is never re-entered.
    let succ_attempt_id = adopted["successorAttemptId"].as_str().unwrap();
    assert_ne!(succ_attempt_id, id.attempt_id);
    assert_eq!(
        read_attempt(&client, 7, &id.attempt_id, true).unwrap()["status"],
        json!("interrupted")
    );
    assert_eq!(
        read_attempt(&client, 7, succ_attempt_id, true).unwrap()["status"],
        json!("completed")
    );
    let turn = read_turn_record(&client, 7, &id.conversation_id, &id.turn_id).unwrap();
    assert_eq!(turn["status"], json!("completed"));
    assert_eq!(turn["currentAttemptId"], json!(succ_attempt_id));

    assert_eq!(
        read_records(&daemon.root.join("effect.jsonl")),
        vec![
            json!({"call": "scratch-call"}),
            json!({"call": "scratch-call-cut"}),
        ],
        "the cut call must run once and never be replayed by the successor"
    );
    let mut expected_assistant = Message::text(Role::Assistant, "");
    expected_assistant.tool_calls.push(tool_call());
    // The resumed transcript carries the killed call's announcement and its
    // non-retryable receipt, so the next model round sees the question.
    let mut expected_cut_assistant = Message::text(Role::Assistant, "");
    expected_cut_assistant.tool_calls.push(ToolCall {
        id: "scratch-call-cut".into(),
        name: "scratch_marker".into(),
        arguments: "{\"second\":true}".into(),
    });
    assert_eq!(
        read_records(&daemon.root.join("dispatch.jsonl")),
        vec![
            json!({"model": MODEL, "round": 1, "messages": [message_json(&user_message())]}),
            json!({
                "model": MODEL, "round": 2,
                "messages": [
                    message_json(&user_message()),
                    message_json(&expected_assistant),
                    message_json(&Message::tool_result("scratch-call", "marker written")),
                ],
            }),
            json!({
                "model": MODEL, "round": 1,
                "messages": [
                    message_json(&user_message()),
                    message_json(&expected_assistant),
                    message_json(&Message::tool_result("scratch-call", "marker written")),
                    message_json(&expected_cut_assistant),
                    message_json(&Message::tool_result("scratch-call-cut", receipt_text)),
                ],
            }),
        ]
    );
}

#[test]
fn real_tofudb_fail_closed_recovery_refuses_tampered_unaccepted_and_stale_fence() {
    let daemon = Daemon::start();
    let client = daemon.client();
    let now = test_now_ms();
    let pair = command(
        &client,
        "turn.create_pair",
        json!({
            "conversation_id": "scratch-recovery", "user_id": 7, "command_id": "neg-pair",
            "input_projection": {"content": "synthetic input"}, "config": {"model": MODEL},
            "now": now, "conversation_defaults": {"allowCreate": true, "title": "negative recovery", "createdAt": now, "settings": {}},
        }),
        "neg-pair",
    );
    let id = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "scratch-recovery".into(),
        turn_id: pair["attempt"]["turnId"].as_str().unwrap().into(),
        attempt_id: pair["attempt"]["attemptId"].as_str().unwrap().into(),
        task_id: "scratch-task".into(),
    };
    command(
        &client,
        "turn.attempt.bind",
        json!({"attempt_id": id.attempt_id, "task_id": id.task_id, "user_id": 7}),
        "neg-bind",
    );
    let store = bound_store(client.clone(), &id, 0);
    let request = json!({
        "root": daemon.root,
        "port": daemon.port,
        "attemptId": id.attempt_id,
        "turnId": id.turn_id,
        "revision": store.read_turn().unwrap()["projectionRevision"],
    });
    let mut initial = Process::launch(request, "initial");
    let _ = initial.next();
    let dead_pid = initial.0.id();

    // 1. Live PID refuses retirement (SourceProcessNotDead) while initial is still alive.
    let err = retire_dead_source_attempt(
        &client,
        &RetireSourceRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            source_attempt_id: id.attempt_id.clone(),
            proof: DeadProcessProof::ExitedPid(dead_pid),
            cause: "server_restart".into(),
            now_ms: now,
            command_id: "retire-live-refused".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::SourceProcessNotDead);

    // 2. Claiming AlreadyRetired while still running fails closed.
    let err = retire_dead_source_attempt(
        &client,
        &RetireSourceRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            source_attempt_id: id.attempt_id.clone(),
            proof: DeadProcessProof::AlreadyRetired,
            cause: "server_restart".into(),
            now_ms: now,
            command_id: "retire-active-refused".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::SourceAttemptStillActive);

    // Now SIGKILL the initial child.
    initial.0.kill().unwrap();
    assert_eq!(initial.0.wait().unwrap().signal(), Some(libc::SIGKILL));

    // 3. Unaccepted direct adoption on original attempt fails closed (no durable worker fence).
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: id.attempt_id.clone(),
            successor_task_id: id.task_id.clone(),
            claim: WorkerClaim {
                worker_id: "forged".into(),
                fencing_token: 1,
            },
            archive_id: ARCHIVE.into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::PublicationFenceMissing);

    // Retire dead source & open a genuinely accepted worker-fenced successor.
    let retired = retire_dead_source_attempt(
        &client,
        &RetireSourceRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            source_attempt_id: id.attempt_id.clone(),
            proof: DeadProcessProof::ExitedPid(dead_pid),
            cause: "server_restart".into(),
            now_ms: now,
            command_id: "retire-dead-ok".into(),
        },
    )
    .unwrap();
    let successor = open_accepted_successor(
        &client,
        &OpenSuccessorRequest {
            owner_user_id: 7,
            source: retired,
            operation: "continue".into(),
            config: json!({"model": MODEL}),
            worker_id: "legit-worker".into(),
            now_ms: now,
            lease_ms: 60_000,
            command_id: "open-succ-ok".into(),
            worker_process: None,
        },
    )
    .unwrap();

    // 4. Stale fencing token fails closed (PublicationFenceMismatch).
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: WorkerClaim {
                worker_id: successor.claim.worker_id.clone(),
                fencing_token: successor.claim.fencing_token + 99,
            },
            archive_id: ARCHIVE.into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::PublicationFenceMismatch);

    // 5. Foreign worker_id fails closed (PublicationFenceMismatch).
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: WorkerClaim {
                worker_id: "impostor-worker".into(),
                fencing_token: successor.claim.fencing_token,
            },
            archive_id: ARCHIVE.into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::PublicationFenceMismatch);

    // 6. Missing archive fails closed (CheckpointNotFound).
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: successor.claim.clone(),
            archive_id: "nonexistent-archive".into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointNotFound);

    // 7. Pending (incomplete) archive in TofuDB fails closed (CheckpointNotCompleted).
    command(
        &client,
        "compaction_archive.create",
        json!({
            "archive_id": "pending-only-archive",
            "conversation_id": id.conversation_id,
            "archive_scope": "",
            "user_id": 7,
            "messages": [],
            "summary": "",
            "trigger": "checkpoint",
            "task_id": id.task_id,
            "created_at_ms": 150,
            "receipt": {"status": "pending", "implementation": "suspended_working_context", "trigger": "checkpoint"},
        }),
        "create-pending-arch",
    );
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: successor.claim.clone(),
            archive_id: "pending-only-archive".into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointNotCompleted);

    // 8. Tampered archive in TofuDB (altered tool output) fails closed (CheckpointToolPrefixMismatch).
    let mut tampered_tool = expected_view(&id);
    tampered_tool["postMessages"][2]["content"] = json!("FORGED TOOL RESULT");
    let mut tampered_receipt = tampered_tool.as_object().unwrap().clone();
    let tampered_post = tampered_receipt.remove("postMessages").unwrap();
    command(
        &client,
        "compaction_archive.create",
        json!({
            "archive_id": "tampered-tool-archive",
            "conversation_id": id.conversation_id,
            "archive_scope": "",
            "user_id": 7,
            "messages": [],
            "summary": "",
            "trigger": "checkpoint",
            "task_id": id.task_id,
            "created_at_ms": 160,
            "receipt": {"status": "pending", "implementation": "suspended_working_context", "trigger": "checkpoint"},
        }),
        "create-tampered-tool",
    );
    command(
        &client,
        "compaction_archive.update_summary",
        json!({
            "archive_id": "tampered-tool-archive",
            "archive_scope": "",
            "user_id": 7,
            "summary": "",
            "tokens_after": 0,
            "msgs_after": 3,
            "receipt": tampered_receipt,
            "post_messages": tampered_post,
        }),
        "update-tampered-tool",
    );
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: successor.claim.clone(),
            archive_id: "tampered-tool-archive".into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // 9. Tampered executionDigest in TofuDB fails closed (CheckpointPresentationMismatch).
    let mut tampered_pres = expected_view(&id);
    tampered_pres["resumeWitness"]["executionDigest"] =
        json!(resume_execution_digest("forged presentation", ""));
    let mut pres_receipt = tampered_pres.as_object().unwrap().clone();
    let pres_post = pres_receipt.remove("postMessages").unwrap();
    command(
        &client,
        "compaction_archive.create",
        json!({
            "archive_id": "tampered-pres-archive",
            "conversation_id": id.conversation_id,
            "archive_scope": "",
            "user_id": 7,
            "messages": [],
            "summary": "",
            "trigger": "checkpoint",
            "task_id": id.task_id,
            "created_at_ms": 170,
            "receipt": {"status": "pending", "implementation": "suspended_working_context", "trigger": "checkpoint"},
        }),
        "create-tampered-pres",
    );
    command(
        &client,
        "compaction_archive.update_summary",
        json!({
            "archive_id": "tampered-pres-archive",
            "archive_scope": "",
            "user_id": 7,
            "summary": "",
            "tokens_after": 0,
            "msgs_after": 3,
            "receipt": pres_receipt,
            "post_messages": pres_post,
        }),
        "update-tampered-pres",
    );
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: successor.claim.clone(),
            archive_id: "tampered-pres-archive".into(),
            expectations: CheckpointPolicyExpectations::default(),
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );

    // 10. Authenticated policyDigest mismatch fails closed (CheckpointPolicyMismatch).
    let err = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: id.conversation_id.clone(),
            turn_id: id.turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: successor.claim.clone(),
            archive_id: ARCHIVE.into(),
            expectations: CheckpointPolicyExpectations {
                policy_digest: Some("expected-policy-digest".into()),
                ..Default::default()
            },
            now_ms: now,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointPolicyMismatch);

    // None of the refusals re-entered the tool or settled the Turn.
    assert_eq!(
        read_records(&daemon.root.join("effect.jsonl")),
        vec![json!({"call": "scratch-call"})]
    );
    let turn = read_turn_record(&client, 7, &id.conversation_id, &id.turn_id).unwrap();
    assert_eq!(turn["status"], "running");
}

#[test]
fn tofu_engine_process_recovery_cli_matches_engine_session_golden_across_real_sigkill() {
    use base64::Engine as _;

    let daemon = Daemon::start();
    let config_path = daemon.root.join("storage_config.json");
    std::fs::write(
        &config_path,
        serde_json::to_vec(&json!({
            "format": "tofu.storage-connection/v2",
            "host": "127.0.0.1",
            "port": daemon.port,
            "token": "0123456789abcdef0123456789abcdef",
            "ownerId": 7,
            "tenantId": 1,
            "serviceId": "test-tofudb-authority",
        }))
        .unwrap(),
    )
    .unwrap();

    let golden: Value =
        serde_json::from_str(include_str!("../fixtures/engine_session_golden.json")).unwrap();
    let cases_text = include_str!("../../../../tests/rust_parity_engine/cases.jsonl");
    let restart_cases: Vec<Value> = cases_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|c| c["input"]["restartAfterRequest"].is_u64())
        .collect();
    assert_eq!(restart_cases.len(), 2);

    let bin = env!("CARGO_BIN_EXE_tofu-engine");
    for case in restart_cases {
        let name = case["name"].as_str().unwrap();
        let data_root = daemon.root.join(format!("cli-{name}"));
        std::fs::create_dir_all(&data_root).unwrap();

        // Phase 1: initial child up to fault_ready barrier, then real SIGKILL.
        let mut initial = Command::new(bin)
            .args([
                "process-recovery",
                "--storage-config",
                config_path.to_str().unwrap(),
                "--data-root",
                data_root.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let initial_pid = initial.id();
        let initial_req = json!({
            "id": name,
            "boundary": "engine_session",
            "input": case["input"],
            "process": {"phase": "initial"},
        });
        writeln!(initial.stdin.take().unwrap(), "{initial_req}").unwrap();
        let mut stdout_reader = BufReader::new(initial.stdout.take().unwrap());
        let mut barrier_line = String::new();
        stdout_reader.read_line(&mut barrier_line).unwrap();
        let barrier: Value = serde_json::from_str(barrier_line.trim()).unwrap();
        assert_eq!(barrier["kind"], "fault_ready", "{name}: {barrier}");
        assert_eq!(barrier["requestId"], name);
        assert_eq!(barrier["storageAuthority"], "test-tofudb-authority");
        assert!(barrier["checkpoint"]["archiveId"].is_string());
        assert_eq!(
            initial.try_wait().unwrap(),
            None,
            "must block alive at barrier"
        );

        initial.kill().unwrap();
        assert_eq!(initial.wait().unwrap().signal(), Some(libc::SIGKILL));

        // No successor has run yet. The cut reply must already be durable.
        let handoff: Value =
            serde_json::from_slice(&std::fs::read(data_root.join("handoff.json")).unwrap())
                .unwrap();
        let turn = read_turn_record(
            &daemon.client(),
            7,
            handoff["conversationId"].as_str().unwrap(),
            handoff["turnId"].as_str().unwrap(),
        )
        .unwrap();
        let cut = case["input"]["restartAfterRequest"].as_u64().unwrap() as usize - 1;
        assert_eq!(
            turn["projection"]["content"], case["input"]["requests"][cut]["text"],
            "{name}: the crash barrier preceded the last committed text"
        );

        // Phase 2: fresh resume child recovers via TofuDB and emits canonical parts.
        let mut resume = Command::new(bin)
            .args([
                "process-recovery",
                "--storage-config",
                config_path.to_str().unwrap(),
                "--data-root",
                data_root.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let resume_pid = resume.id();
        assert_ne!(initial_pid, resume_pid);
        let resume_req = json!({
            "id": name,
            "boundary": "engine_session",
            "input": case["input"],
            "process": {"phase": "resume"},
        });
        writeln!(resume.stdin.take().unwrap(), "{resume_req}").unwrap();
        let output = resume.wait_with_output().unwrap();
        assert!(output.status.success(), "{name} resume failed");
        let stdout_str = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<&str> = stdout_str
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        assert_eq!(lines.len(), 1, "{name}: expected single answer line");
        let answer: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(answer["id"], name);
        assert_eq!(
            answer["recovery"],
            json!({
                "storageAuthority": barrier["storageAuthority"],
                "checkpoint": barrier["checkpoint"],
            })
        );
        let expected_parts = golden["cases"][name].as_object().unwrap();
        let actual_parts: std::collections::BTreeMap<String, String> = answer["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(p["b64"].as_str().unwrap())
                    .unwrap();
                (
                    p["name"].as_str().unwrap().to_owned(),
                    String::from_utf8(raw).unwrap(),
                )
            })
            .collect();
        for (part_name, expected_val) in expected_parts {
            assert_eq!(
                actual_parts.get(part_name).map(String::as_str),
                expected_val.as_str(),
                "part {part_name:?} mismatch for {name}"
            );
        }
    }
}
