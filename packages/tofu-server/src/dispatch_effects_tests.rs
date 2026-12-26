use super::*;
use crate::execution_host::{NullEventSink, SessionLauncher, SessionReport, TaskControl};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tofu_project::write_lease_arbiter::WriteIsolationMode;

struct CountingBlockingLauncher {
    launches: AtomicUsize,
}

impl SessionLauncher for CountingBlockingLauncher {
    fn launch(
        &self,
        task: &StartRequest,
        _control: Arc<TaskControl>,
        cancel: crate::execution_host::CancelToken,
        _sink: Arc<dyn crate::execution_host::EventSink>,
    ) -> Result<SessionReport, crate::execution_host::HostError> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        while !cancel.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        Ok(SessionReport {
            task_id: task.identity.task_id.clone(),
            attempt_id: task.identity.attempt_id.clone(),
            terminal: "aborted",
            terminal_committed: true,
            finish_reason: Some("aborted".to_owned()),
            content: String::new(),
            error_kind: None,
            error_detail: None,
            requests: 0,
            tools: Vec::new(),
            published_events: 0,
        })
    }
}

#[derive(Default)]
struct RecordingConversations {
    ensured: AtomicUsize,
    branch: Option<String>,
}

impl WorkerConversationPort for RecordingConversations {
    fn worker_lane_branch(&self, _: i64, _: &str) -> Option<String> {
        self.branch.clone()
    }

    fn ensure_worker_conversation(
        &self,
        _owner_user_id: i64,
        _project_path: &str,
        _conversation_id: &str,
        _command: &SpawnWorkerCommand,
    ) -> Result<(), String> {
        self.ensured.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn command(key: &str, model: Option<&str>) -> SpawnWorkerCommand {
    SpawnWorkerCommand {
        spawn_idempotency_key: format!("spw:{key}"),
        node_id: "w1/api".into(),
        dag_revision: 7,
        wave_index: 1,
        isolation: WriteIsolationMode::ReadOnly,
        frozen_task_prompt: "Implement the endpoint".into(),
        read_scopes: vec!["src".into()],
        write_scopes: vec![],
        acceptance_checks: vec!["cargo test".into()],
        model: model.map(str::to_owned),
    }
}

#[test]
fn identity_is_deterministic_and_path_safe() {
    let key = "0123456789abcdef0123456789abcdef";
    let (task, conversation, turn, attempt) =
        NativeDispatchEffects::identity_parts(7, &command(key, Some("m"))).unwrap();
    assert_eq!(task, format!("dag-7-{key}"));
    assert_eq!(conversation, task);
    assert_ne!(
        task,
        NativeDispatchEffects::identity_parts(8, &command(key, Some("m")))
            .unwrap()
            .0
    );
    assert_eq!(turn, "dag-r7-w1-api");
    assert_eq!(attempt, key);
    assert_eq!(
        (task, conversation, turn, attempt),
        NativeDispatchEffects::identity_parts(7, &command(key, Some("m"))).unwrap()
    );
    assert!(NativeDispatchEffects::identity_parts(7, &command("../x", Some("m"))).is_err());
}

#[test]
fn spawn_is_idempotent_and_abort_resolves_the_same_conversation() {
    let launcher = Arc::new(CountingBlockingLauncher {
        launches: AtomicUsize::new(0),
    });
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        launcher.clone(),
        Arc::new(NullEventSink),
    ));
    let conversations = Arc::new(RecordingConversations::default());
    let port = NativeDispatchEffects::new(
        Arc::clone(&host),
        Some(Arc::clone(&conversations) as Arc<dyn WorkerConversationPort>),
    );
    let key = "0123456789abcdef0123456789abcdef";
    let command = command(key, Some("worker-model"));

    port.spawn_worker(7, "/workspace/p1", &command)
        .expect("first spawn starts the session");
    port.spawn_worker(7, "/workspace/p1", &command)
        .expect("a replayed spawn is the host's duplicate");
    for _ in 0..100 {
        if launcher.launches.load(Ordering::SeqCst) > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(launcher.launches.load(Ordering::SeqCst), 1);
    assert_eq!(conversations.ensured.load(Ordering::SeqCst), 2);

    port.abort_worker(
        7,
        "/workspace/p1",
        &AbortWorkerCommand {
            node_id: "w1/api".into(),
            worker_conv_id: format!("dag-7-{key}"),
            reason: "parked for redline".into(),
        },
    )
    .expect("the worker is addressed by its conversation");
    let report = crate::execution_host::wait_for_terminal(
        host.as_ref(),
        7,
        &format!("dag-7-{key}"),
        std::time::Duration::from_secs(2),
    )
    .expect("abort_worker must actually stop the running worker")
    .expect("worker report must be present");
    assert_eq!(report.terminal, "aborted");
}

#[test]
fn a_node_without_a_model_or_conversation_owner_fails_typed() {
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CountingBlockingLauncher {
            launches: AtomicUsize::new(0),
        }),
        Arc::new(NullEventSink),
    ));
    let key = "0123456789abcdef0123456789abcdef";
    let without_model = NativeDispatchEffects::new(
        Arc::clone(&host),
        Some(Arc::new(RecordingConversations::default())),
    );
    let error = without_model
        .spawn_worker(7, "/workspace/p1", &command(key, None))
        .unwrap_err();
    assert!(error.contains("dag_worker_model_missing"), "{error}");

    let with_model_but_no_storage = NativeDispatchEffects::new(Arc::clone(&host), None);
    let error = with_model_but_no_storage
        .spawn_worker(7, "/workspace/p1", &command(key, Some("worker-model")))
        .unwrap_err();
    assert!(error.contains("dag_worker_storage_unavailable"), "{error}");
}

fn init_temp_git_repo(name: &str) -> tempfile::TempDir {
    use std::io::Write;
    let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
    std::fs::write(dir.path().join("shared.txt"), "base line\n").unwrap();
    let options = tofu_project::git_lanes_engine::ManagedFolderOptions {
        apply: true,
        ..Default::default()
    };
    tofu_project::git_lanes_engine::prepare_managed_folder(dir.path(), &options, || Ok(()))
        .expect("prepare managed git repo");
    let mut cfg = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join(".git/config"))
        .expect("open git config");
    writeln!(
        cfg,
        "\n[user]\n\tname = ToFu Test\n\temail = test@tofu.local"
    )
    .expect("write git user config");
    dir
}

#[test]
fn workspace_honors_shared_checkout_disjoint_vs_isolated_worktree() {
    let repo = init_temp_git_repo("tofu-dag-iso-repo-");
    let worktrees = tempfile::tempdir().unwrap();
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CountingBlockingLauncher {
            launches: AtomicUsize::new(0),
        }),
        Arc::new(NullEventSink),
    ));
    let port =
        NativeDispatchEffects::new(host, None).with_worktree_root(worktrees.path().to_path_buf());
    let project = repo.path().to_str().unwrap();

    let mut shared_cmd = command("0123456789abcdef0123456789abcdef", Some("m"));
    shared_cmd.write_scopes = vec!["shared.txt".into()];
    shared_cmd.isolation = WriteIsolationMode::SharedCheckoutDisjoint;
    let (ws_shared, branch_shared) = port
        .workspace(7, project, "attempt-shared", &shared_cmd)
        .unwrap();
    assert_eq!(ws_shared, project);
    assert!(branch_shared.is_none());

    let mut iso_cmd = command("fedcba9876543210fedcba9876543210", Some("m"));
    iso_cmd.write_scopes = vec!["shared.txt".into()];
    iso_cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
        lane_branch: "dag/7/custom-lane".into(),
    };
    let (ws_iso, branch_iso) = port.workspace(7, project, "attempt-iso", &iso_cmd).unwrap();
    assert_ne!(ws_iso, project);
    assert!(std::path::Path::new(&ws_iso).is_dir());
    assert_eq!(branch_iso.as_deref(), Some("dag/7/custom-lane"));
    assert_eq!(port.branch_locks.active_entry_count(), 0);
    let (replay, replay_branch, replay_head) = port
        .workspace_with_head(7, project, "attempt-iso", &iso_cmd)
        .unwrap();
    assert_eq!(replay, ws_iso);
    assert_eq!(replay_branch, branch_iso);
    // A replay must not leave a second reservation.
    assert_eq!(
        std::fs::read_dir(worktrees.path().join("7"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(port.branch_locks.active_entry_count(), 0);
    assert_eq!(
        replay_head.unwrap(),
        tofu_project::git_lanes_engine::lanes_head_commit(repo.path()).unwrap()
    );

    // An attached HEAD can claim a name before a first commit exists.
    // It is not a completed registration the DAG may resume.
    let unborn = "dag/7/unborn";
    assert!(std::process::Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .current_dir(&ws_iso)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "symbolic-ref",
            "HEAD",
            &format!("refs/heads/{unborn}")
        ])
        .status()
        .unwrap()
        .success());
    iso_cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
        lane_branch: unborn.into(),
    };
    assert!(port
        .workspace_with_head(7, project, "attempt-new", &iso_cmd)
        .is_err());
    assert!(!git_branch_exists(repo.path(), unborn));
    assert_eq!(port.branch_locks.active_entry_count(), 0);
}

#[test]
fn verified_dag_cleanup_reclaims_only_the_clean_checkpoint() {
    check_dag_cleanup(false);
}

#[test]
fn verified_dag_cleanup_retires_the_published_node_branch() {
    check_dag_cleanup(true);
}

fn check_dag_cleanup(publish: bool) {
    let repo = init_temp_git_repo("dag-settled-");
    let worktrees = tempfile::tempdir().unwrap();
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CountingBlockingLauncher {
            launches: AtomicUsize::new(0),
        }),
        Arc::new(NullEventSink),
    ));
    let project = repo.path().to_str().unwrap();
    let key = "abcde0123456789abcdef01234567890";
    let mut cmd = command(key, Some("m"));
    let branch = if publish {
        tofu_project::write_lease_arbiter::dag_lane_branch(cmd.dag_revision, &cmd.node_id)
    } else {
        format!("dag/7/{key}")
    };
    let conversations = RecordingConversations {
        branch: publish.then(|| branch.clone()),
        ..Default::default()
    };
    let port = NativeDispatchEffects::new(host, Some(Arc::new(conversations)))
        .with_worktree_root(worktrees.path().to_path_buf());
    cmd.write_scopes = vec!["shared.txt".into()];
    cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
        lane_branch: branch.clone(),
    };
    let (ws, _, head) = port.workspace_with_head(7, project, key, &cmd).unwrap();
    let ws = PathBuf::from(ws);
    let head = if publish {
        std::fs::write(ws.join("shared.txt"), "published\n").unwrap();
        Some(
            tofu_project::git_lanes_engine::lanes_scoped_checkpoint(
                ws.to_str().unwrap(),
                head.as_deref().unwrap(),
                &["shared.txt"],
            )
            .unwrap(),
        )
    } else {
        port.abort_worker(
            7,
            project,
            &AbortWorkerCommand {
                node_id: cmd.node_id.clone(),
                worker_conv_id: format!("dag-7-{key}"),
                reason: "cancel requested".into(),
            },
        )
        .unwrap();
        assert!(ws.is_dir(), "abort alone cannot authorize removal");
        head
    };
    let verify = || {
        port.verify_node(
            7,
            project,
            &VerifyNodeCommand {
                dag_revision: 7,
                node_id: cmd.node_id.clone(),
                worker_conv_id: format!("dag-7-{key}"),
                checkpoint_sha: head.clone(),
                write_scopes: cmd.write_scopes.clone(),
                acceptance_checks: vec![],
            },
        )
        .unwrap()
        .unwrap()
    };
    if !publish {
        std::fs::write(ws.join("keep"), "untracked").unwrap();
        let _ = verify();
        assert_eq!(std::fs::read(ws.join("keep")).unwrap(), b"untracked");
        std::fs::remove_file(ws.join("keep")).unwrap();
    }
    assert!(verify().passed);
    if publish {
        assert_eq!(
            std::fs::read(repo.path().join("shared.txt")).unwrap(),
            b"published\n"
        );
    }
    assert!(!ws.exists(), "verified clean DAG checkout leaked");
    assert!(!git_branch_exists(repo.path(), &branch));
    assert!(verify().passed, "replay after cleanup must be idempotent");
}

#[test]
fn verify_node_refusal_preserves_worktree_and_returns_failed() {
    let repo = init_temp_git_repo("tofu-dag-refuse-repo-");
    let worktrees = tempfile::tempdir().unwrap();
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CountingBlockingLauncher {
            launches: AtomicUsize::new(0),
        }),
        Arc::new(NullEventSink),
    ));
    let port =
        NativeDispatchEffects::new(host, None).with_worktree_root(worktrees.path().to_path_buf());
    let project = repo.path().to_str().unwrap();
    let key = "abcdef0123456789abcdef0123456789";

    let mut iso_cmd = command(key, Some("m"));
    iso_cmd.write_scopes = vec!["shared.txt".into()];
    iso_cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
        lane_branch: format!("dag/7/{key}"),
    };
    let (ws_iso, _) = port.workspace(7, project, key, &iso_cmd).unwrap();
    let base_sha =
        tofu_project::git_lanes_engine::lanes_head_commit(std::path::Path::new(&ws_iso)).unwrap();

    // Create conflicting edits on BOTH the worker branch and main HEAD.
    std::fs::write(
        std::path::Path::new(&ws_iso).join("shared.txt"),
        "worker change\n",
    )
    .unwrap();
    let ckpt_sha = tofu_project::git_lanes_engine::lanes_scoped_checkpoint(
        &ws_iso,
        &base_sha,
        &["shared.txt"],
    )
    .unwrap();
    std::fs::write(repo.path().join("shared.txt"), "main conflicting change\n").unwrap();
    let _main_sha = tofu_project::git_lanes_engine::lanes_scoped_checkpoint(
        project,
        &base_sha,
        &["shared.txt"],
    )
    .unwrap();

    let outcome = port
        .verify_node(
            7,
            project,
            &VerifyNodeCommand {
                dag_revision: 1,
                node_id: "n1".into(),
                worker_conv_id: format!("dag-7-{key}"),
                checkpoint_sha: Some(ckpt_sha),
                write_scopes: vec!["shared.txt".into()],
                acceptance_checks: vec![],
            },
        )
        .unwrap()
        .expect("verification outcome");
    assert!(!outcome.passed, "conflicting land must refuse: {outcome:?}");
    assert!(outcome.landed_sha.is_none());
    // Refused worktree MUST remain intact on disk for inspection/resolution.
    assert!(
        std::path::Path::new(&ws_iso).is_dir(),
        "refused landing must not delete worktree {ws_iso}"
    );
}

#[test]
fn split_process_spawn_and_busy_wake_route_through_resident_control() {
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistry, CommandControlServer, ControlHandler, ControlRequest,
    };

    struct RecordingHandler {
        wakes: AtomicUsize,
        steers: Mutex<Vec<(String, String)>>,
    }

    impl ControlHandler for RecordingHandler {
        fn handle(&self, request: &ControlRequest, _closing: bool) -> Result<Value, String> {
            match request.method.as_str() {
                "wake" => {
                    self.wakes.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"woken": true}))
                }
                "steer" => {
                    let text = request.params["text"].as_str().unwrap_or("").to_owned();
                    self.steers
                        .lock()
                        .unwrap()
                        .push((request.task_id.clone(), text));
                    Ok(json!({"accepted": true}))
                }
                "health" => Ok(json!({"state": "ready"})),
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    struct SplitConversations {
        dispatched: AtomicUsize,
        steered: AtomicUsize,
        busy_wake: bool,
    }

    impl WorkerConversationPort for SplitConversations {
        fn ensure_worker_conversation(
            &self,
            _owner: i64,
            _project: &str,
            _conv: &str,
            _cmd: &SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn coordinator_model(&self, _owner: i64, _conv: &str) -> Result<String, String> {
            Ok("coord-model".into())
        }

        fn dispatch_worker_turn(
            &self,
            turn: DispatchTurn<'_>,
        ) -> Result<PreparedDispatchTurn, String> {
            if self.busy_wake && turn.conversation == "coord-busy" {
                return Err("materialize dispatch Turn: turn_in_progress: busy".into());
            }
            self.dispatched.fetch_add(1, Ordering::SeqCst);
            Ok(PreparedDispatchTurn {
                turn_id: "t-split".into(),
                attempt_id: "a-split".into(),
                base_revision: 1,
                terminal: false,
            })
        }

        fn steer_or_enqueue_busy_conversation(
            &self,
            _owner: i64,
            _conv: &str,
            _key: &str,
            _brief: &str,
            _cfg: &Value,
        ) -> Result<BusyWakeOutcome, String> {
            self.steered.fetch_add(1, Ordering::SeqCst);
            Ok(BusyWakeOutcome::Steered(
                "conversation-attempt:att-busy".into(),
            ))
        }
    }

    let registry = ActiveTurnRegistry::new();
    let handler = Arc::new(RecordingHandler {
        wakes: AtomicUsize::new(0),
        steers: Mutex::default(),
    });
    let server = CommandControlServer::start_with_token(
        "svc-split-test",
        "tok-split-test",
        handler.clone(),
        Some(registry),
    )
    .unwrap();
    let ep = server.endpoint().clone();
    let tmp = tempfile::tempdir().unwrap();
    let state_path = tmp.path().join("execution-service.json");
    let mut state = json!({
        "format": "tofu.execution-service/v1",
        "serviceId": ep.service_id,
        "state": "ready",
        "commandControl": ep.to_json(),
        "pid": std::process::id(),
    });
    #[cfg(target_os = "linux")]
    {
        if let Some(started) =
            tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
        {
            state["processStartTime"] = json!(started);
        }
    }
    std::fs::write(&state_path, state.to_string()).unwrap();

    let launcher = Arc::new(CountingBlockingLauncher {
        launches: AtomicUsize::new(0),
    });
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        launcher.clone(),
        Arc::new(NullEventSink),
    ));
    let convs = Arc::new(SplitConversations {
        dispatched: AtomicUsize::new(0),
        steered: AtomicUsize::new(0),
        busy_wake: true,
    });
    let port = NativeDispatchEffects::new(host, Some(convs.clone()))
        .with_resident_control(Some(state_path));

    // 1. spawn_worker routes via dispatch_worker_turn + resident "wake", NOT local host!
    let key = "11223344556677881122334455667788";
    port.spawn_worker(7, "/workspace/p1", &command(key, Some("m")))
        .unwrap();
    assert_eq!(convs.dispatched.load(Ordering::SeqCst), 1);
    assert_eq!(handler.wakes.load(Ordering::SeqCst), 1);
    assert_eq!(launcher.launches.load(Ordering::SeqCst), 0);

    // 2. busy wake_coordinator falls back cleanly to steer + resident "steer" RPC!
    port.wake_coordinator(7, "/workspace/p1", "coord-busy", "wake-k1", "Check DAG")
        .unwrap();
    assert_eq!(convs.steered.load(Ordering::SeqCst), 1);
    let steers = handler.steers.lock().unwrap();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].0, "conversation-attempt:att-busy");
    assert_eq!(steers[0].1, "Check DAG");

    server.close();
}

#[test]
fn storage_worker_conversation_reads_use_derive_messages_false() {
    let auth = crate::test_support::TestAuthority::start(7);
    auth.set_fault(|op, payload| {
        if op == "conversation.get"
            && (payload.get("include_messages").is_some()
                || payload.get("derive_messages") != Some(&json!(false)))
        {
            return Some("database_protocol_error");
        }
        None
    });
    let client = auth.client();
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "coord-1",
                "user_id": 7,
                "title": "Coordinator",
                "settings": {
                    "model": "gpt-5.4",
                    "fallbackModel": "gpt-5.4-mini",
                    "dagLaneBranch": "lane/feature-x"
                }
            })
            .as_object(),
            Some("create-coord-1"),
            None,
        )
        .unwrap();

    let convs = StorageWorkerConversations::new(client);
    let cmd = command("aabbccddeeff00112233445566778899", Some("gpt-5.4"));
    // Worker existence check on both missing (create) and existing paths.
    convs
        .ensure_worker_conversation(7, "/workspace/p1", "worker-1", &cmd)
        .unwrap();
    convs
        .ensure_worker_conversation(7, "/workspace/p1", "worker-1", &cmd)
        .unwrap();
    assert_eq!(
        convs.coordinator_models(7, "coord-1").unwrap(),
        ("gpt-5.4".to_owned(), Some("gpt-5.4-mini".to_owned()))
    );
    assert_eq!(
        convs.fallback_model(7, "coord-1"),
        Some("gpt-5.4-mini".to_owned())
    );
    assert_eq!(
        convs.worker_lane_branch(7, "coord-1"),
        Some("lane/feature-x".to_owned())
    );

    let gets: Vec<Value> = auth
        .seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(op, _)| op == "conversation.get")
        .map(|(_, payload)| payload.clone())
        .collect();
    assert_eq!(gets.len(), 5, "expected 5 conversation.get calls: {gets:?}");
    for payload in gets {
        assert!(payload.get("include_messages").is_none(), "{payload}");
        assert_eq!(payload["derive_messages"], false, "{payload}");
    }
}

fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[test]
fn dag_worker_conversation_records_its_bound_coordinator_source() {
    let auth = crate::test_support::TestAuthority::start(7);
    let client = auth.client();
    let project = "/workspace/p1/";
    let binding_key = format!("7:{}", sha256_hex("/workspace/p1".as_bytes()));
    client
        .command(
            "record.put",
            json!({
                "namespace": tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE,
                "user_id": 7,
                "key": binding_key,
                "value": {"conversationId": "coord-1", "projectPath": "/workspace/p1"},
            })
            .as_object(),
            Some("seed-coordination-binding"),
            None,
        )
        .unwrap();
    let convs = StorageWorkerConversations::new(client);
    let cmd = command("aabbccddeeff00112233445566778899", Some("gpt-5.4"));
    convs
        .ensure_worker_conversation(7, project, "worker-1", &cmd)
        .unwrap();
    let created: Vec<Value> = auth
        .seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(op, _)| op == "conversation.create")
        .map(|(_, payload)| payload.clone())
        .collect();
    assert_eq!(
        created.len(),
        1,
        "expected one conversation.create: {created:?}"
    );
    assert_eq!(
        created[0]["settings"]["_coordinatorSource"],
        json!("coord-1")
    );
    assert_eq!(created[0]["settings"]["projectPath"], json!(project));
    assert_eq!(created[0]["settings"]["dagNodeId"], json!("w1/api"));

    // A project without a binding still creates the Worker; it just carries no source.
    let auth = crate::test_support::TestAuthority::start(7);
    let convs = StorageWorkerConversations::new(auth.client());
    convs
        .ensure_worker_conversation(7, "/workspace/unbound", "worker-2", &cmd)
        .unwrap();
    let created: Vec<Value> = auth
        .seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(op, _)| op == "conversation.create")
        .map(|(_, payload)| payload.clone())
        .collect();
    assert_eq!(created.len(), 1);
    assert!(created[0]["settings"].get("_coordinatorSource").is_none());
}

#[test]
fn worker_checkpoint_and_abort_command_ids_are_content_addressed_and_bounded() {
    assert_eq!(
        MAX_RECEIPT_COMMAND_ID_BYTES,
        tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
    );

    let ckpt1 = json!({
        "namespace": WORKER_CHECKPOINT_NAMESPACE,
        "user_id": 7,
        "key": "u7:conv-1",
        "expected_version": 2,
        "value": {
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "checkpointSha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "recordedAtMs": 1_765_967_755_100i64,
        },
    });
    let ckpt2 = json!({
        "value": {
            "recordedAtMs": 1_765_967_755_100i64,
            "checkpointSha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "turnId": "turn-1",
            "conversationId": "conv-1",
        },
        "expected_version": 2,
        "key": "u7:conv-1",
        "user_id": 7,
        "namespace": WORKER_CHECKPOINT_NAMESPACE,
    });
    let (ret1, id1) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt1.clone());
    let (_, id2) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt2);
    assert_eq!(ret1, ckpt1);
    assert_eq!(id1, id2, "key insertion order must not change ckpt cmd_id");
    let suffix = id1
        .strip_prefix("dag-ckpt:conv-1:turn-1:2:")
        .expect("short ckpt cmd_id preserves prefix and appends digest");
    assert!(is_lower_hex_of_len(suffix, 16));

    let mut ckpt_err = ckpt1.clone();
    ckpt_err["value"] = json!({
        "conversationId": "conv-1",
        "turnId": "turn-1",
        "checkpointError": "scoped checkpoint failed",
        "recordedAtMs": 1_765_967_755_100i64,
    });
    let (_, id_err) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt_err);
    assert_ne!(id1, id_err, "same-version error payload must differ");

    let mut ckpt_ts = ckpt1.clone();
    ckpt_ts["value"]["recordedAtMs"] = json!(1_765_967_755_101i64);
    let (_, id_ts) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt_ts);
    assert_ne!(id1, id_ts, "same-version retry recordedAtMs must differ");

    let (_, id_owner) = worker_checkpoint_put_command_id(8, "conv-1", "turn-1", 2, ckpt1.clone());
    assert_ne!(id1, id_owner);

    for (conv, turn) in [
        ("c".repeat(250), "turn-1".to_owned()),
        ("conv-1".to_owned(), "t".repeat(250)),
        ("会".repeat(100), "turn-1".to_owned()),
        ("conv\0bad".to_owned(), "turn-1".to_owned()),
        ("conv-1".to_owned(), "turn\tbad".to_owned()),
    ] {
        let (_, fb1) = worker_checkpoint_put_command_id(7, &conv, &turn, 2, ckpt1.clone());
        let (_, fb2) = worker_checkpoint_put_command_id(7, &conv, &turn, 2, ckpt1.clone());
        let mut diff = ckpt1.clone();
        diff["value"]["recordedAtMs"] = json!(999);
        let (_, fb_diff) = worker_checkpoint_put_command_id(7, &conv, &turn, 2, diff);
        assert_eq!(fb1, fb2);
        assert_ne!(fb1, fb_diff);
        assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
        let fb_suffix = fb1
            .strip_prefix("dag-ckpt:7:2:")
            .unwrap_or_else(|| panic!("unexpected ckpt fallback {fb1}"));
        assert!(is_lower_hex_of_len(fb_suffix, 64));
    }
    let (_, ckpt_extreme) =
        worker_checkpoint_put_command_id(i64::MIN, &"c".repeat(250), "turn-1", u64::MAX, ckpt1);
    assert!(ckpt_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);

    let proj1 = json!({
        "conversation_id": "conv-1",
        "user_id": 7,
        "turn_id": "turn-1",
        "expected_projection_revision": 4,
        "projection": {"b": 2, "a": 1, "checkpointSha": "aaa"},
        "preserve_activity": true,
    });
    let proj2 = json!({
        "preserve_activity": true,
        "projection": {"checkpointSha": "aaa", "a": 1, "b": 2},
        "expected_projection_revision": 4,
        "turn_id": "turn-1",
        "user_id": 7,
        "conversation_id": "conv-1",
    });
    let (_, pid1) = worker_checkpoint_projection_command_id(7, "turn-1", 4, proj1.clone());
    let (_, pid2) = worker_checkpoint_projection_command_id(7, "turn-1", 4, proj2);
    assert_eq!(pid1, pid2);
    let psuf = pid1
        .strip_prefix("dag-ckpt-proj:turn-1:4:")
        .expect("short proj cmd_id preserves prefix");
    assert!(is_lower_hex_of_len(psuf, 16));
    let mut proj_diff = proj1.clone();
    proj_diff["projection"]["checkpointSha"] = json!("bbb");
    let (_, pid_diff) = worker_checkpoint_projection_command_id(7, "turn-1", 4, proj_diff);
    assert_ne!(pid1, pid_diff);
    let (_, pfb) = worker_checkpoint_projection_command_id(
        i64::MIN,
        &"t".repeat(250),
        u64::MAX,
        proj1.clone(),
    );
    assert!(pfb.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    let pfb_suf = pfb
        .strip_prefix(&format!("dag-ckpt-proj:{}:{}:", i64::MIN, u64::MAX))
        .unwrap_or_else(|| panic!("unexpected proj fallback {pfb}"));
    assert!(is_lower_hex_of_len(pfb_suf, 64));
    let (_, pfb_nul) = worker_checkpoint_projection_command_id(7, "turn\0bad", 4, proj1);
    assert!(pfb_nul.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(!pfb_nul.bytes().any(|b| b.is_ascii_control()));

    let now = 1_765_967_755_200i64;
    let cancel1 = json!({
        "task_id": "task-1",
        "user_id": 7,
        "now_ms": now,
        "reason": "directive_revoked",
    });
    let cancel2 = json!({
        "reason": "directive_revoked",
        "now_ms": now,
        "user_id": 7,
        "task_id": "task-1",
    });
    let (_, cid1) = dag_abort_cancel_command_id(7, "task-1", now, cancel1.clone());
    let (_, cid2) = dag_abort_cancel_command_id(7, "task-1", now, cancel2);
    assert_eq!(cid1, cid2);
    let csuf = cid1
        .strip_prefix("dag-abort-cancel:7:task-1:1765967755200:")
        .expect("short abort-cancel cmd_id preserves prefix");
    assert!(is_lower_hex_of_len(csuf, 16));
    let mut cancel_diff = cancel1.clone();
    cancel_diff["reason"] = json!("worker_stalled");
    let (_, cid_diff) = dag_abort_cancel_command_id(7, "task-1", now, cancel_diff);
    assert_ne!(cid1, cid_diff);
    let (_, cfb) =
        dag_abort_cancel_command_id(i64::MIN, &"t".repeat(250), i64::MIN, cancel1.clone());
    assert!(cfb.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    let cfb_suf = cfb
        .strip_prefix(&format!("dag-abort-cancel:{}:{}:", i64::MIN, i64::MIN))
        .unwrap_or_else(|| panic!("unexpected abort-cancel fallback {cfb}"));
    assert!(is_lower_hex_of_len(cfb_suf, 64));
    let (_, cfb_nul) = dag_abort_cancel_command_id(7, "task\0bad", now, cancel1);
    assert!(cfb_nul.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(!cfb_nul.bytes().any(|b| b.is_ascii_control()));
}
